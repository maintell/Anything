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

One index directory **per volume**, `<data dir>/index-tantivy/<drive>/`; `SearchEngine::open`
creates it when it is missing, so a drive can be rebuilt and dropped independently:

| Field | Type | Why |
| --- | --- | --- |
| `path` | `STRING \| STORED` | unique key: exact `delete_term` on upsert, and the value the UI renders (`STRING` keeps the typed case, so a case-sensitive path search can be answered from the term dictionary) |
| `path_lower` | `STRING \| FAST` | case-insensitive path search, and the Path sort column |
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
- `index.writer(WRITER_MEMORY_BUDGET)` (15 MB) while a volume is being filled, then
  `wait_merging_threads()` and the writer dropped, so no write buffer outlives the build.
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
names of ~20 characters, 24 words, 12 extensions, three CJK/accented names):

| | in-memory | Tantivy |
| --- | --- | --- |
| Build | 1.1 s | open 0.14 s + fill **451.8 s** (2 269 docs/s) |
| Private bytes, the index held | +120.8 MiB (122.1 MiB in total) | +6.9 MiB over that same 122.1 MiB |
| Working set, the index held | 106.0 MiB | 114.7 MiB (the writer is dropped before this is read) |
| Index on disk | 122.1 MiB snapshot | **331.1 MiB** (≈339 B/entry) |
| After 30 queries | — | private 190.1 MiB (+68.0 MiB), working set 373.0 MiB |

The heap goal is met and then some: the engine holds 7 MiB instead of 121 MiB, because the entries
are in mapped segment files. The rest of the numbers are the price, and two of them are large.

**Queries: the structured ones win, common substrings lose.**

| query | hits | in-memory, all hits | Tantivy, first 100 |
| --- | --- | --- | --- |
| `report` | 82 783 | 21.7 ms | 188.3 ms |
| `invoice` | 82 503 | 20.3 ms | 175.8 ms |
| `draft` | 214 017 | 20.4 ms | 466.6 ms |
| `report !draft` | 68 025 | 21.3 ms | 181.6 ms |
| `*.json` | 83 236 | 43.8 ms | 279.3 ms |
| `report2026` (3 hits) | 3 | 21.6 ms | **0.05 ms** |
| `ext:rs` | 83 104 | 20.6 ms | **4.8 ms** |
| `ext:pdf size:>1mb` | 62 413 | 20.9 ms | **6.6 ms** |
| `size:>2mb` | 500 064 | 9.9 ms | 10.1 ms |
| `dm:>2025-01-01` | 0 | 5.5 ms | **0.13 ms** |

The old engine costs the same whatever the query is: it walks a precomputed sort order once, in
parallel. The new one pays for what it actually matches, which is why a rare term or a filter is
1 000× and 4× faster, and why a substring that half the volume matches is 9-23× slower.

The two rows that are cheap isolate the cost: `report2026` (three hits) at 0.05 ms is the gram query
and the top-100 sort, and `size:>2mb` (500 064 hits, no confirmation, still sorted) at 10.1 ms is
the same path over half a million documents. The 180-470 ms of the common substrings is therefore
the confirmation of the needle: ~2.3 µs per candidate, because `engine::search` materialises the
**stored document** for every candidate before the check runs. That is the one fix step 2 must make:
confirm against the `name_lower` / `path_lower` fast field, which is a docvalue read instead of
a stored-document decode, before any of this is put in front of a keystroke.

**Building the index is now the expensive part of the app.** 451.8 s of wall clock for 98 s of CPU:
the process is waiting on 331 MiB of segment writes and merges, not on parsing. A full scan of a
million files therefore costs minutes where it used to cost a second, and the 5 M-file drives
Everything users have would cost tens of minutes. This is not a reason to reject the index — a
memory-mapped index is exactly why the heap stops growing with the drive — but it does mean the
migration cannot stop at step 2: without an incremental feed (USN journal or `ReadDirectoryChangesW`
into `BatchWriter`) the app would re-read every drive for minutes at a time.

**The index is 2.7× the heap it replaces.** 331 MiB on disk against 121 MiB of heap per million
entries, and 373 MiB of working set once every page has been touched. Disk is the cheaper resource
here, but it is per drive, it is written on every rebuild, and it is what a user on a slow disk or
with an antivirus that scans new files will feel (the 23 % CPU duty cycle above is that machine).


## 7. Operating the index

**Where it lives.** `<data dir>/index-tantivy/<drive>/`, one directory per volume: `C/`, `D/` …
The data dir is the one the app already uses for its cache (`%LOCALAPPDATA%\Anything` on Windows,
`$XDG_CACHE_HOME/anything` on Linux, `~/Library/Caches/Anything` on macOS). Each directory holds
ordinary Tantivy segments plus one small file, `anything-schema`, containing `SCHEMA_VERSION`.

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

