//! The engine: one Tantivy index directory per drive, opened memory-mapped, filled in bulk once,
//! then queried a page at a time.
//!
//! Nothing here holds the index in memory: documents live in segment files that
//! [`tantivy::directory::MmapDirectory`] maps, so the process' heap holds only the searcher and the
//! page being shown. The writer, which does need a heap budget, exists only while something is
//! being written: [`SearchEngine::bulk_fill`] drops it (and waits for its merges) before it
//! returns, and [`SearchEngine::writer`] hands out a [`BatchWriter`] whose thread ends with it.
//!
//! A full rebuild is the one place that spends memory on purpose ([`BuildConfig`]): the writer's
//! arenas are a build-time buffer, so a build may use hundreds of megabytes for a few seconds and
//! then give all of it back, while the index it leaves behind is still mapped from disk.

use super::query::{Row, translate};
use super::schema::{FileRecord, Fields, SCHEMA_VERSION, build_schema};
#[cfg(test)]
use super::writer::{BatchConfig, BatchWriter};
use crate::index::SortKey;
use crate::search::{Query, Sort};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use tantivy::collector::{Collector, Count, SegmentCollector, TopDocs};
use tantivy::directory::MmapDirectory;
use tantivy::merge_policy::NoMergePolicy;
use tantivy::query::Query as TantivyQuery;
use tantivy::{DocAddress, DocId, Index, IndexReader, Order, ReloadPolicy, Score, Searcher, SegmentOrdinal, SegmentReader, TantivyDocument};

/// The file in an index directory that records [`SCHEMA_VERSION`].
const VERSION_FILE: &str = "anything-schema";

/// The smallest writer budget Tantivy accepts, and what [`BatchWriter`] uses for incremental
/// updates: a buffer large enough to batch a few thousand documents, small enough to forget about.
pub const WRITER_MEMORY_BUDGET: usize = 15_000_000;

/// What one indexing thread may buffer during a build. Together with [`BuildConfig::threads`] this
/// decides how many segments a build writes: a volume fits in one round when
/// `threads * BUILD_MEMORY_PER_THREAD` covers it, and then nothing has to be merged.
///
/// 64 MiB × the two threads below is 128 MiB for a whole build, which measured 26 s and a 295 MiB
/// peak for a million files. Doubling the budget only bought a quarter of the time (see
/// `docs/tantivy-migration.md` §6), hence the modest default.
pub const BUILD_MEMORY_PER_THREAD: usize = 64 << 20;

/// The most a build may buffer in total, whatever the environment asks for.
const MAX_BUILD_BUDGET: usize = 4 << 30;

/// How a full rebuild writes its index.
///
/// The defaults are measured on a million files (see `docs/tantivy-migration.md` §6): a build is
/// bound by its **total** buffer, not by the thread count, so two threads with 64 MiB each (128 MiB
/// together) write a handful of large segments instead of dozens of small ones, and nothing is
/// merged afterwards. `ANYTHING_BUILD_THREADS`, `ANYTHING_BUILD_MB` (per thread) and
/// `ANYTHING_BUILD_MERGE=1` override them — a machine with memory to spare can halve the build
/// time with four times the buffer.
#[derive(Clone, Copy, Debug)]
pub struct BuildConfig {
    /// Indexer threads. Each one buffers its own [`BuildConfig::memory_per_thread`] and writes its
    /// own segment, so raising this alone raises the number of segments too.
    pub threads: usize,
    /// Memory each thread may buffer before it flushes a segment.
    pub memory_per_thread: usize,
    /// Whether segments may be merged while the build runs. Off by default: a first build has
    /// nothing to merge *with*, and merging rewrites exactly the bytes that were just written.
    pub merge: bool,
}

impl Default for BuildConfig {
    fn default() -> BuildConfig {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 2);
        BuildConfig { threads, memory_per_thread: BUILD_MEMORY_PER_THREAD, merge: false }
    }
}

impl BuildConfig {
    /// [`BuildConfig::default`] with `ANYTHING_BUILD_THREADS`, `ANYTHING_BUILD_MB` and
    /// `ANYTHING_BUILD_MERGE` applied. A value that would cost gigabytes is capped rather than
    /// trusted: a typo in an environment variable should slow a build down, not exhaust the
    /// machine.
    pub fn from_env() -> BuildConfig {
        let default = BuildConfig::default();
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        let threads = std::env::var("ANYTHING_BUILD_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(default.threads)
            .clamp(1, cores.saturating_mul(2));
        let memory_per_thread = std::env::var("ANYTHING_BUILD_MB")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map(|mb| mb.saturating_mul(1 << 20))
            .map(|bytes| bytes.max(WRITER_MEMORY_BUDGET))
            .unwrap_or(default.memory_per_thread)
            .min(MAX_BUILD_BUDGET / threads);
        let merge = match std::env::var("ANYTHING_BUILD_MERGE") {
            Ok(value) => matches!(value.trim(), "1" | "true" | "yes"),
            Err(_) => default.merge,
        };
        BuildConfig { threads, memory_per_thread, merge }
    }

    /// The writer's total budget, which Tantivy splits over the threads.
    pub fn memory_budget(&self) -> usize {
        self.threads.max(1) * self.memory_per_thread
    }
}

/// What a query returned: how many documents match in total, and the records of one page of them.
#[cfg(test)]
pub struct Page {
    /// The size of the whole result set, which the status bar shows.
    pub total: usize,
    /// The records of the requested page, in the requested order.
    pub records: Vec<FileRecord>,
}

/// A drive's index.
pub struct SearchEngine {
    index: Index,
    fields: Fields,
    reader: IndexReader,
}

impl SearchEngine {
    /// Opens the index in `dir`, creating it when there is none, and rebuilding it when it was
    /// written under another [`SCHEMA_VERSION`].
    pub fn open(dir: impl AsRef<Path>) -> tantivy::Result<SearchEngine> {
        let dir = dir.as_ref().to_path_buf();
        if reusable(&dir)? {
            return Self::open_existing(dir);
        }
        Self::create_in(dir)
    }

    /// Opens an index directory that already holds an index of [`SCHEMA_VERSION`].
    fn open_existing(dir: PathBuf) -> tantivy::Result<SearchEngine> {
        let index = Index::open(MmapDirectory::open(&dir)?)?;
        Self::finish(index)
    }

    /// Wipes `dir` and creates a new, empty index there.
    pub fn create_in(dir: impl AsRef<Path>) -> tantivy::Result<SearchEngine> {
        let dir = dir.as_ref().to_path_buf();
        reset_dir(&dir)?;
        let (schema, _) = build_schema();
        let index = Index::create(MmapDirectory::open(&dir)?, schema, tantivy::IndexSettings::default())?;
        fs::write(dir.join(VERSION_FILE), SCHEMA_VERSION.to_string())?;
        Self::finish(index)
    }

    fn finish(index: Index) -> tantivy::Result<SearchEngine> {
        super::tokenizer::install(&index)?;
        let fields = Fields::from_schema(&index.schema())
            .ok_or_else(|| tantivy::TantivyError::SchemaError("the index has an unknown schema".into()))?;
        // OnCommitWithDelay: a commit made by the writer thread becomes visible to the UI without
        // a reload per keystroke, and the delay keeps a burst of commits from reloading repeatedly.
        let reader = index.reader_builder().reload_policy(ReloadPolicy::OnCommitWithDelay).try_into()?;
        Ok(SearchEngine { index, fields, reader })
    }

    /// The index itself, for callers that need Tantivy directly.
    #[cfg(test)]
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Reads the index again: the searcher then sees every commit made so far.
    #[cfg(test)]
    pub fn reload(&self) -> tantivy::Result<()> {
        self.reader.reload()
    }

    /// How many documents are searchable, deleted ones excluded.
    pub fn doc_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    /// Replaces the whole index with `records` and returns how many were written. This is the
    /// full-scan path: one writer, one commit, and no writer left behind. The settings come from
    /// [`BuildConfig::from_env`].
    pub fn bulk_fill(&self, records: impl IntoIterator<Item = FileRecord>) -> tantivy::Result<usize> {
        self.bulk_fill_with(records, BuildConfig::from_env())
    }

    /// [`SearchEngine::bulk_fill`] with explicit build settings.
    ///
    /// A build on an empty index keeps the segments its threads write and never merges them: a
    /// merge would rewrite exactly the bytes that were just written, and the segments are
    /// searchable as they are. A build over an index that already holds documents does merge, so
    /// that the documents it deleted are reclaimed rather than left behind as tombstones.
    pub fn bulk_fill_with(&self, records: impl IntoIterator<Item = FileRecord>, config: BuildConfig) -> tantivy::Result<usize> {
        let existing = self.reader.searcher().num_docs();
        let mut writer = self.index.writer_with_num_threads(config.threads.max(1), config.memory_budget())?;
        if existing == 0 && !config.merge {
            writer.set_merge_policy(Box::new(NoMergePolicy));
        }
        writer.delete_all_documents()?;
        let mut written = 0;
        for record in records {
            writer.add_document(record.to_document(&self.fields))?;
            written += 1;
        }
        writer.commit()?;
        // The merges belong to this build: waiting here means the writer thread, its buffer and
        // its merge threads are all gone before the caller carries on.
        writer.wait_merging_threads()?;
        self.reader.reload()?;
        Ok(written)
    }

    /// A batching writer for incremental changes (see [`super::writer`]).
    #[cfg(test)]
    pub fn writer(&self, config: BatchConfig) -> tantivy::Result<BatchWriter> {
        BatchWriter::spawn(&self.index, config)
    }

    /// Runs `query` and returns one page of results plus the total count.
    ///
    /// When the query is exact (every clause became a Tantivy query), only `limit` documents are
    /// ever ranked into the page: `and_offset` makes Tantivy skip the first `offset` matches, and
    /// the stored fields are read for those `limit` documents alone, so a query that matches
    /// millions of files still costs one page of memory.
    ///
    /// A query with a [`super::query::Verify`] — a multi-gram substring, a `regex:`, a bare `*` —
    /// cannot be paged that way, because the count and the page both depend on a check per
    /// document. That path decodes the candidates, decides each one and sorts the survivors by the
    /// key it read from the same document; the sorting reads nothing twice. It is bounded by the
    /// number of *matches*, which is what makes a broad substring the slow case (§6).
    #[cfg(test)]
    pub fn search(&self, query: &Query, sort: Sort, limit: usize, offset: usize) -> tantivy::Result<Page> {
        let (total, items) = self.ranked(query, sort, offset.saturating_add(limit))?;
        let addresses = items.into_iter().skip(offset).take(limit).map(|(_, address)| address).collect();
        let records = self.records_of(&self.reader.searcher(), addresses)?;
        Ok(Page { total, records })
    }

    /// The first `limit` matches of `query` in `sort` order, as the address of each document and the
    /// key it is ordered by — without decoding a single document.
    ///
    /// This is what a caller that has several volumes needs: the keys of two volumes can be
    /// compared to interleave their results, and only the rows that end up on screen are decoded
    /// (see [`super::volumes::Volumes::search`]). The total is of the whole result set, not of the
    /// returned prefix.
    ///
    /// An exact query ranks through Tantivy's own collector. A query with a [`super::query::Verify`]
    /// has to decide every candidate itself, so it reads the whole result set and keeps the first
    /// `limit` of the survivors; that is the same bound [`SearchEngine::search`] has always had.
    pub fn ranked(&self, query: &Query, sort: Sort, limit: usize) -> tantivy::Result<(usize, Vec<(Key, DocAddress)>)> {
        let plan = translate(query, &self.fields)?;
        let searcher = self.reader.searcher();
        match &plan.verify {
            None => self.ranked_exact(&searcher, &*plan.query, sort, limit),
            Some(verify) => {
                let mut survivors = self.survivors(&searcher, &*plan.query, &**verify, sort)?;
                // Stable, so rows with the same key keep the order the segments produced them in.
                survivors.sort_by(|a, b| a.0.cmp(&b.0));
                if sort.descending {
                    survivors.reverse();
                }
                let total = survivors.len();
                survivors.truncate(limit);
                Ok((total, survivors))
            }
        }
    }

    /// The fast path of [`SearchEngine::ranked`]: Tantivy ranks and truncates, the keys come from
    /// the same fast fields the sort reads.
    fn ranked_exact(
        &self,
        searcher: &Searcher,
        query: &dyn TantivyQuery,
        sort: Sort,
        limit: usize,
    ) -> tantivy::Result<(usize, Vec<(Key, DocAddress)>)> {
        let order = if sort.descending { Order::Desc } else { Order::Asc };
        let top = TopDocs::with_limit(limit.max(1));
        match sort.key {
            SortKey::Name => {
                let (count, page) = searcher.search(query, &(Count, top.order_by_string_fast_field("name_lower", order)))?;
                Ok((count, page.into_iter().map(|(name, address)| (Key::Text(name.unwrap_or_default()), address)).collect()))
            }
            SortKey::Path => {
                let (count, page) = searcher.search(query, &(Count, top.order_by_string_fast_field("path_lower", order)))?;
                Ok((count, page.into_iter().map(|(path, address)| (Key::Text(path.unwrap_or_default()), address)).collect()))
            }
            SortKey::Size => {
                let (count, page) = searcher.search(query, &(Count, top.order_by_u64_field("size", order)))?;
                // A document always carries both fast fields; a missing one sorts as zero rather
                // than dropping the document from the result set.
                Ok((count, page.into_iter().map(|(size, address)| (Key::Count(size.unwrap_or(0)), address)).collect()))
            }
            SortKey::Modified => {
                let (count, page) = searcher.search(query, &(Count, top.order_by_fast_field::<i64>("modified", order)))?;
                Ok((count, page.into_iter().map(|(time, address)| (Key::Date(time.unwrap_or(0)), address)).collect()))
            }
        }
    }

    /// The record of one document, for a caller that has an address from [`SearchEngine::ranked`].
    pub fn record(&self, address: DocAddress) -> tantivy::Result<FileRecord> {
        let document: TantivyDocument = self.reader.searcher().doc(address)?;
        self.record_of(&document, address)
    }

    /// The candidates that pass the checks, each with the key its place in the result depends on.
    ///
    /// The checks read the name and the path from the **stored document**, not from the fast
    /// fields: a Tantivy string fast field is dictionary-encoded, so reading one value costs a
    /// term-dictionary lookup (~1.1 µs), while decoding the whole document costs about 2.2 µs and
    /// yields every field at once. Measured both ways on a million files: 180 ms against 274-340 ms
    /// for the same query, so this is the cheaper source of text.
    fn survivors(
        &self,
        searcher: &Searcher,
        query: &dyn TantivyQuery,
        verify: &dyn Fn(&Row<'_>) -> bool,
        sort: Sort,
    ) -> tantivy::Result<Vec<(Key, DocAddress)>> {
        let addresses: Vec<DocAddress> = searcher.search(query, &AddressCollector)?;
        let mut survivors = Vec::with_capacity(addresses.len());
        for address in addresses {
            let document: TantivyDocument = searcher.doc(address)?;
            let record = self.record_of(&document, address)?;
            let row = Row {
                name: &record.name,
                path: &record.path,
                is_dir: record.is_dir,
                size: record.size,
                modified: record.modified,
            };
            if verify(&row) {
                survivors.push((Key::of(sort.key, &record.name, &record.path, record.size, record.modified), address));
            }
        }
        Ok(survivors)
    }

    /// The records of `addresses`, read from the document store.
    #[cfg(test)]
    fn records_of(&self, searcher: &Searcher, addresses: Vec<DocAddress>) -> tantivy::Result<Vec<FileRecord>> {
        let mut records = Vec::with_capacity(addresses.len());
        for address in addresses {
            let document: TantivyDocument = searcher.doc(address)?;
            records.push(self.record_of(&document, address)?);
        }
        Ok(records)
    }

    /// One document as a record. A document without its stored fields is a broken index, not a
    /// document to skip: skipping would silently return fewer rows than the page asked for.
    fn record_of(&self, document: &TantivyDocument, address: DocAddress) -> tantivy::Result<FileRecord> {
        FileRecord::from_document(document, &self.fields)
            .ok_or_else(|| tantivy::TantivyError::SchemaError(format!("stored fields are missing from document {address:?}")))
    }

    /// How many documents `query` matches, without ranking any of them.
    #[cfg(test)]
    pub fn count(&self, query: &Query) -> tantivy::Result<usize> {
        let plan = translate(query, &self.fields)?;
        let searcher = self.reader.searcher();
        match &plan.verify {
            None => searcher.search(&*plan.query, &Count),
            Some(verify) => Ok(self
                .survivors(&searcher, &*plan.query, &**verify, Sort::default())?
                .len()),
        }
    }
}

/// The sort key of a scanned row, in one type so the four columns can share one `sort`.
///
/// Also what [`super::volumes::Volumes`] compares to interleave two volumes' results: one search
/// orders by one column, so a list is either all names, all sizes or all dates.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    /// A name or a path, lowercased.
    Text(String),
    /// A size in bytes.
    Count(u64),
    /// A last write time, in FILETIME ticks.
    Date(i64),
}

impl Key {
    /// The key `sort` orders by. The name and the path are lowercased here, because the columns
    /// they are compared as are lowercased.
    fn of(sort: SortKey, name: &str, path: &str, size: u64, modified: i64) -> Key {
        match sort {
            SortKey::Name => Key::Text(name.to_lowercase()),
            SortKey::Path => Key::Text(path.to_lowercase()),
            SortKey::Size => Key::Count(size),
            SortKey::Modified => Key::Date(modified),
        }
    }
}

/// Collects the addresses of every document a query matches, for the checks that follow.
struct AddressCollector;

impl Collector for AddressCollector {
    type Fruit = Vec<DocAddress>;
    type Child = AddressChild;

    fn for_segment(&self, segment_ord: SegmentOrdinal, _segment: &SegmentReader) -> tantivy::Result<AddressChild> {
        Ok(AddressChild { segment_ord, addresses: Vec::new() })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, children: Vec<Vec<DocAddress>>) -> tantivy::Result<Vec<DocAddress>> {
        Ok(children.into_iter().flatten().collect())
    }
}

struct AddressChild {
    segment_ord: SegmentOrdinal,
    addresses: Vec<DocAddress>,
}

impl SegmentCollector for AddressChild {
    type Fruit = Vec<DocAddress>;

    fn collect(&mut self, doc: DocId, _score: Score) {
        self.addresses.push(DocAddress::new(self.segment_ord, doc));
    }

    fn harvest(self) -> Vec<DocAddress> {
        self.addresses
    }
}

/// Whether `dir` holds an index of this schema version, so it can simply be opened.
fn reusable(dir: &Path) -> io::Result<bool> {
    if !dir.join("meta.json").exists() {
        return Ok(false);
    }
    Ok(read_version(dir)? == Some(SCHEMA_VERSION))
}

/// The version stamp of the index in `dir`, `Ok(None)` when there is none.
fn read_version(dir: &Path) -> io::Result<Option<u32>> {
    let path = dir.join(VERSION_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => Ok(text.trim().parse().ok()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Empties `dir` (creating it if needed) so a fresh index can be created there.
///
/// Only an index directory may be wiped: one that is empty, holds a Tantivy `meta.json`, or holds
/// this module's version file. Anything else is refused, so a wrong path cannot delete a folder
/// that was not ours.
fn reset_dir(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        return fs::create_dir_all(dir);
    }
    let holds_index = ["meta.json", VERSION_FILE].iter().any(|name| dir.join(name).exists());
    let mut entries = fs::read_dir(dir)?;
    if !holds_index && entries.next().is_some() {
        return Err(io::Error::other(format!("{} is not an index directory", dir.display())));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}