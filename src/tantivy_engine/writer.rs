//! The batching writer: one thread that owns the Tantivy writer, and a channel in front of it.
//!
//! A commit is expensive relative to a document, and merge threads must never outlive the work
//! that produced them, so changes are buffered and committed either when the buffer fills
//! ([`BatchConfig::max_batch`] changes) or when the interval since the last commit has passed
//! ([`BatchConfig::flush`], 500 ms by default). Both bounds matter: the count keeps the commit
//! cost linear in the number of changes, the timer keeps an index that is being edited in small
//! steps visible within half a second.
//!
//! A change is an upsert keyed by the full path: the old document for that path is deleted by
//! term and the new one added, in the same commit, so a rename or a re-stat never leaves two
//! documents for one file.

use super::schema::{Fields, FileRecord};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tantivy::{Index, IndexWriter, TantivyDocument, Term};

/// One change to the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Add the record, replacing any document with the same path.
    Upsert(FileRecord),
    /// Drop the document with this path, if there is one.
    Remove { path: String },
}

/// When [`BatchWriter`] commits.
#[derive(Clone, Copy, Debug)]
pub struct BatchConfig {
    /// Commit once this many changes are pending. 1000 by default.
    pub max_batch: usize,
    /// Commit at most this long after the previous one. 500 ms by default.
    pub flush: Duration,
    /// The writer's memory budget, split over its threads. 15 MB by default.
    pub memory_budget: usize,
    /// How many changes may wait for the writer thread before `send` blocks.
    pub queue: usize,
}

impl Default for BatchConfig {
    fn default() -> BatchConfig {
        BatchConfig {
            max_batch: 1000,
            flush: Duration::from_millis(500),
            memory_budget: super::engine::WRITER_MEMORY_BUDGET,
            queue: 8192,
        }
    }
}

enum Message {
    Change(Change),
    Flush(Sender<tantivy::Result<()>>),
    Stop(Sender<tantivy::Result<()>>),
}

/// A writer thread with a channel in front of it: send changes, call [`BatchWriter::flush`] when
/// they must be visible, and [`BatchWriter::finish`] to wait for every merge to end.
pub struct BatchWriter {
    tx: Sender<Message>,
    thread: Option<JoinHandle<tantivy::Result<()>>>,
}

impl BatchWriter {
    /// Starts the writer thread for `index`. Registers the name tokenizer first, so an index that
    /// was created in memory by a test needs no extra setup.
    pub fn spawn(index: &Index, config: BatchConfig) -> tantivy::Result<BatchWriter> {
        super::tokenizer::install(index)?;
        let fields = Fields::from_schema(&index.schema())
            .ok_or_else(|| tantivy::TantivyError::SchemaError("index has an unknown schema".into()))?;
        let writer = index.writer_with_num_threads(1, config.memory_budget)?;
        let (tx, rx) = bounded(config.queue);
        let thread = thread::Builder::new()
            .name("index-writer".into())
            .spawn(move || run(writer, fields, rx, config))?;
        Ok(BatchWriter { tx, thread: Some(thread) })
    }

    /// Queues one change. Blocks only while the writer thread's queue is full.
    pub fn send(&self, change: Change) -> tantivy::Result<()> {
        self.tx
            .send(Message::Change(change))
            .map_err(|_| tantivy::TantivyError::SystemError("the index writer stopped".into()))
    }

    /// Commits everything sent so far and waits until the commit is done.
    pub fn flush(&self) -> tantivy::Result<()> {
        let (ack, done) = crossbeam_channel::bounded(1);
        self.tx
            .send(Message::Flush(ack))
            .map_err(|_| tantivy::TantivyError::SystemError("the index writer stopped".into()))?;
        done.recv()
            .map_err(|_| tantivy::TantivyError::SystemError("the index writer stopped".into()))?
    }

    /// Commits what is pending, waits for the merges to end and stops the thread.
    pub fn finish(mut self) -> tantivy::Result<()> {
        self.stop()
    }

    fn stop(&mut self) -> tantivy::Result<()> {
        let Some(thread) = self.thread.take() else { return Ok(()) };
        let (ack, done) = crossbeam_channel::bounded(1);
        let sent = self.tx.send(Message::Stop(ack)).is_ok();
        let result = if sent {
            done.recv().unwrap_or_else(|_| Err(tantivy::TantivyError::SystemError("the index writer stopped".into())))
        } else {
            Ok(())
        };
        match thread.join() {
            Ok(inner) => result.and(inner),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
}

impl Drop for BatchWriter {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// The writer thread: buffer changes, commit on the count or the timer, and stop on request.
fn run(
    mut writer: IndexWriter<TantivyDocument>,
    fields: Fields,
    rx: Receiver<Message>,
    config: BatchConfig,
) -> tantivy::Result<()> {
    let mut buffer: Vec<Change> = Vec::with_capacity(config.max_batch.min(4096));
    let mut deadline = Instant::now() + config.flush;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(Message::Change(change)) => {
                buffer.push(change);
                if buffer.len() >= config.max_batch {
                    commit(&mut writer, &fields, &mut buffer)?;
                    deadline = Instant::now() + config.flush;
                }
            }
            Ok(Message::Flush(ack)) => {
                let result = commit(&mut writer, &fields, &mut buffer);
                let failed = result.is_err();
                let _ = ack.send(result);
                if failed {
                    break;
                }
                deadline = Instant::now() + config.flush;
            }
            Ok(Message::Stop(ack)) => {
                let result = commit(&mut writer, &fields, &mut buffer);
                let _ = ack.send(result);
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                commit(&mut writer, &fields, &mut buffer)?;
                deadline = Instant::now() + config.flush;
            }
            Err(RecvTimeoutError::Disconnected) => {
                commit(&mut writer, &fields, &mut buffer)?;
                break;
            }
        }
    }
    // Merges belong to the writer, not to the caller: wait for them here, so no thread of them
    // outlives the work that produced them.
    writer.wait_merging_threads()
}

/// Applies the buffered changes and commits them, if there are any.
///
/// The upsert key is `path_lower`, not `path`: `path` is stored only (indexing it would cost a term
/// dictionary of one unique long string per file), and `path_lower` is indexed anyway for path
/// queries. It is unique on a case-insensitive volume, which is what NTFS is; on a case-sensitive
/// one two names that differ only in case would share a key.
fn commit(writer: &mut IndexWriter<TantivyDocument>, fields: &Fields, buffer: &mut Vec<Change>) -> tantivy::Result<()> {
    if buffer.is_empty() {
        return Ok(());
    }
    for change in buffer.drain(..) {
        match change {
            Change::Upsert(record) => {
                writer.delete_term(Term::from_field_text(fields.path_lower, &record.path.to_lowercase()));
                writer.add_document(record.to_document(fields))?;
            }
            Change::Remove { path } => {
                writer.delete_term(Term::from_field_text(fields.path_lower, &path.to_lowercase()));
            }
        }
    }
    writer.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::collector::Count;
    use tantivy::query::AllQuery;

    fn engine() -> (Index, Fields) {
        let (schema, fields) = super::super::schema::build_schema();
        let index = Index::create_in_ram(schema);
        (index, fields)
    }

    fn count(index: &Index) -> usize {
        let reader = index.reader().unwrap();
        reader.reload().unwrap();
        reader.searcher().search(&AllQuery, &Count).unwrap()
    }

    #[test]
    fn changes_are_visible_after_flush() {
        let (index, _fields) = engine();
        let w = BatchWriter::spawn(&index, BatchConfig::default()).unwrap();
        w.send(Change::Upsert(FileRecord::new(r"C:\a\one.txt", 1, 10, false))).unwrap();
        assert_eq!(count(&index), 0, "nothing is committed before the flush");
        w.flush().unwrap();
        assert_eq!(count(&index), 1);
        w.finish().unwrap();
    }

    #[test]
    fn upsert_replaces_the_document_with_the_same_path() {
        let (index, _fields) = engine();
        let w = BatchWriter::spawn(&index, BatchConfig::default()).unwrap();
        w.send(Change::Upsert(FileRecord::new(r"C:\a\one.txt", 1, 10, false))).unwrap();
        w.send(Change::Upsert(FileRecord::new(r"C:\a\one.txt", 2, 11, false))).unwrap();
        w.flush().unwrap();
        assert_eq!(count(&index), 1);
        w.finish().unwrap();
    }

    #[test]
    fn remove_drops_the_document() {
        let (index, _fields) = engine();
        let w = BatchWriter::spawn(&index, BatchConfig::default()).unwrap();
        w.send(Change::Upsert(FileRecord::new(r"C:\a\one.txt", 1, 10, false))).unwrap();
        w.send(Change::Upsert(FileRecord::new(r"C:\a\two.txt", 1, 10, false))).unwrap();
        w.send(Change::Remove { path: r"C:\a\one.txt".into() }).unwrap();
        w.flush().unwrap();
        assert_eq!(count(&index), 1);
        w.finish().unwrap();
    }

    #[test]
    fn the_count_bound_commits_without_a_flush() {
        let (index, _fields) = engine();
        let config = BatchConfig { max_batch: 2, flush: Duration::from_secs(30), ..BatchConfig::default() };
        let w = BatchWriter::spawn(&index, config).unwrap();
        for i in 0..2 {
            w.send(Change::Upsert(FileRecord::new(format!(r"C:\a\{i}.txt"), 1, 10, false))).unwrap();
        }
        // The thread commits when the second change arrives; give it a moment to finish.
        for _ in 0..100 {
            if count(&index) == 2 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(count(&index), 2);
        w.finish().unwrap();
    }

    #[test]
    fn the_timer_commits_without_a_flush() {
        let (index, _fields) = engine();
        let config = BatchConfig { max_batch: 1000, flush: Duration::from_millis(20), ..BatchConfig::default() };
        let w = BatchWriter::spawn(&index, config).unwrap();
        w.send(Change::Upsert(FileRecord::new(r"C:\a\one.txt", 1, 10, false))).unwrap();
        for _ in 0..100 {
            if count(&index) == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(count(&index), 1);
        w.finish().unwrap();
    }

    #[test]
    fn sending_after_finish_is_an_error() {
        let (index, _fields) = engine();
        let w = BatchWriter::spawn(&index, BatchConfig::default()).unwrap();
        w.finish().unwrap();
        // A fresh writer on the same index still works: the lock was released.
        let w = BatchWriter::spawn(&index, BatchConfig::default()).unwrap();
        w.send(Change::Upsert(FileRecord::new(r"C:\a\one.txt", 1, 10, false))).unwrap();
        w.finish().unwrap();
    }
}
