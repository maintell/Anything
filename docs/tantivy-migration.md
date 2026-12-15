# Moving the index to Tantivy: diagnosis and design

This note records what the current index actually is, which contracts a replacement has to keep,
and how the Tantivy-based engine (`src/tantivy_engine/`) is designed. It is written before any
code of that engine, so every claim about the present state can be checked against `main`.

## 1. Where the index lives today

| Question | Answer | Evidence |
| --- | --- | --- |
| Core record store | One immutable `VolumeIndex` per drive: two `String` name arenas (as typed, lowercased) plus `Vec<Entry>` of 36-byte fixed structs, all in the process heap | `src/index.rs:74-87`, `src/index.rs:35-48` |
| Identity of an entry | `(volume letter, u32 slot)` — `Hit { vol: u8, idx: u32 }`, 8 bytes | `src/search.rs:52-56` |
| Paths | Not stored. Rebuilt on demand by walking parent ids | `src/index.rs:120-153` |
| Sort orders | Four precomputed `Vec<u32>` per volume (`by_name`, `by_path`, `by_size`, `by_date`), built with a parallel merge sort at build time | `src/index.rs:82-87`, `src/index.rs:341-355`, `src/index.rs:509-553` |
| Folder sizes | Sum of all files below, propagated up after the build | `src/index.rs:402-445` |
| Persistence | A private binary snapshot (`FFSIDX\0\x02`) of exactly those arrays, in `%LOCALAPPDATA%\Anything\index\<drive>.idx`, validated on load (tree shape, sort order, arena bounds) | `src/index.rs:573-580`, `src/index.rs:659-662`, `src/index.rs:749-905` |
| Search entry point | `search::search(&Index, &Query, Sort, cancelled) -> Option<Vec<Hit>>` — every match is materialised | `src/search.rs:636-643` |
| Query language | `Query::parse` → `Vec<Clause>` of `Test` (text / wildcard / regex / ext / folder / file / size / dm) | `src/search.rs:102-186`, `src/search.rs:223-386` |
| Matching | Parallel `memmem` substring / `globset` / `regex` over the precomputed order, one part per worker, merged | `src/search.rs:471-546`, `src/search.rs:552-633` |
| Background execution | One `search` thread, newest request wins, older ones cancelled by generation counter, unchanged snapshots cached per sort | `src/search.rs:794-901`, `src/search.rs:756-791` |
| UI binding | `TableBuilder` with `row count == hits.len()`; a visible row reads `v.name/v.parent_path/entry(hit.idx)`; sorting is a re-query; the selection is restored by `(lower_name, full_path)` | `src/app.rs:1319-1346`, `src/app.rs:1380-1387`, `src/search.rs:712-724` |

Costs of that layout, at the 36-byte `Entry`:

- Arithmetic puts 1 M entries at 36 MB of entries + ~28 MB of name arenas + 16 MB of sort orders
  ≈ **80 MB of heap**; 5 M entries ≈ **400 MB**, plus the result list the UI holds (`8 B` per hit)
  and the cached unfiltered list.
- Measured, 1.02 M entries cost **121 MiB of private bytes** (`§6`). The arithmetic is optimistic:
  the arenas grow in steps and the names in this corpus are ~20 characters each, twice.

## 2. What the search contract really requires

From `src/search.rs` and the UI, a replacement has to reproduce:

1. **Term semantics.** Whitespace = AND; `"..."` keeps spaces; `a|b` = OR; `!x` = NOT;
   `file:`/`folder:` prefix ANDed onto a term and negated with it; a term containing `\` or `/`
   matches against the **full path**, everything else against the **name**; case-insensitive
   unless *Match case*.
2. **Substring, not token, matching.** `ain` matches `main.rs`; this is the Everything habit and
   it is what makes an n-gram index the only Tantivy shape that can answer it without a scan.
3. **Wildcards over the whole name** (`*.rs`, `a?c`, `literal_separator(false)`), `regex:` over the
   name or the path, and the global *Regex* toggle that turns the whole box into one regex.
4. **Filters on columns**: `ext:rs;toml`, `size:>100mb|1mb..10mb|empty` (files only),
   `dm:today|7d|2026-01-01..2026-02-01|>2026-01-01`, `file:`/`folder:`.
5. **Both sort directions on four keys**, with folders sorted by their aggregated size, and
   "no results" / "N items" driven by the hit count.
6. **Cancellation and debounce**: a newer keystroke cancels the older query, and the UI thread
   never blocks.

## 3. Where the code does *not* match the brief

- **There is no real-time watcher, and no USN journal reader.** `FSCTL_ENUM_USN_DATA`,
  `ReadDirectoryChangesW` and a `notify` dependency do not appear anywhere; the only `notify` symbol
  is the indexer's `Fn()` repaint callback (`src/indexer.rs:70`). "Live" updates today are: reload
  the cached snapshot at startup, rebuild in the background when it is older than the configured
  age, and rebuild on F5 (`src/indexer.rs:208-284`).
  So Step 2's "re-point the USN/Watcher feed at the batch writer" has nothing to re-point: the
  batching writer and its 500 ms / 1000-change flush are built and tested here, but the event source
  would have to be written first (`ReadDirectoryChangesW` + USN replay, plus a story for the
  elevated helper that owns the MFT read).
- **Writers produce whole volumes, not streams.** `mft::read_volume`, `walk::walk_volume` and the
  helper's `MftHelper::read_volume` all return a finished `VolumeIndex`; the helper even ships the
  snapshot over a pipe (`src/mft_helper.rs:313`). Feeding a document-per-record writer means
  changing those three producers (and the pipe protocol), not just a call site.
- **The UI's row model is "an index into a fully materialised, fully sorted list".** Paging a
  Tantivy query to a scrollbar that can jump to row 3,000,000 is not the same thing as
  `TopDocs::with_limit(n).and_offset(offset)`: `and_offset` still ranks `offset + n` documents, so
  deep scrolls get slower the further down you go, and the "N items" count needs a separate
  `Count` collector. This is the one contract that has to change shape if the heap arrays go.
- **mmap pages are file-backed but they are still counted in the Windows working set** once they are
  touched. The honest target for "under 50 MB" is private committed bytes (the heap), with the
  working set measured after the OS trims, and the index file size reported separately.

## 4. Engine design as built (`src/tantivy_engine/`)

One index directory **per volume**, `<index root>/<drive>/`, where the root is `X:\.anything` on the
volume named by the `index_drive` setting (§7); `SearchEngine::open`
creates it when it is missing, so a drive can be rebuilt and dropped independently:

| Field | Type | Why |
| --- | --- | --- |
| `path` | `STORED` | the value the UI renders. Stored, **not indexed**: one unique long string per file would add a term dictionary of ~30 MiB per million files, and `path_lower` already answers the upsert key and case-insensitive path matching |
| `path_lower` | `STRING \| FAST` | the upsert key, case-insensitive path search, and the Path sort column |
| `name` | `TEXT \| STORED`, tokenizer `name_ngram` | the trigrams that answer substrings |
| `name_lower` | `STRING \| FAST` | whole-name match for needles shorter than 3 characters, and the Name sort column |
| `name_raw` | `STRING` | the same for *Match case* |
| `ext` | `STRING` | `ext:` filter, lowercased, no dot: a term set over the inverted index |
| `size` | `U64 \| FAST \| STORED` | `size:` ranges and column sort |
| `modified` | `I64 \| FAST \| STORED` | `dm:` ranges and column sort |
| `is_dir` | `U64 \| FAST \| INDEXED \| STORED` | `file:` / `folder:` |

`name_ngram` is `NgramTokenizer(3, 3, prefix_only = false)` followed by `LowerCaser`, indexed
**without positions** (`IndexRecordOption::Basic`). A 3-character needle is then exactly one term,
and a longer needle is the AND of its grams — a superset, since the grams only have to be present
somewhere, not adjacent; `query::translate` adds the confirmation of the needle against the name,
and that check is what the in-memory engine runs anyway. Nothing in the module trusts a
`PhraseQuery` for this: its scorer asserts that it is only ever sought forward (`tantivy 0.27`,
`src/query/phrase_query/phrase_scorer.rs:569`), which is a panic in every debug build and an
untested correctness bet in a release one.

Two other tests cannot be left to Tantivy's automaton, and become a whole-clause check instead:
`regex:` (the language allows `^` and `$`, which the automaton refuses with an error, and it answers
some patterns it accepts with no match at all) and a wildcard that is nothing but `*` (an
empty-match pattern). Everything else — filters, wildcards, short needles, the `Regex` toggle — is a
query.

The rest of the design:

- `MmapDirectory::open`, never `RamDirectory`.
- `BuildConfig` — the writer only: 2 threads × 64 MB by default while a volume is being filled
  (128 MB in total), then `wait_merging_threads()` and the writer dropped, so no write buffer
  outlives the build. A build on an empty index keeps `NoMergePolicy`, because a merge would rewrite
  exactly the bytes it had just written; a build over an index that already holds documents merges,
  so the documents it deleted are reclaimed. `ANYTHING_BUILD_THREADS`, `ANYTHING_BUILD_MB` and
  `ANYTHING_BUILD_MERGE=1` tune all three — §6 has the curve that chose the defaults.
- `reader_builder().reload_policy(ReloadPolicy::OnCommitWithDelay)` for the UI, manual `reload()`
  for tests.
- `BatchWriter`: channel + 500 ms timer or 1000 changes, then one `delete_term` + `add_document`
  round and one `commit()`.
- `query::translate` turns the *existing* `crate::search::Query` into a Tantivy query plus an
  optional residual predicate, so the query language has exactly one parser.
- `SearchEngine::search` returns one page (`limit` + `offset`) plus the total count, never a
  whole-volume `Vec`; `Count` runs alongside `TopDocs` so the status bar costs one pass.

## 5. Order of work and how each step is judged

1. Engine + tests (this change): unit tests per feature, and a **differential test** that runs the
   same queries through the old engine and the new one over the same synthetic tree and asserts the
   same result set, in the same order, for every sort. Its cost is measured below.
2. Producers (`mft`, `walk`, helper) stream documents into `BatchWriter`; the heap `VolumeIndex`
   stays only as the UI's row store until the row model changes.
3. UI: paged queries, `Count` for the status bar, async cancel.
4. Summary: index paths, `SCHEMA_VERSION` bump → wipe and rebuild, and how memory is measured
   (private bytes before/after, working set after trim, index size) — §7.

## 6. Measured trade-offs

`cargo test --release bench_synthetic_volume -- --ignored --nocapture`, with `ANYTHING_BENCH_DOCS`
setting the size (200 000 by default). It builds the same synthetic volume into both engines, checks
that they return the same number of hits for every query first (`same` = yes below), and then prints
build time, private bytes, working set, index size and query latency.

Measured on 2026-12-15, Windows 11, one 1 025 000-entry volume (1 000 000 files in 25 000 folders,
names of ~20 characters, 24 words, 12 extensions, three CJK/accented names). Both engines in one
process, the Tantivy one with the default [`BuildConfig`](../src/tantivy_engine/engine.rs). Timings
on this machine vary by ±20 % between runs, so the shapes matter more than the last digit.

| | in-memory | Tantivy |
| --- | --- | --- |
| Build | 1.2 s | open 0.2 s + fill **23-26 s** (40 000-44 800 docs/s) |
| Private bytes, the index held | +121.8 MiB (123.1 MiB in total) | **+4.4 MiB** over that same 123.1 MiB |
| Peak private bytes while building | — | 294.9 MiB (see below) |
| Working set, the index held | 107.1 MiB | 112.0 MiB (the writer is dropped before this is read) |
| Index on disk | 123.1 MiB snapshot | **192.9 MiB** (≈197 B/entry) |
| After 30 queries | — | private 157.2 MiB (+34.1 MiB), working set 340.6 MiB |

The heap goal is met and then some: the engine holds 4 MiB instead of 122 MiB, because the entries
are in mapped segment files. The price is the disk (1.6× the heap it replaces, see below) and the
peak the
build itself reaches.

**Queries: the structured ones win, common substrings lose.**

| query | hits | in-memory, all hits | Tantivy, first 100 |
| --- | --- | --- | --- |
| `report` | 82 783 | 21.6 ms | 148.2 ms |
| `invoice` | 82 503 | 24.9 ms | 143.1 ms |
| `draft` | 214 017 | 21.8 ms | 367.4 ms |
| `report !draft` | 68 025 | 21.9 ms | 173.3 ms |
| `*.json` | 83 236 | 38.7 ms | 346.2 ms |
| `report2026` (3 hits) | 3 | 23.3 ms | **0.07 ms** |
| `ext:rs` | 83 104 | 22.4 ms | **5.3 ms** |
| `ext:pdf size:>1mb` | 62 413 | 23.3 ms | **6.9 ms** |
| `size:>2mb` | 500 064 | 12.6 ms | 12.2 ms |
| `dm:>2025-01-01` | 0 | 8.9 ms | **0.15 ms** |

The old engine costs the same whatever the query is: it walks a precomputed sort order once, in
parallel. The new one pays for what it actually matches, which is why a rare term or a filter is
150× and 4× faster, and why a substring that a tenth of the volume matches is 7-17× slower.

The two rows that are cheap isolate the cost: `report2026` (three hits) at 0.07 ms is the gram query
and the top-100 sort, and `size:>2mb` (500 064 hits, no confirmation, still sorted) at 12.2 ms is
the same path over half a million documents. The 140-370 ms of the common substrings is therefore
the confirmation of the needle — ~1.8 µs per candidate, to decode the stored document, check the
text and keep the sort key.

### The fast-field confirmation was measured and rejected

The obvious way to make that check cheaper — confirm against the `name_lower` / `path_lower` fast
field instead of decoding a stored document — was built and measured on the same volume, and it is
**slower**:

| where the text comes from | `report` (82 783) | `draft` (214 017) | per candidate |
| --- | --- | --- | --- |
| stored document, first version (a `FileRecord` per candidate) | 179.7 ms | 463.2 ms | 2.2 µs |
| `name_lower` only | 274.3 ms | 749.6 ms | 3.3 µs |
| `name_lower` and `path_lower` | 340.3 ms | 908.1 ms | 4.1 µs |
| stored document, now (a borrowed `Row` and a sort key) | **148.2 ms** | **367.4 ms** | 1.8 µs |

A Tantivy string fast field is **dictionary-encoded**: reading one value is a term-dictionary
lookup (~1.1 µs), while decoding the whole stored document is ~2.2 µs and yields every field at
once. The document store is therefore the cheaper source of text, and the code keeps it: the
fast-field experiment was reverted. What survives from it is the shape that made the first version
slower — the checks now read a borrowed `Row` (no `ext` string built per candidate) and each
survivor carries only a sort key instead of a whole record, which is where the 20 % over the first
version comes from.

What that leaves for substrings, in order of plausibility:

1. **Fewer matches to confirm** — not available. For `report`, the 82 783 candidates *are* the
   82 783 real matches; no index-side trick removes them.
2. **A cheaper source of text than either** — a memory-mapped side file of fixed-stride names, read
   as `&str` slices (~50 ns): the in-memory arena moved to disk. That is a second structure to keep
   in step with every commit, which is why it is not here; it is the only measured way to get a
   broad substring below a microsecond per match.
3. **Keep substrings in front of the keystroke elsewhere** — the in-memory sorted arrays answer them
   in ~20 ms. Letting the Tantivy index serve the structured queries (3-150× faster) while the
   in-memory snapshot keeps interactive substring search is a hybrid, and a legitimate answer for
   step 2 rather than an implementation detail.

### What the 451 s build actually was

The first settings were the ones the brief asked for — `index.writer(15_000_000)`, which Tantivy
turns into **one** thread because 15 MB is exactly its minimum budget per thread. With a 15 MB
buffer the writer flushed a segment every ~14 MB, so a million files became dozens of small
segments, and `LogMergePolicy` merged them again and again: the same documents were written several
times. The process used 22 % of one core over 452 s of wall clock, which is what ruled out parsing
and the CPU and pointed at the flushing and the merging.

The same volume with other settings, one run each:

| build settings | buffer | fill | docs/s | peak private | index on disk |
| --- | --- | --- | --- | --- | --- |
| 1 × 15 MB, merging (the first version) | 15 MB | 324.8 s (451.8 s on a busier machine) | 3 156 | 169.7 MiB | 331.1 MiB |
| 1 × 128 MB, no merging | 128 MB | 25.8 s | 39 700 | — | 327.6 MiB |
| 2 × 64 MB, no merging (**the default now**) | 128 MB | 22.9-27.8 s | 37 000-44 800 | 294.6 MiB | 192.9-235.6 MiB |
| 2 × 128 MB, no merging | 256 MB | 19.7 s | 52 161 | 449.0 MiB | 328.8 MiB |
| 4 × 128 MB, no merging | 512 MB | 16.6 s | 61 696 | 761.8 MiB | 332.2 MiB |

Three things fall out of it:

- **The total buffer decides the time, not the thread count.** 128 MB takes ~26 s whether it is one
  thread or two, because what a build waits for is how often the writer flushes a segment, not CPU.
  More threads only pay off once each of them has memory to work with.
- **Merging during a build is only a problem when the segments are small.** With 128 MB per thread
  there are too few segments for `LogMergePolicy` to merge anything (4 × 128 MB with merging
  allowed measured 18.4 s against 16.6 s without), so the win came from the buffer, not from
  `NoMergePolicy`. Both are kept: the policy costs nothing and guarantees no rewrite.
- **Memory buys little after 128 MB.** Four times the buffer takes the build from 26 s to 17 s and
  the peak from 295 MiB to 762 MiB. Hence the modest default, and the environment knobs
  (`ANYTHING_BUILD_THREADS`, `ANYTHING_BUILD_MB`, `ANYTHING_BUILD_MERGE`) for machines that would
  rather spend memory.

The peak includes the 122.1 MiB in-memory volume the benchmark keeps alive for comparison, so a
build's own spike is about 170 MiB at the default. It is freed before `bulk_fill` returns — the
index afterwards costs 4.4 MiB of heap — but it is real: a machine with very little memory should
lower `ANYTHING_BUILD_MB` rather than trust the default.

**A million files now cost 23-26 s**, so a 5 M-file drive costs about two minutes and 1.2 GiB of
index. That makes the incremental feed of step 2 worth having rather than urgent: a cold start is a
few seconds of a background thread, not a reason to keep the app unusable.

### What the index is made of, and what can still be saved

The benchmark prints the per-component, per-field breakdown (`print_space_breakdown`), so a schema
change can be aimed at the part that actually costs. On the million-file volume, before and after
compressing the document store:

| component | field | uncompressed | with LZ4 | and now |
| --- | --- | --- | --- | --- |
| store | the path (and, before, the name) | 178.9 MiB | 78.3 MiB | **68.0 MiB** |
| fast field | `path_lower` | 29.4 MiB | 29.4 MiB | 28.8 MiB |
| term dictionary | `path` | 27.6 MiB | 27.6 MiB | — |
| term dictionary | `path_lower` | 27.6 MiB | 27.6 MiB | 26.7 MiB |
| postings | `name` (the 3-grams) | 18.7 MiB | 19.3 MiB | 19.3 MiB |
| fast field | `name_lower` | 11.7 MiB | 11.8 MiB | 11.8 MiB |
| term dictionary | `name_lower` | 9.6 MiB | 9.8 MiB | 9.8 MiB |
| term dictionary | `name_raw` | 9.6 MiB | 9.8 MiB | 9.8 MiB |
| fieldnorms | seven fields | 7.0 MiB | 7.0 MiB | 7.0 MiB |
| everything else | | ~21 MiB | ~21 MiB | ~10 MiB |
| **total** | | **334.8 MiB** | **235.6 MiB** | **192.9 MiB** |

Two things were surprising. The **document store was more than half of the index** — the 3-gram
postings, which the design worried about, are 10 %. And compressing the store (LZ4, the default once
Tantivy's `lz4-compression` feature is on) takes the whole index down 30 % with no measurable change
in build time (23.3 s) or peak memory (295.7 MiB).

The column marked *and now* is after the two changes that cost nothing in behaviour: `path` is
stored but not indexed (a term dictionary of one unique long string per file, 30.3 MiB, for queries
`path_lower` already answers), and `name` is not stored (it is the last component of the path). A
million files went from 334.8 to 192.9 MiB, 42 %, with the queries unchanged.

What is left, all of it at a price in behaviour:

| lever | saves | costs |
| --- | --- | --- |
| stop indexing `path_lower`, keep the fast field | 29.5 MiB | a path substring becomes a scan with a per-document check |
| drop `name_raw` | 12.6 MiB | *Match case* substrings become a scan with a check |
| stop indexing `name_lower`, keep the fast field | 12.6 MiB | needles of one or two characters become a scan |

All three would reach about 140 MiB, at the price of three scans that the in-memory engine would
also do for those queries.

**The index is 1.6× the heap it replaces.** 192.9 MiB on disk against 123.1 MiB of heap per million
entries, and 341 MiB of working set once every page has been touched. Disk is the cheaper resource
here, but it is per drive, it is written on every rebuild, and it is what a user on a slow disk or
with an antivirus that scans new files will feel.


## 7. Operating the index

**Where it lives.** `.anything` at the root of one volume, one directory per indexed volume:
`E:\.anything\C`, `E:\.anything\D` … Each directory holds ordinary Tantivy segments plus one small
file, `anything-schema`, containing `SCHEMA_VERSION`.

The setting is a volume, not a path: `index_drive` holds one letter and `location::root_for` turns it
into `X:\.anything`. Nothing else about the location is configurable, so there is one place to look,
one place to move and nothing to type. It starts on the fixed volume with the most free space.

Choosing the volume by hand matters for three reasons:

- **Queries read the index, not the volume.** A page fault on an SSD is ~0.1 ms; the same fault on a
  spinning disk is 5-10 ms, and a query touches many pages. Indexing a drive whose files live on an
  HDD is better served by an index on an SSD than by one next to the files.
- **The index is relocatable.** Tantivy names its segment files relative to the directory and
  `anything-schema` is a plain number, so a whole `<drive>/` directory can be moved and opened
  elsewhere — worth knowing before laying 5 GB of indexes on a volume that is nearly full.
- **The directory must be excluded from the index.** Choosing a volume puts its index inside that
  volume (`E:\.anything` on `E:`, which is also where `C:`'s index goes), so it is itself an entry,
  and every rebuild rewrites the segment files it contains: the walk and the MFT reader have to skip
  it, the same way they skip `$Recycle.Bin`.

Measured on the machine this was developed on — four volumes, 16.7 M entries:

| volume | entries | medium | index at 197 B/entry |
| --- | --- | --- | --- |
| `C:` | 2.72 M | NVMe SSD, 11.1 GB free | 0.50 GiB |
| `D:` | 2.38 M | SATA SSD, 2.3 GB free | 0.44 GiB |
| `E:` | 4.80 M | the same SATA SSD, 51.3 GB free | 0.88 GiB |
| `F:` | 6.84 M | 1 TB HDD, 21.7 GB free | 1.26 GiB |
| total | 16.7 M | | **3.07 GiB** |

That answers "one index per partition?" with *no*: all four belong on `E:`. It is an SSD with room,
`D:` shares its device and has 1.5 % free, `C:` is the system volume at 4.8 %, and `F:`'s index on
its HDD would pay a seek per page fault.

`tantivy_engine::location` is how the app decides this at run time: `recommended_drive()` is the
fixed volume with the most free space, `drive_in_use(configured)` keeps the setting when it names one
(a volume that fills up is shown, not overruled), and `root_for` turns the letter into
`X:\.anything`. Picking another volume in Settings calls `migrate(from, to)` on a worker thread: it
moves every `<drive>/` directory (rename on one volume, copy and delete across volumes). A volume
directory already present at the target is left alone: two indexes of one volume cannot be merged,
and the newer one wins. *Delete the indexes* calls `clear(root)`, which removes the volume
directories and nothing else in `.anything`.

Outside Windows there are no letters to choose between: the one volume is `/`, which a user program
cannot write to, so `root_for` falls back to the app's data directory under `index-tantivy`.

**Version upgrades and rebuilds.** `SearchEngine::open` decides between three cases:

| State of the directory | What happens |
| --- | --- |
| missing | created, schema written, empty index |
| `anything-schema` matches `SCHEMA_VERSION` | opened memory-mapped, nothing rebuilt |
| other version, unreadable version file, or a directory that is not an index of ours | **wiped and rebuilt from empty**, so the caller must re-feed the volume (a cache miss, not an error) |

So any change to the fields, the tokenizer settings or the record layout means bumping
`SCHEMA_VERSION` in `src/tantivy_engine/schema.rs` and letting the next index run rebuild; there is
no in-place migration, and none is planned. The price of that rule is explicit: a bump costs one
full re-read of every drive (§6: minutes per million files), so it is a release note, not a hotfix.
Because the version lives in a file of our own, a directory holding someone else's Tantivy index is
not adopted as ours — `a_foreign_directory_is_never_wiped` and
`another_schema_version_is_rebuilt_instead_of_opened` cover both directions.

**How memory is measured.** `bench_synthetic_volume` calls
`K32GetProcessMemoryInfo` (`windows-sys`, `Win32_System_ProcessStatus`) and reports two numbers
before and after each phase:

- **Private bytes** (`PagefileUsage`) — the heap the process committed. This is the number the
  migration is about: the in-memory engine's arenas and sort orders are private, while a
  memory-mapped index is not.
- **Working set** (`WorkingSetSize`) — what the OS currently has resident, *including touched mmap
  pages*. It is therefore an upper bound that only grows while the benchmark walks the whole
  index, and it is the number an "under 50 MB" claim must not be based on.

**How the app uses it today.** The migration is finished: `indexer` writes a drive's documents into
`<root>/<letter>/` and reports the `Arc<SearchEngine>`; the window keeps those engines in `Volumes`
(cloned per search, so a rebuild never changes an answer mid-query) and `Pager` answers in pages of
200 rows. Two consequences are worth stating because they are what was asked for:

- **The row list is virtual.** `app` holds a `BTreeMap<usize, Arc<Vec<Row>>>` of the pages it has
  asked for and nothing else; a query matching 16 M files costs one page, and its total is a number
  in a response. The in-memory engine's `Vec<Hit>` of 16.7 M rows (268 MB at 16 B/row before the
  arenas behind it) has no counterpart any more.
- **Nothing is loaded at start.** `SearchEngine::open` memory-maps an existing index, so a start is a
  page fault instead of reading a snapshot; the age that `max_age` compares against comes from the
  index's own file times (`indexer::built_within`), so the old snapshot cache in
  `%LOCALAPPDATA%\Anything\index` is gone.

The in-memory engine is not deleted: `crate::index`/`crate::search` stay as the reference the tests
run every query through (`tantivy_engine::tests` compares both engines' answers), and its dead-code
lints are silenced at the top of each file rather than by gating the code out.