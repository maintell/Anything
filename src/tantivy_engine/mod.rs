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

// The UI still reads the in-memory index: this module is step 1 of the migration and is used by
// its tests and benchmark only until `indexer` and `app` are pointed at it.
#![allow(dead_code, unused_imports)]

#[cfg(test)]
mod bench;
mod engine;
pub mod location;
mod query;
mod schema;
#[cfg(test)]
mod tests;
mod tokenizer;
mod writer;

pub use engine::{BUILD_MEMORY_PER_THREAD, BuildConfig, Page, SearchEngine, WRITER_MEMORY_BUDGET};
pub use location::{clear, drive_in_use, migrate, recommended_drive, resolve, root_for, volume_dir};
pub use query::translate;
pub use schema::{FileRecord, Fields, SCHEMA_VERSION, build_schema};
pub use tokenizer::{MIN_GRAM, NAME_TOKENIZER};
pub use writer::{BatchConfig, BatchWriter, Change};
