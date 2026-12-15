//! The Tantivy-backed index for one drive.
//!
//! The in-memory [`crate::index::VolumeIndex`] keeps every name and every sort order in the
//! process heap. This module is the disk-backed alternative: one Tantivy index directory per
//! drive, memory-mapped by Tantivy, with the query language of [`crate::search`] translated into
//! Tantivy queries.
//!
//! The pieces:
//! - [`schema`] — the fields, and the [`FileRecord`] a document is built from
//! - [`tokenizer`] — the trigram tokenizer that answers substring queries
//! - [`writer`] — the batching writer (a channel plus a 500 ms timer)
//! - [`query`] — translation of an Everything-style query into a Tantivy query
//! - [`engine`] — open/create, bulk fill, and paged search
//!
//! See `docs/tantivy-migration.md` for why the index looks like this.

// The app searches through this module and nothing else: `indexer` writes each drive's index here,
// and `app`/`quick_bar` read pages of it through `volumes` and `paging`. The in-memory engine in
// `crate::index`/`crate::search` stays only as the reference the tests compare against.

#[cfg(test)]
mod bench;
mod engine;
pub mod location;
mod paging;
mod query;
mod schema;
#[cfg(test)]
mod tests;
mod tokenizer;
mod volumes;
#[cfg(test)]
mod writer;

// What the app, the indexer and the quick bar use.
pub use engine::SearchEngine;
pub use location::volume_dir;
pub use paging::{PAGE_ROWS, Pager};
pub use schema::FileRecord;
pub use volumes::{Row, Volumes};

// What only the tests and the benchmark reach: the incremental writer and the knobs it turns are
// not wired into the app yet, so they are compiled out of it. The tests reach them by these names.
#[cfg(test)]
#[allow(unused_imports)]
pub use engine::{BUILD_MEMORY_PER_THREAD, BuildConfig, Page, WRITER_MEMORY_BUDGET};
#[cfg(test)]
#[allow(unused_imports)]
pub use location::{clear, drive_in_use, migrate, recommended_drive, resolve, root_for};
#[cfg(test)]
#[allow(unused_imports)]
pub use paging::Response as PageResponse;
#[cfg(test)]
#[allow(unused_imports)]
pub use query::translate;
#[cfg(test)]
#[allow(unused_imports)]
pub use schema::{Fields, SCHEMA_VERSION, build_schema};
#[cfg(test)]
#[allow(unused_imports)]
pub use tokenizer::{MIN_GRAM, NAME_TOKENIZER};
#[cfg(test)]
#[allow(unused_imports)]
pub use volumes::Page as VolumePage;
#[cfg(test)]
#[allow(unused_imports)]
pub use writer::{BatchConfig, BatchWriter, Change};
