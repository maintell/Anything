//! All the volumes' indexes together: one [`SearchEngine`] per drive, and the result of a query
//! across them.
//!
//! Every drive keeps its own index directory (§7 of `docs/tantivy-migration.md`), so a query that
//! spans drives is a merge of several sorted lists. That merge is what this module is for: each
//! volume ranks its own matches, the rows are interleaved by their sort key, and only the rows that
//! end up inside the requested window are decoded from the document store. Nothing here holds a
//! result set in memory, so showing a page of a query that matches millions of files costs a page.

use super::engine::{Key, SearchEngine};
use super::location::volume_dir;
use super::schema::FileRecord;
use crate::search::{Query, Sort};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use tantivy::DocAddress;

/// One row of a result: the drive it is on, and the file itself.
#[derive(Clone, Debug)]
pub struct Row {
    pub volume: char,
    pub record: FileRecord,
}

/// One page of a result: how many entries matched in total, and the rows of this page.
pub struct Page {
    pub total: usize,
    pub rows: Vec<Row>,
}

impl Page {
    pub fn empty() -> Page {
        Page { total: 0, rows: Vec::new() }
    }
}

/// Why a volume could not be opened or searched. The message is shown to the user as it is.
#[derive(Debug)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<tantivy::TantivyError> for Error {
    fn from(e: tantivy::TantivyError) -> Error {
        Error(e.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error(e.to_string())
    }
}

impl From<&str> for Error {
    fn from(e: &str) -> Error {
        Error(e.to_string())
    }
}

impl From<String> for Error {
    fn from(e: String) -> Error {
        Error(e)
    }
}

/// One volume's ranked matches, and how far the merge has read into them.
type List = (char, Vec<(Key, DocAddress)>, usize);

/// The indexes of every drive, keyed by drive letter.
///
/// Cloning is what a search does: it takes the set as it is and keeps it while it runs, so a drive
/// that is rebuilt meanwhile does not change the answer to a query that started before.
#[derive(Clone, Default)]
pub struct Volumes {
    root: PathBuf,
    engines: BTreeMap<char, Arc<SearchEngine>>,
}

impl Volumes {
    /// An empty set of volumes whose indexes live under `root` (see [`super::location`]).
    pub fn at(root: impl Into<PathBuf>) -> Volumes {
        Volumes { root: root.into(), engines: BTreeMap::new() }
    }

    /// Opens (or creates) the index of `letter` under the root, without adding it.
    ///
    /// The caller decides when the volume becomes searchable: a drive that is being rebuilt is
    /// opened first and only published once its documents are in, so a search never looks at a
    /// half-built index.
    pub fn open(&self, letter: char) -> Result<Arc<SearchEngine>, Error> {
        Ok(Arc::new(SearchEngine::open(volume_dir(&self.root, letter))?))
    }

    /// Makes `engine` the index of `letter`, replacing whatever was there.
    pub fn insert(&mut self, letter: char, engine: Arc<SearchEngine>) {
        self.engines.insert(letter, engine);
    }

    pub fn remove(&mut self, letter: char) {
        self.engines.remove(&letter);
    }

    #[cfg(test)]
    pub fn letters(&self) -> impl Iterator<Item = char> + '_ {
        self.engines.keys().copied()
    }

    pub fn is_empty(&self) -> bool {
        self.engines.is_empty()
    }

    pub fn total_entries(&self) -> usize {
        self.engines.values().map(|engine| engine.doc_count() as usize).sum()
    }

    /// The window `[offset, offset + limit)` of the matches of `query`, in `sort` order, and the size
    /// of the whole result set.
    ///
    /// Each volume ranks the first `offset + limit` of its own matches and the lists are merged, so
    /// the window is the same one a single index holding every volume would produce. The cost is
    /// the deepest window asked for: paging near the top touches a page's worth of keys, while
    /// jumping to the millionth row ranks a million keys per volume to get there.
    pub fn search(&self, query: &Query, sort: Sort, limit: usize, offset: usize) -> Result<Page, Error> {
        if limit == 0 || self.engines.is_empty() {
            return Ok(Page { total: self.total_entries(), rows: Vec::new() });
        }
        let window = offset.saturating_add(limit);
        // Each list is sorted on its own; a cursor walks it, so merging reads a key per list and
        // never re-sorts anything.
        let mut lists: Vec<List> = Vec::with_capacity(self.engines.len());
        let mut total = 0usize;
        for (&letter, engine) in &self.engines {
            let (matches, items) = engine.ranked(query, sort, window)?;
            total = total.saturating_add(matches);
            lists.push((letter, items, 0));
        }

        let mut rows = Vec::with_capacity(limit.min(window));
        let mut rank = 0usize;
        while rank < window {
            // The head that comes first in the requested order: the smallest key ascending, the largest
            // descending — a volume's own list is already in that order.
            let mut best: Option<usize> = None;
            for i in 0..lists.len() {
                let Some((key, _)) = lists[i].1.get(lists[i].2) else { continue };
                let earlier = match best {
                    None => true,
                    Some(b) => match lists[b].1.get(lists[b].2) {
                        Some((best_key, _)) => {
                            if sort.descending {
                                key > best_key
                            } else {
                                key < best_key
                            }
                        }
                        None => true,
                    },
                };
                if earlier {
                    best = Some(i);
                }
            }
            let Some(i) = best else { break };
            let address = lists[i].1[lists[i].2].1;
            lists[i].2 += 1;
            if rank >= offset {
                rows.push(self.row(lists[i].0, address)?);
            }
            rank += 1;
        }
        Ok(Page { total, rows })
    }

    /// One row, decoded from the document store.
    pub fn row(&self, volume: char, address: DocAddress) -> Result<Row, Error> {
        let engine = self.engines.get(&volume).ok_or_else(|| Error(format!("volume {volume}: is not open")))?;
        Ok(Row { volume, record: engine.record(address)? })
    }

    /// How many entries `query` matches, without ranking any of them.
    #[cfg(test)]
    pub fn count(&self, query: &Query) -> Result<usize, Error> {
        let mut total = 0usize;
        for engine in self.engines.values() {
            total = total.saturating_add(engine.count(query)?);
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::SortKey;
    use crate::search::SearchOptions;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "anything-volumes-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Two volumes, `C:` holding the files with the names starting `a`, `D:` the others, so the
    /// merged order interleaves them.
    fn two_volumes(tag: &str) -> Volumes {
        let root = temp_dir(tag);
        let mut volumes = Volumes::at(&root);
        for (letter, names) in [('C', &["a.txt", "c.txt", "e.txt"][..]), ('D', &["b.txt", "d.txt"][..])] {
            let engine = volumes.open(letter).unwrap();
            let records = names
                .iter()
                .enumerate()
                .map(|(i, name)| FileRecord::new(format!("{letter}:\\{name}"), i as u64 + 1, 1000 + i as i64, false));
            engine.bulk_fill(records).unwrap();
            volumes.insert(letter, engine);
        }
        volumes
    }

    fn all() -> Query {
        Query::parse("", SearchOptions::default()).unwrap()
    }

    fn names(page: &Page) -> Vec<String> {
        page.rows.iter().map(|row| row.record.name.clone()).collect()
    }

    #[test]
    fn volumes_interleave_their_matches_in_sort_order() {
        let volumes = two_volumes("merge");
        assert_eq!(volumes.total_entries(), 5);
        let by_name = Sort { key: SortKey::Name, descending: false };
        let page = volumes.search(&all(), by_name, 100, 0).unwrap();
        assert_eq!(page.total, 5);
        assert_eq!(names(&page), ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]);
        assert_eq!(page.rows[0].volume, 'C', "the row says which drive it is on");
        assert_eq!(page.rows[1].volume, 'D');
        // A row carries the whole record, not just the address.
        assert_eq!(page.rows[4].record.path, r"C:\e.txt");
        assert_eq!(page.rows[4].record.size, 3);
    }

    #[test]
    fn a_window_is_the_same_whatever_it_is_cut_into_pages() {
        let volumes = two_volumes("pages");
        let sort = Sort { key: SortKey::Name, descending: false };
        let whole = volumes.search(&all(), sort, 100, 0).unwrap();
        let mut cut = Vec::new();
        for offset in (0..5).step_by(2) {
            let page = volumes.search(&all(), sort, 2, offset).unwrap();
            assert_eq!(page.total, 5, "the total is of the whole result set");
            cut.extend(names(&page));
        }
        assert_eq!(cut, names(&whole));
        // Past the end there is nothing, but the total is still the whole result set.
        let beyond = volumes.search(&all(), sort, 10, 99).unwrap();
        assert_eq!(beyond.total, 5);
        assert!(beyond.rows.is_empty());
    }

    #[test]
    fn descending_order_is_reversed_across_volumes() {
        let volumes = two_volumes("desc");
        let sort = Sort { key: SortKey::Name, descending: true };
        let page = volumes.search(&all(), sort, 3, 0).unwrap();
        assert_eq!(names(&page), ["e.txt", "d.txt", "c.txt"]);
        let page = volumes.search(&all(), sort, 2, 3).unwrap();
        assert_eq!(names(&page), ["b.txt", "a.txt"]);
    }

    #[test]
    fn a_query_only_sees_what_it_matches() {
        let volumes = two_volumes("query");
        let query = Query::parse("b", SearchOptions::default()).unwrap();
        let page = volumes.search(&query, Sort { key: SortKey::Name, descending: false }, 10, 0).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(names(&page), ["b.txt"]);
        assert_eq!(volumes.count(&query).unwrap(), 1);
        assert_eq!(volumes.count(&all()).unwrap(), 5);
    }

    #[test]
    fn sizes_and_dates_sort_across_volumes() {
        let volumes = two_volumes("fields");
        let by_size = volumes.search(&all(), Sort { key: SortKey::Size, descending: true }, 2, 0).unwrap();
        // Each volume numbers its sizes 1.., so the largest two are C's third and D's second.
        assert_eq!(by_size.rows[0].record.size, 3);
        assert_eq!(by_size.rows[1].record.size, 2);
        let by_date = volumes.search(&all(), Sort { key: SortKey::Modified, descending: false }, 1, 0).unwrap();
        assert_eq!(by_date.rows[0].record.modified, 1000);
    }

    #[test]
    fn a_volume_that_is_removed_stops_being_searched() {
        let mut volumes = two_volumes("remove");
        volumes.remove('C');
        assert_eq!(volumes.letters().collect::<Vec<_>>(), ['D']);
        let page = volumes.search(&all(), Sort::default(), 10, 0).unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(names(&page), ["b.txt", "d.txt"]);
    }

    #[test]
    fn an_empty_set_of_volumes_answers_with_nothing() {
        let volumes = Volumes::at(temp_dir("empty"));
        assert!(volumes.is_empty());
        let page = volumes.search(&all(), Sort::default(), 10, 0).unwrap();
        assert_eq!(page.total, 0);
        assert!(page.rows.is_empty());
    }
}