//! Tests of the Tantivy engine, and the differential test that keeps it honest.
//!
//! The engine is only useful if it answers exactly what [`crate::search`] answers, so most of what
//! is here builds one synthetic tree, fills both engines from it, and compares their results for
//! the whole query language: same paths, in the same order, for every sort.

use super::*;
use crate::index::{ATTR_DIRECTORY, ATTR_HIDDEN, Index, Source, SortKey, VolumeBuilder, VolumeIndex};
use crate::search::{Query, SearchOptions, Sort, search as search_old};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

// ─── Fixtures ───────────────────────────────────────────────────────────────

/// A unique directory under the system temporary folder, removed on drop.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "anything-tantivy-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create the test directory");
        TempDir(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One synthetic tree: an `Index` for the old engine and the records for the new one, both
/// describing the same entries, so a difference in any answer is the engines' fault.
struct Tree {
    index: Index,
    records: Vec<FileRecord>,
}

/// The tree every test uses: nested folders, names with dots and spaces and digits, mixed case and
/// non-ASCII names, empty files, folders with contents, distinct sizes and dates. Names are unique
/// across the whole tree so that comparing two *orders* of the same result is meaningful.
fn tree() -> Tree {
    let mut b = VolumeBuilder::new('C');
    // Each folder with the slot (in this list, 0 being the root) it hangs under.
    let folders: [(&str, usize); 6] =
        [("docs", 0), ("src", 0), ("main", 1), ("Pictures", 0), ("empty folder", 0), ("Ärger", 0)];
    let mut ids = vec![0u32]; // ids[slot] is the entry id of that folder
    for (i, (name, parent)) in folders.iter().enumerate() {
        let id = b.push(name, ids[*parent], ATTR_DIRECTORY, 0, 1_500_000_000 + i as i64);
        ids.push(id);
    }
    // A fixed, deterministic set of names: no random source, so a failure is reproducible.
    let stems = [
        "main", "report", "draft", "MAIN_Report", "notes", "a c", "x1", "abc", "zz top", "日本",
        "index", "lib", "readme", "data", "payload", "archive", "photo", "scan", "todo", "empty",
    ];
    let exts = ["rs", "txt", "md", "toml", "rs", "jpg", "bin", ""];
    let mut n = 0u32;
    for (i, stem) in stems.iter().enumerate() {
        for (j, ext) in exts.iter().enumerate() {
            let name = if ext.is_empty() { format!("{stem}{i}{j}") } else { format!("{stem}{i}{j}.{ext}") };
            let folder = ids[(i + j) % ids.len()];
            let size = ((i * 37 + j * 11) % 9000) as u64;
            let mtime = 1_600_000_000 + (i as i64) * 86_400 + j as i64;
            let attrs = if (i + j) % 13 == 0 { ATTR_HIDDEN } else { 0 };
            b.push(&name, folder, attrs, size, mtime);
            n += 1;
        }
    }
    assert!(n > 100, "the fixture must be big enough to be interesting");
    let volume = b.finish(Source::Walk, Duration::ZERO);
    let records = records_of(&volume);
    let index = Index::default().with_volume(Arc::new(volume));
    Tree { index, records }
}

/// The records of `volume`, taken from the finished index so folder sizes are its aggregated ones.
fn records_of(volume: &VolumeIndex) -> Vec<FileRecord> {
    (1..volume.slots() as u32)
        .filter(|&idx| volume.entry(idx).parent != crate::index::NONE)
        .map(|idx| {
            let entry = volume.entry(idx);
            FileRecord::new(volume.full_path(idx), entry.size, entry.mtime, entry.is_dir())
        })
        .collect()
}

fn engine_with(records: &[FileRecord]) -> (TempDir, SearchEngine) {
    let dir = TempDir::new();
    let engine = SearchEngine::open(dir.path()).expect("open the index");
    engine.bulk_fill(records.iter().cloned()).expect("fill the index");
    (dir, engine)
}

// ─── The differential test ──────────────────────────────────────────────────

fn old_paths(index: &Index, text: &str, options: SearchOptions, sort: Sort) -> Vec<String> {
    let query = Query::parse(text, options).unwrap_or_else(|e| panic!("{text:?} does not parse: {e}"));
    let hits = search_old(index, &query, sort, &|| false).expect("the search is not cancelled");
    hits.iter().map(|hit| index.volume(hit.vol).full_path(hit.idx)).collect()
}

fn new_paths(engine: &SearchEngine, text: &str, options: SearchOptions, sort: Sort) -> Vec<String> {
    let query = Query::parse(text, options).unwrap_or_else(|e| panic!("{text:?} does not parse: {e}"));
    let total = engine.count(&query).expect("count");
    let page = engine.search(&query, sort, total.max(1), 0).expect("search");
    assert_eq!(page.total, total, "{text:?}: the count and the page disagree");
    page.records.into_iter().map(|r| r.path).collect()
}

#[test]
fn both_engines_answer_the_whole_language_alike() {
    let tree = tree();
    let (_dir, engine) = engine_with(&tree.records);
    let queries = [
        // Substrings, including the lengths the gram index cannot answer directly.
        "main",
        "MAIN",
        "ai",
        "a",
        "readme",
        "日本",
        "zz top",
        "a c",
        "nomatchanywhere",
        // Alternatives, negation, phrases.
        "report|draft",
        "report !draft",
        "!draft",
        "!report !draft",
        "\"a c\"",
        "\"!report\"",
        // Wildcards, on names and on paths.
        "*.rs",
        "a?c*",
        "*report*",
        "*.toml|*.md",
        "docs\\*.rs",
        // Filters.
        "ext:rs",
        "ext:rs;toml",
        "ext:RS",
        "ext:",
        "!ext:rs",
        "file:report",
        "folder:src",
        "folder:",
        "!folder:src",
        "size:>5000",
        "size:<=10",
        "size:1kb..4kb",
        "size:empty",
        "size:=0",
        "dm:>2020-09-20",
        "dm:2020-09-20..2020-09-25",
        "dm:7d",
        // Paths.
        "path:docs",
        "docs\\",
        "c:\\",
        // Regular expressions.
        "regex:^main",
        "regex:0\\.rs$",
        "regex:[0-9]{2}\\.rs",
        // Combinations.
        "ext:rs report",
        "ext:txt size:>1000 !draft",
        "",
    ];
    for text in queries {
        for sort in [
            Sort { key: SortKey::Name, descending: false },
            Sort { key: SortKey::Name, descending: true },
            Sort { key: SortKey::Size, descending: true },
            Sort { key: SortKey::Modified, descending: false },
        ] {
            let old = old_paths(&tree.index, text, SearchOptions::default(), sort);
            let new = new_paths(&engine, text, SearchOptions::default(), sort);
            assert_eq!(old, new, "query {text:?} differs, sorted by {:?} descending={}", sort.key, sort.descending);
        }
        // The path column is the one deliberate difference: the in-memory engine groups entries by
        // their parent folder's pre-order rank, while the Tantivy engine sorts the path text. The
        // two agree on *which* entries match, so that is what is compared here; the ordering is
        // pinned down on its own below.
        let mut old = old_paths(&tree.index, text, SearchOptions::default(), Sort { key: SortKey::Path, descending: false });
        let mut new = new_paths(&engine, text, SearchOptions::default(), Sort { key: SortKey::Path, descending: false });
        old.sort();
        new.sort();
        assert_eq!(old, new, "query {text:?} returns different entries sorted by path");
        // And the same query with the options that change the meaning.
        for options in [
            SearchOptions { match_case: true, ..SearchOptions::default() },
            SearchOptions { match_path: true, ..SearchOptions::default() },
        ] {
            let old = old_paths(&tree.index, text, options, Sort::default());
            let new = new_paths(&engine, text, options, Sort::default());
            assert_eq!(old, new, "query {text:?} differs with {options:?}");
        }
    }
}

/// The path column sorts the path text, case-insensitively: `C:\docs\x` comes before `C:\src\x`,
/// and a folder's own children follow it rather than its name's neighbours elsewhere.
#[test]
fn the_path_column_sorts_the_path_text() {
    let (_dir, engine) = engine_with(&[
        FileRecord::new(r"C:\src\main.rs", 1, 1, false),
        FileRecord::new(r"C:\Docs\main.rs", 2, 1, false),
        FileRecord::new(r"C:\docs\a\main.rs", 3, 1, false),
        FileRecord::new(r"C:\main.rs", 4, 1, false),
    ]);
    let paths = new_paths(&engine, "main", SearchOptions::default(), Sort { key: SortKey::Path, descending: false });
    assert_eq!(
        paths,
        [
            r"C:\docs\a\main.rs".to_string(),
            r"C:\Docs\main.rs".to_string(),
            r"C:\main.rs".to_string(),
            r"C:\src\main.rs".to_string(),
        ]
    );
    // The path column of a scan (a query with a check) sorts the same way as the fast path.
    let scanned = new_paths(&engine, "main regex:^main", SearchOptions::default(), Sort { key: SortKey::Path, descending: false });
    assert_eq!(scanned, paths, "a scanned path order must match the fast one");
}

#[test]
fn the_regex_toggle_means_the_same_in_both_engines() {
    let tree = tree();
    let (_dir, engine) = engine_with(&tree.records);
    let options = SearchOptions { regex: true, ..SearchOptions::default() };
    for text in ["^main", "0\\.rs$", "^[a-z]+[0-9]", "日本", "nomatch"] {
        let old = old_paths(&tree.index, text, options, Sort::default());
        let new = new_paths(&engine, text, options, Sort::default());
        assert_eq!(old, new, "regex {text:?} differs");
    }
}

#[test]
fn a_query_the_gram_index_cannot_answer_is_still_exact() {
    let tree = tree();
    let (_dir, engine) = engine_with(&tree.records);
    // One and two characters go through the term dictionary; three and more through the grams.
    for (text, expected) in [("ai", true), ("a", true), ("zz", true), ("xyz", false), ("ain", true)] {
        let paths = new_paths(&engine, text, SearchOptions::default(), Sort::default());
        let names_hit = !paths.is_empty();
        assert_eq!(names_hit, expected, "the query {text:?} returned {paths:?}");
    }
}

#[test]
fn a_star_wildcard_is_decided_per_document() {
    // `*` is every name, and a name can be empty: a volume root is stored as `C:\` with no name, so
    // the term dictionary has nothing for it and the wildcard has to be checked against the record.
    let tree = tree();
    let mut records = tree.records.clone();
    records.push(FileRecord::new(r"C:\", 0, 1, true));
    let (_dir, engine) = engine_with(&records);
    for pattern in ["*", "**", "***"] {
        let paths = new_paths(&engine, pattern, SearchOptions::default(), Sort::default());
        assert_eq!(paths.len(), records.len(), "{pattern:?} misses records");
        assert!(paths.contains(&r"C:\".to_string()), "{pattern:?} misses the nameless root");
    }
    // The same pattern against the path: every record has one, so the count must match too.
    let by_path = SearchOptions { match_path: true, ..SearchOptions::default() };
    let paths = new_paths(&engine, "*", by_path, Sort::default());
    assert_eq!(paths.len(), records.len(), "a path wildcard misses records");
    // With something to narrow it, the wildcard still narrows instead of scanning everything.
    let narrowed = new_paths(&engine, "main*", SearchOptions::default(), Sort::default());
    let expected = records.iter().filter(|r| r.name.to_lowercase().starts_with("main")).count();
    assert_eq!(narrowed.len(), expected, "{narrowed:?}");
    assert!(!narrowed.is_empty() && narrowed.len() < records.len());
}

// ─── The engine itself ─────────────────────────────────────────────────────

#[test]
fn an_index_survives_a_reopen() {
    let tree = tree();
    let dir = TempDir::new();
    {
        let engine = SearchEngine::open(dir.path()).expect("open");
        assert_eq!(engine.bulk_fill(tree.records.iter().cloned()).unwrap(), tree.records.len());
        assert_eq!(engine.doc_count(), tree.records.len() as u64);
    }
    let engine = SearchEngine::open(dir.path()).expect("reopen");
    assert_eq!(engine.doc_count(), tree.records.len() as u64);
    let query = Query::parse("report", SearchOptions::default()).unwrap();
    assert_eq!(engine.count(&query).unwrap(), new_paths(&engine, "report", SearchOptions::default(), Sort::default()).len());
}

#[test]
fn a_page_is_the_same_slice_as_the_whole_list() {
    let tree = tree();
    let (_dir, engine) = engine_with(&tree.records);
    let sort = Sort { key: SortKey::Size, descending: true };
    let all = new_paths(&engine, "ext:rs", SearchOptions::default(), sort);
    assert!(all.len() > 10, "the fixture needs enough matches to page through");
    let query = Query::parse("ext:rs", SearchOptions::default()).unwrap();
    for (offset, limit) in [(0, 3), (2, 4), (all.len() - 1, 5), (all.len() + 5, 3)] {
        let page = engine.search(&query, sort, limit, offset).unwrap();
        assert_eq!(page.total, all.len(), "the total does not depend on the page");
        let expected: Vec<String> = all.iter().skip(offset).take(limit).cloned().collect();
        let got: Vec<String> = page.records.into_iter().map(|r| r.path).collect();
        assert_eq!(got, expected, "offset {offset} limit {limit}");
    }
}

#[test]
fn an_upsert_replaces_and_a_remove_drops() {
    let dir = TempDir::new();
    let engine = SearchEngine::open(dir.path()).expect("open");
    engine.bulk_fill([FileRecord::new(r"C:\a\one.txt", 1, 10, false)]).unwrap();
    let writer = engine.writer(BatchConfig::default()).unwrap();
    writer.send(Change::Upsert(FileRecord::new(r"C:\a\one.txt", 5000, 10, false))).unwrap();
    writer.send(Change::Upsert(FileRecord::new(r"C:\a\two.txt", 2, 10, false))).unwrap();
    writer.flush().unwrap();
    engine.reload().unwrap();
    assert_eq!(engine.doc_count(), 2);
    let query = Query::parse("size:>1000", SearchOptions::default()).unwrap();
    let page = engine.search(&query, Sort::default(), 10, 0).unwrap();
    assert_eq!(page.records.len(), 1, "the replaced document is the one with the new size");
    assert_eq!(page.records[0].path, r"C:\a\one.txt");
    writer.send(Change::Remove { path: r"C:\a\one.txt".into() }).unwrap();
    writer.flush().unwrap();
    writer.finish().unwrap();
    engine.reload().unwrap();
    assert_eq!(engine.doc_count(), 1);
}

#[test]
fn a_rebuild_replaces_the_whole_index() {
    let dir = TempDir::new();
    let engine = SearchEngine::open(dir.path()).expect("open");
    engine.bulk_fill([FileRecord::new(r"C:\a\one.txt", 1, 10, false)]).unwrap();
    assert_eq!(engine.doc_count(), 1);
    engine.bulk_fill([FileRecord::new(r"C:\b\two.txt", 1, 10, false)]).unwrap();
    assert_eq!(engine.doc_count(), 1, "the old document is gone");
    let query = Query::parse("two", SearchOptions::default()).unwrap();
    assert_eq!(engine.count(&query).unwrap(), 1);
}

#[test]
fn a_folder_is_not_a_file_with_an_extension() {
    let (_dir, engine) = engine_with(&[
        // A folder whose name looks like a file with an extension, and a real file beside it.
        FileRecord::new(r"C:\a\things.rs", 0, 1, true),
        FileRecord::new(r"C:\a\plan.rs", 100, 1, false),
    ]);
    let exts = new_paths(&engine, "ext:rs", SearchOptions::default(), Sort::default());
    assert_eq!(exts, vec![r"C:\a\plan.rs".to_string()], "only the file matches");
    let folders = new_paths(&engine, "folder:things", SearchOptions::default(), Sort::default());
    assert_eq!(folders, vec![r"C:\a\things.rs".to_string()]);
    let sizes = new_paths(&engine, "size:>0", SearchOptions::default(), Sort::default());
    assert_eq!(sizes, vec![r"C:\a\plan.rs".to_string()], "sizes are files only");
    let named = new_paths(&engine, "things", SearchOptions::default(), Sort::default());
    assert_eq!(named, vec![r"C:\a\things.rs".to_string()], "a name is a name, folder or not");
}

#[test]
fn another_schema_version_is_rebuilt_instead_of_opened() {
    let tree = tree();
    let dir = TempDir::new();
    SearchEngine::open(dir.path()).expect("open").bulk_fill(tree.records.iter().cloned()).unwrap();
    // An index stamped with another version: the fields may have moved, so it must not be opened.
    std::fs::write(dir.path().join("anything-schema"), "999").unwrap();
    let engine = SearchEngine::open(dir.path()).expect("open after the version change");
    assert_eq!(engine.doc_count(), 0, "the old documents are gone");
}

#[test]
fn a_foreign_directory_is_never_wiped() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("notes.txt"), "keep me").unwrap();
    let result = SearchEngine::open(dir.path());
    assert!(result.is_err(), "the directory is not an index and must not be emptied");
    assert_eq!(std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(), "keep me");
}

#[test]
fn the_index_stays_on_disk_and_the_budgets_are_bounded() {
    // Three properties the migration rests on: the entries end up in files rather than in a heap
    // array, the writer that keeps a live index current stays small, and a full build — which may
    // spend far more, since it is a one-off buffer — cannot be asked for more than its cap.
    assert!(BatchConfig::default().memory_budget <= 30_000_000, "the batch writer stays small");
    let build = BuildConfig::default();
    assert!(build.memory_budget() >= WRITER_MEMORY_BUDGET);
    assert!(build.threads >= 1 && build.threads <= 8, "threads: {}", build.threads);
    let tree = tree();
    let dir = TempDir::new();
    let engine = SearchEngine::open(dir.path()).expect("open");
    engine.bulk_fill(tree.records.iter().cloned()).unwrap();
    let mut files = 0;
    for entry in std::fs::read_dir(dir.path()).unwrap().flatten() {
        if entry.metadata().map(|m| m.is_file()).unwrap_or(false) {
            files += 1;
        }
    }
    assert!(files > 1, "a segment is written beside the metadata: {files} files");
}