//! The benchmark: the same synthetic volume, indexed by both engines, measured and compared.
//!
//! Ignored by default because it takes minutes and a gigabyte of temporary disk at the sizes that
//! matter. Run it with:
//!
//! ```text
//! cargo test --release bench_synthetic_volume -- --ignored --nocapture
//! ANYTHING_BENCH_DOCS=1000000 cargo test --release bench_synthetic_volume -- --ignored --nocapture
//! ```
//!
//! It reports, for each engine: build time, private bytes (the heap the process committed, which is
//! what the migration is about), working set, index size on disk, and the latency of the same
//! queries. The two engines' answers are compared first: a benchmark of a wrong index is worthless.

use super::*;
use crate::index::{ATTR_DIRECTORY, Index, Source, SortKey, VolumeBuilder, VolumeIndex};
use crate::search::{Query, SearchOptions, Sort, search as search_old};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many files the benchmark indexes: `ANYTHING_BENCH_DOCS`, 200 000 by default.
fn doc_count() -> usize {
    std::env::var("ANYTHING_BENCH_DOCS").ok().and_then(|v| v.parse().ok()).unwrap_or(200_000)
}

/// A deterministic pseudo-random source, so two runs index exactly the same volume.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn pick<'a>(&mut self, items: &'a [&'a str]) -> &'a str {
        items[(self.next() % items.len() as u64) as usize]
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

const WORDS: [&str; 24] = [
    "report", "invoice", "main", "index", "photo", "scan", "notes", "draft", "archive", "backup", "data", "config", "log", "cache",
    "temp", "image", "video", "audio", "document", "sheet", "readme", "项目", "résumé", "Übersicht",
];
const EXTS: [&str; 12] = ["rs", "txt", "md", "toml", "json", "jpg", "png", "pdf", "docx", "xlsx", "bin", "log"];

/// A synthetic volume of roughly `files` files in a folder tree, as the old engine builds one.
fn synthetic_volume(files: usize) -> VolumeIndex {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut b = VolumeBuilder::new('C');
    // One folder per 40 files, hung a few levels deep under the root, so paths are realistic.
    let folders = (files / 40).max(1);
    let mut ids: Vec<u32> = vec![0];
    let mut parents: Vec<usize> = vec![0];
    let mut base = 1_500_000_000i64;
    for i in 0..folders {
        let parent = if i < 8 { 0 } else { ids[1 + (rng.below(i as u64) as usize) % ids.len()] };
        let name = format!("{}{}", rng.pick(&WORDS), rng.below(1000));
        base += 137;
        let id = b.push(&name, parent, ATTR_DIRECTORY, 0, base);
        ids.push(id);
        parents.push(parent as usize);
    }
    for i in 0..files {
        let folder = ids[1 + (rng.below(ids.len() as u64 - 1) as usize)];
        let name = format!(
            "{}{}{}{}.{}",
            rng.pick(&WORDS),
            rng.pick(&WORDS),
            i,
            if i % 7 == 0 { "-draft" } else { "" },
            rng.pick(&EXTS)
        );
        let size = rng.below(4 << 20);
        base += 61;
        b.push(&name, folder, 0, size, base);
    }
    let _ = parents;
    b.finish(Source::Walk, Duration::ZERO)
}

/// Committed private bytes and the working set of this process, in bytes.
#[cfg(windows)]
fn memory() -> (usize, usize) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a zeroed PROCESS_MEMORY_COUNTERS with its own size in `cb`, which is what the call
    // documents; it writes only into that struct.
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) == 0 {
            return (0, 0);
        }
        (counters.PagefileUsage as usize, counters.WorkingSetSize as usize)
    }
}

#[cfg(not(windows))]
fn memory() -> (usize, usize) {
    (0, 0)
}

/// The highest committed private bytes and working set this process has reached, in bytes. Read
/// after a phase, it is that phase's peak, because nothing before it asked for as much.
#[cfg(windows)]
fn peak_memory() -> (usize, usize) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: as in `memory`: a zeroed PROCESS_MEMORY_COUNTERS of the size passed in `cb`.
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) == 0 {
            return (0, 0);
        }
        (counters.PeakPagefileUsage as usize, counters.PeakWorkingSetSize as usize)
    }
}

#[cfg(not(windows))]
fn peak_memory() -> (usize, usize) {
    (0, 0)
}

fn mib(bytes: usize) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// The bytes of every file below `dir`.
fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() { dir_size(&path) } else { entry.metadata().map(|m| m.len()).unwrap_or(0) }
        })
        .sum()
}

/// Prints what the index on disk is made of, per component and per field: the term dictionaries,
/// the postings, the fast fields and the document store, largest first. This is the budget that
/// decides what a schema change can save, so it is printed with every run.
fn print_space_breakdown(engine: &SearchEngine) {
    use std::collections::BTreeMap;
    fn add(
        parts: &mut BTreeMap<(String, String), u64>,
        component: &str,
        fields: &tantivy::space_usage::PerFieldSpaceUsage,
    ) {
        for field in fields.fields() {
            *parts.entry((component.to_string(), field.field_name().to_string())).or_default() +=
                field.total().get_bytes();
        }
    }
    let Ok(reader) = engine.index().reader() else { return };
    let Ok(usage) = reader.searcher().space_usage() else { return };
    let mut parts: BTreeMap<(String, String), u64> = BTreeMap::new();
    for segment in usage.segments() {
        add(&mut parts, "termdict", segment.termdict());
        add(&mut parts, "postings", segment.postings());
        add(&mut parts, "fastfields", segment.fast_fields());
        add(&mut parts, "fieldnorms", segment.fieldnorms());
        *parts.entry(("store".to_string(), "-".to_string())).or_default() += segment.store().total().get_bytes();
    }
    let total: u64 = parts.values().sum();
    let mut rows: Vec<((String, String), u64)> = parts.into_iter().collect();
    rows.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
    println!("\n{:<12} {:<12} {:>10} {:>7}", "component", "field", "size", "share");
    for ((component, field), bytes) in rows {
        if bytes == 0 {
            continue;
        }
        let share = if total > 0 { 100.0 * bytes as f64 / total as f64 } else { 0.0 };
        println!("{component:<12} {field:<12} {:>10} {:>6.1}%", mib(bytes as usize), share);
    }
    println!("{:<12} {:<12} {:>10}", "", "total", mib(total as usize));
}

const BENCH_QUERIES: [&str; 10] = [
    "report",
    "invoice",
    "draft",
    "report2026",
    "ext:rs",
    "ext:pdf size:>1mb",
    "size:>2mb",
    "dm:>2025-01-01",
    "report !draft",
    "*.json",
];

#[test]
#[ignore = "benchmark: indexes a synthetic volume of hundreds of thousands of files"]
fn bench_synthetic_volume() {
    let files = doc_count();
    println!("\n=== Anything index benchmark: {files} files ===");
    let (private_before, rss_before) = memory();
    println!("process before: {} private, {} working set", mib(private_before), mib(rss_before));

    // ── The in-memory engine ────────────────────────────────────────────────
    let start = Instant::now();
    let volume = Arc::new(synthetic_volume(files));
    let build_old = start.elapsed();
    let (private_old, rss_old) = memory();
    let index = Index::default().with_volume(Arc::clone(&volume));
    let entries = (1..volume.slots() as u32)
        .filter(|&idx| volume.entry(idx).parent != crate::index::NONE)
        .count();
    println!(
        "in-memory: build {:.1}s, private {} (+{}), working set {} (+{}) over {entries} entries",
        build_old.as_secs_f64(),
        mib(private_old),
        mib(private_old.saturating_sub(private_before)),
        mib(rss_old),
        mib(rss_old.saturating_sub(rss_before)),
    );

    // ── The Tantivy engine ──────────────────────────────────────────────────
    // The records are built one at a time from the volume that is already in memory, never
    // collected: a `Vec<FileRecord>` of this size would add its own 300 MB of paths to the heap
    // and that number would then be read as the index's cost.
    let dir = std::env::temp_dir().join(format!("anything-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let start = Instant::now();
    let engine = SearchEngine::open(&dir).expect("open the index");
    let build_new = start.elapsed();
    let (private_index, rss_index) = memory();
    println!(
        "tantivy:   open {:.2}s, private {} (+{}), working set {} before filling",
        build_new.as_secs_f64(),
        mib(private_index),
        mib(private_index.saturating_sub(private_old)),
        mib(rss_index)
    );
    let start = Instant::now();
    let records = (1..volume.slots() as u32)
        .filter(|&idx| volume.entry(idx).parent != crate::index::NONE)
        .map(|idx| {
            let entry = volume.entry(idx);
            FileRecord::new(volume.full_path(idx), entry.size, entry.mtime, entry.is_dir())
        });
    let config = BuildConfig::from_env();
    let written = engine.bulk_fill_with(records, config).expect("fill");
    let fill = start.elapsed();
    let (private_new, rss_new) = memory();
    let (peak_private, peak_rss) = peak_memory();
    println!(
        "tantivy:   fill {:.1}s ({:.0} docs/s, {written} docs), private {} (+{} over the in-memory engine), working set {}, peak private {} / working set {}",
        fill.as_secs_f64(),
        written as f64 / fill.as_secs_f64(),
        mib(private_new),
        mib(private_new.saturating_sub(private_old)),
        mib(rss_new),
        mib(peak_private),
        mib(peak_rss)
    );
    println!("tantivy:   build settings: {} threads x {} (merge {})", config.threads, mib(config.memory_per_thread), config.merge);
    println!("tantivy:   index on disk {}", mib(dir_size(&dir) as usize));
    print_space_breakdown(&engine);

    // ── Queries ─────────────────────────────────────────────────────────────
    // The old engine is timed as the UI uses it: every hit, fully sorted. The new one is timed as
    // the UI will use it: the first 100 rows, with the total count in the same pass.
    println!("\n{:<28} {:>10} {:>10} {:>9} {:>6}", "query", "old all", "new 100", "hits", "same");
    for text in BENCH_QUERIES {
        let query = Query::parse(text, SearchOptions::default()).expect("query parses");
        let mut old_ms = f64::MAX;
        let mut old_hits = 0;
        for _ in 0..3 {
            let start = Instant::now();
            let hits = search_old(&index, &query, Sort { key: SortKey::Name, descending: false }, &|| false).expect("search");
            old_ms = old_ms.min(start.elapsed().as_secs_f64() * 1000.0);
            old_hits = hits.len();
        }
        let total = engine.count(&query).expect("count");
        let mut new_ms = f64::MAX;
        for _ in 0..3 {
            let start = Instant::now();
            let page = engine.search(&query, Sort { key: SortKey::Name, descending: false }, 100, 0).expect("search");
            new_ms = new_ms.min(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(page.total, total);
        }
        println!(
            "{:<28} {:>10.2} {:>10.2} {:>9} {:>6}",
            text,
            old_ms,
            new_ms,
            total,
            if total == old_hits { "yes" } else { "NO" }
        );
        assert_eq!(total, old_hits, "the engines disagree on {text:?}");
    }
    // Read last, when the queries have walked the whole index: mmap pages that were touched.
    let (private_final, rss_final) = memory();
    println!(
        "\nafter the queries: private {} (+{} over the in-memory engine), working set {}",
        mib(private_final),
        mib(private_final.saturating_sub(private_old)),
        mib(rss_final)
    );
    let _ = std::fs::remove_dir_all(&dir);
    println!();
}