//! Searching on a worker thread, one page at a time.
//!
//! A query is answered by its total and its first page; every further page is asked for by offset.
//! That is what keeps the window small however many files match: the UI holds the pages it has
//! shown, and a page is [`PAGE_ROWS`] rows.
//!
//! The thread is the same shape as the one the in-memory engine used: a new query cancels the one
//! before it, and the newest generation is the only one whose answers are kept. A page request is
//! dropped when a newer query has arrived, so a burst of typing never queues up work whose results
//! nobody will look at; the UI asks for the page it needs again once the new total is in.

use super::volumes::{Page, Volumes};
use crate::search::{Query, SearchOptions, Sort};
use crossbeam_channel::{Receiver, Sender, unbounded};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How many rows one page holds. Large enough that a screenful comes from one fetch (a 4K window
/// shows about 40 rows), small enough that an unused page is cheap.
pub const PAGE_ROWS: usize = 200;

enum Request {
    /// A new query: the answer is its total and its first page.
    Search { generation: u64, volumes: Arc<Volumes>, text: String, options: SearchOptions, sort: Sort },
    /// The window at `offset` of the query of `generation`.
    Page { generation: u64, offset: usize },
}

/// One answered request.
pub struct Response {
    pub generation: u64,
    /// Where the page starts: the page index is `offset / PAGE_ROWS`.
    pub offset: usize,
    pub page: Page,
    pub sort: Sort,
    pub error: Option<String>,
    pub elapsed: Duration,
}

/// Runs searches and page fetches on a background thread.
pub struct Pager {
    tx: Sender<Request>,
    pub results: Receiver<Response>,
    /// Answers requests the thread can no longer take.
    failed: Sender<Response>,
    latest: Arc<AtomicU64>,
    next_generation: u64,
}

impl Pager {
    pub fn new(on_result: impl Fn() + Send + 'static) -> Pager {
        Pager::with_page_rows(on_result, PAGE_ROWS)
    }

    /// A pager whose pages hold `page_rows` rows: the quick search bar ranks a page of candidates
    /// before it shows its few rows, so it asks for more than a screenful at a time.
    pub fn with_page_rows(on_result: impl Fn() + Send + 'static, page_rows: usize) -> Pager {
        let page_rows = page_rows.max(1);
        let (tx, rx) = unbounded::<Request>();
        let (res_tx, res_rx) = unbounded::<Response>();
        let failed = res_tx.clone();
        let latest = Arc::new(AtomicU64::new(0));
        let current = Arc::clone(&latest);

        std::thread::Builder::new()
            .name("search".into())
            .spawn(move || {
                // The query the page requests belong to, kept so a page costs the search it came
                // from and nothing else.
                let mut open: Option<(u64, Arc<Volumes>, Query, Sort)> = None;
                while let Ok(request) = rx.recv() {
                    let generation = match &request {
                        Request::Search { generation, .. } | Request::Page { generation, .. } => *generation,
                    };
                    // A newer query makes this one worthless, whatever it is. A page of it is still answered,
                    // with nothing in it, so a caller that asked for one is not left waiting.
                    if current.load(Ordering::Relaxed) != generation {
                        if let Request::Page { offset, .. } = request {
                            let _ = res_tx.send(Response {
                                generation,
                                offset,
                                page: Page::empty(),
                                sort: Sort::default(),
                                error: None,
                                elapsed: Duration::ZERO,
                            });
                            on_result();
                        }
                        continue;
                    }
                    let start = Instant::now();
                    // A panic (a bug in the engine or a query) answers with an error rather than
                    // leaving the caller waiting for a result that never comes.
                    let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match request {
                        Request::Search { generation, volumes, text, options, sort } => {
                            let parsed = Query::parse(&text, options);
                            match parsed {
                                Ok(query) => {
                                    let page = volumes.search(&query, sort, page_rows, 0);
                                    open = Some((generation, Arc::clone(&volumes), query, sort));
                                    (0, page, Some(sort))
                                }
                                Err(e) => (0, Err(super::volumes::Error::from(e)), None),
                            }
                        }
                        Request::Page { generation, offset } => match &open {
                            Some((open_generation, volumes, query, sort)) if *open_generation == generation => {
                                (offset, volumes.search(query, *sort, page_rows, offset), Some(*sort))
                            }
                            // The query this page belonged to is gone; the UI asks again for the
                            // page it needs once it has the new total.
                            _ => (offset, Ok(Page::empty()), None),
                        },
                    }));
                    let (offset, page, sort) = match answer {
                        Ok(answer) => answer,
                        Err(_) => (0, Err(super::volumes::Error::from("this search failed (an internal error)")), None),
                    };
                    if current.load(Ordering::Relaxed) != generation {
                        continue;
                    }
                    let (page, error) = match page {
                        Ok(page) => (page, None),
                        Err(e) => (Page::empty(), Some(e.to_string())),
                    };
                    let response = Response {
                        generation,
                        offset,
                        page,
                        sort: sort.unwrap_or_default(),
                        error,
                        elapsed: start.elapsed(),
                    };
                    if res_tx.send(response).is_err() {
                        break;
                    }
                    on_result();
                }
            })
            .expect("spawn search thread");

        Pager { tx, results: res_rx, failed, latest, next_generation: 0 }
    }

    /// Starts a query and returns its generation; the answer carries the total and the first page.
    pub fn search(&mut self, volumes: Arc<Volumes>, text: &str, options: SearchOptions, sort: Sort) -> u64 {
        self.next_generation += 1;
        let generation = self.next_generation;
        self.latest.store(generation, Ordering::Relaxed);
        let request = Request::Search { generation, volumes, text: text.to_string(), options, sort };
        // The search thread is gone (it panicked): answer with an error rather than leave the
        // caller waiting for a result that never comes.
        if self.tx.send(request).is_err() {
            let _ = self.failed.send(Response {
                generation,
                offset: 0,
                page: Page::empty(),
                sort,
                error: Some("Searching stopped working. Restart Anything.".into()),
                elapsed: Duration::ZERO,
            });
        }
        generation
    }

    /// Asks for the page starting at `offset` of the query of `generation`.
    pub fn page(&self, generation: u64, offset: usize) {
        let _ = self.tx.send(Request::Page { generation, offset });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tantivy_engine::schema::FileRecord;
    use crate::tantivy_engine::volumes::Volumes;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "anything-pager-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One volume holding `count` files named `f0000.txt`, `f0001.txt` …
    fn volume(tag: &str, count: usize) -> Arc<Volumes> {
        let mut volumes = Volumes::at(temp_dir(tag));
        let engine = volumes.open('C').unwrap();
        let records = (0..count).map(|i| FileRecord::new(format!(r"C:\f{i:04}.txt"), i as u64, 0, false));
        engine.bulk_fill(records).unwrap();
        volumes.insert('C', engine);
        Arc::new(volumes)
    }

    fn next(pager: &Pager) -> Response {
        pager.results.recv_timeout(Duration::from_secs(30)).expect("an answer")
    }

    #[test]
    fn a_search_answers_with_its_total_and_first_page() {
        let mut pager = Pager::new(|| {});
        let generation = pager.search(volume("first", 5), "", SearchOptions::default(), Sort::default());
        let answer = next(&pager);
        assert_eq!(answer.generation, generation);
        assert_eq!(answer.offset, 0);
        assert_eq!(answer.page.total, 5);
        assert_eq!(answer.page.rows.len(), 5);
        assert_eq!(answer.page.rows[0].record.name, "f0000.txt");
        assert!(answer.error.is_none());
    }

    #[test]
    fn a_page_beyond_the_first_comes_from_the_same_query() {
        let mut pager = Pager::new(|| {});
        let generation = pager.search(volume("pages", 500), "", SearchOptions::default(), Sort::default());
        assert_eq!(next(&pager).page.rows.len(), PAGE_ROWS);
        pager.page(generation, PAGE_ROWS);
        let answer = next(&pager);
        assert_eq!(answer.offset, PAGE_ROWS);
        assert_eq!(answer.page.total, 500);
        assert_eq!(answer.page.rows[0].record.name, "f0200.txt");
        assert_eq!(answer.page.rows.len(), PAGE_ROWS);
    }

    /// A page for a query that has been replaced answers with nothing instead of rows the caller
    /// would show under the new total.
    #[test]
    fn a_page_of_a_replaced_query_is_empty() {
        let mut pager = Pager::new(|| {});
        let old = pager.search(volume("stale", 10), "", SearchOptions::default(), Sort::default());
        let _ = next(&pager);
        let new = pager.search(volume("stale2", 3), "", SearchOptions::default(), Sort::default());
        assert_ne!(old, new);
        assert_eq!(next(&pager).generation, new, "the newest query is answered first");
        pager.page(old, PAGE_ROWS);
        let answer = next(&pager);
        assert_eq!(answer.offset, PAGE_ROWS);
        assert!(answer.page.rows.is_empty());
        assert_eq!(answer.page.total, 0);
    }

    #[test]
    fn a_bad_query_answers_with_an_error_and_no_rows() {
        let mut pager = Pager::new(|| {});
        let mut volumes = Volumes::at(temp_dir("bad"));
        let engine = volumes.open('C').unwrap();
        volumes.insert('C', engine);
        pager.search(Arc::new(volumes), "size:>10zb", SearchOptions::default(), Sort::default());
        let answer = next(&pager);
        assert!(answer.error.is_some(), "an unknown unit is reported");
        assert_eq!(answer.page.total, 0);
    }
}