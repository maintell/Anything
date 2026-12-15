//! The fields of a drive index, and the document one file record becomes.
//!
//! Every field is either stored (so a hit can be shown without going back to the file system) or
//! a fast field (so sorting and range filters never touch the document store), and `name` is the
//! only field with an inverted index for text. Nothing is indexed twice except the name: once as
//! grams for substring search, once verbatim for wildcards and case-sensitive searches, and once
//! lowercased as the sort key.

use super::tokenizer::NAME_TOKENIZER;
use tantivy::TantivyDocument;
use tantivy::schema::{
    FAST, Field, INDEXED, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
};

/// Bumped whenever the fields below change, or the way the index stores them. An index directory
/// written under another version is dropped and rebuilt: Tantivy can open an older schema, but a
/// missing or renamed field, or a document store written with another compression, would fail at
/// query time, so the engine refuses to guess.
///
/// 2: the document store is compressed (LZ4), decided when the index is created.
/// 3: `path` is stored only and `name` indexed only; the name and the extension are derived from
///    the path, and an upsert keys on `path_lower`.
/// 4: `attrs` carries the Windows file attributes, so a hidden or system entry can be shown dimmed
///    the way the results table does.
pub const SCHEMA_VERSION: u32 = 4;

/// The handles of the schema's fields.
#[derive(Clone, Copy, Debug)]
pub struct Fields {
    /// The full path, as typed by the file system. The unique key of a document, and what the UI
    /// shows.
    pub path: Field,
    /// The path, lowercased, as one term: the sort key of the path column, and the scan target of
    /// a path term, so that a case-insensitive search needs no case-insensitive automaton.
    pub path_lower: Field,
    /// The name, as trigrams, lowercased: the substring index.
    pub name: Field,
    /// The name, lowercased, as one term: the sort key and the scan target for short needles.
    pub name_lower: Field,
    /// The name, as typed: wildcards and regular expressions when *Match case* is on.
    pub name_raw: Field,
    /// The extension, lowercased and without the dot, or empty.
    pub ext: Field,
    /// The size in bytes (`i64::MAX` for anything larger). For a folder, everything below it.
    pub size: Field,
    /// The last write time, in FILETIME ticks since 1601.
    pub modified: Field,
    /// 1 for a folder, 0 for a file.
    pub is_dir: Field,
    /// Windows file attributes (`FILE_ATTRIBUTE_*`), for the hidden and system entries the table
    /// shows dimmed. Stored only: nothing sorts or filters on it yet.
    pub attrs: Field,
}

impl Fields {
    /// The handles of `schema`, or `None` when it is not the schema of [`SCHEMA_VERSION`].
    pub fn from_schema(schema: &Schema) -> Option<Fields> {
        let field = |name: &str| schema.get_field(name).ok();
        Some(Fields {
            path: field("path")?,
            path_lower: field("path_lower")?,
            name: field("name")?,
            name_lower: field("name_lower")?,
            name_raw: field("name_raw")?,
            ext: field("ext")?,
            size: field("size")?,
            modified: field("modified")?,
            is_dir: field("is_dir")?,
            attrs: field("attrs")?,
        })
    }
}

/// The schema of a drive index: see [`Fields`] for what each field is for.
///
/// Two fields are deliberately *not* indexed or stored beyond what a query needs:
/// - `path` is **stored only**. Indexing it would add a term dictionary of one unique long string
///   per document (~30 MiB per million files) to serve two things the cheaper `path_lower` already
///   answers: the upsert key and case-insensitive path matching.
/// - `name` is **indexed only**. It is the gram index, and the name itself is the last component of
///   the stored path, so storing it as well would duplicate ~26 MiB per million files.
pub fn build_schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let path = b.add_text_field("path", STORED);
    let path_lower = b.add_text_field("path_lower", STRING | FAST);
    let name = b.add_text_field(
        "name",
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(NAME_TOKENIZER)
                // No positions: a needle's grams only select candidates, and the name itself
                // confirms the match, so adjacency is never asked of the index.
                .set_index_option(IndexRecordOption::Basic),
        ),
    );
    let name_lower = b.add_text_field("name_lower", STRING | FAST);
    let name_raw = b.add_text_field("name_raw", STRING);
    let ext = b.add_text_field("ext", STRING);
    let size = b.add_u64_field("size", FAST | STORED);
    let modified = b.add_i64_field("modified", FAST | STORED);
    let is_dir = b.add_u64_field("is_dir", FAST | INDEXED | STORED);
    let attrs = b.add_u64_field("attrs", STORED);
    let fields = Fields { path, path_lower, name, name_lower, name_raw, ext, size, modified, is_dir, attrs };
    (b.build(), fields)
}

/// One file or folder, as the index stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRecord {
    pub path: String,
    pub name: String,
    /// Lowercased, without the dot. Empty for a name with no extension and for `foo.`.
    pub ext: String,
    pub size: u64,
    /// FILETIME ticks: 100 ns intervals since 1601, as the rest of the app uses.
    pub modified: i64,
    /// Whether the record is a folder whose `size` already covers everything below it.
    pub is_dir: bool,
    /// Windows file attributes, 0 when unknown (`FILE_ATTRIBUTE_DIRECTORY` and friends).
    pub attrs: u32,
}

impl FileRecord {
    /// A record for `path`, taking the name and the extension from its last component.
    pub fn new(path: impl Into<String>, size: u64, modified: i64, is_dir: bool) -> FileRecord {
        let path = path.into();
        let name = path.rsplit(['\\', '/']).next().unwrap_or_default().to_string();
        FileRecord::from_parts(path, name, 0, size, modified, is_dir)
    }

    /// [`FileRecord::new`] with the file attributes the table dims hidden and system entries by.
    pub fn with_attrs(mut self, attrs: u32) -> FileRecord {
        self.attrs = attrs;
        self
    }

    /// A record whose name is already known. The extension is always derived: it is not stored, so
    /// a document read back from the index has to take it from the name again.
    fn from_parts(path: String, name: String, attrs: u32, size: u64, modified: i64, is_dir: bool) -> FileRecord {
        FileRecord { ext: extension(&name), name, path, size: size.min(i64::MAX as u64), modified, is_dir, attrs }
    }

    /// The folder this record is in, as it is written in [`FileRecord::path`] (`C:\a` for
    /// `C:\a\b.txt`, `C:\` for `C:\b.txt`). Empty for a path with no separator at all.
    pub fn parent(&self) -> &str {
        match self.path.rfind(['\\', '/']) {
            // The separator of a volume root (`C:\`, `/`) belongs to the folder it ends.
            Some(0) => &self.path[..1],
            Some(at) if self.path[..at].ends_with(':') => &self.path[..=at],
            Some(at) => &self.path[..at],
            None => "",
        }
    }

    /// The document this record becomes: every field of [`Fields`].
    pub fn to_document(&self, f: &Fields) -> TantivyDocument {
        let mut doc = TantivyDocument::default();
        doc.add_text(f.path, &self.path);
        doc.add_text(f.path_lower, self.path.to_lowercase());
        doc.add_text(f.name, &self.name);
        doc.add_text(f.name_lower, self.name.to_lowercase());
        doc.add_text(f.name_raw, &self.name);
        doc.add_text(f.ext, &self.ext);
        doc.add_u64(f.size, self.size);
        doc.add_i64(f.modified, self.modified);
        doc.add_u64(f.is_dir, self.is_dir as u64);
        doc.add_u64(f.attrs, self.attrs as u64);
        doc
    }

    /// The record a document holds, or `None` when a stored field is missing.
    ///
    /// The document stores one string — the path — and everything else is a column: the name, the
    /// extension and the folder flag come back from it, which is why `name` and `name_lower` are
    /// not stored (they are indexed, for the queries that need them).
    pub fn from_document(doc: &TantivyDocument, f: &Fields) -> Option<FileRecord> {
        let path = doc.get_first(f.path).and_then(|v| v.as_str())?;
        Some(FileRecord::new(
            path,
            doc.get_first(f.size).and_then(|v| v.as_u64())?,
            doc.get_first(f.modified).and_then(|v| v.as_i64())?,
            doc.get_first(f.is_dir).and_then(|v| v.as_u64())? != 0,
        )
        .with_attrs(doc.get_first(f.attrs).and_then(|v| v.as_u64()).unwrap_or(0) as u32))
    }
}

/// The lowercased extension of `name`, or empty: `main.rs` gives `rs`, `.gitignore` and `foo.`
/// give nothing, because the dot is the whole name or is not followed by one.
fn extension(name: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => name[dot + 1..].to_lowercase(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_of_odd_names() {
        assert_eq!(extension("main.rs"), "rs");
        assert_eq!(extension("MAIN.RS"), "rs");
        assert_eq!(extension(".gitignore"), "");
        assert_eq!(extension("foo."), "");
        assert_eq!(extension("no_ext"), "");
        assert_eq!(extension("a.b.c"), "c");
    }

    #[test]
    fn record_takes_name_and_extension_from_the_path() {
        let r = FileRecord::new(r"C:\Users\x\main.rs", 120, 7, false);
        assert_eq!(r.name, "main.rs");
        assert_eq!(r.ext, "rs");
        assert_eq!(r.path, r"C:\Users\x\main.rs");
        let d = FileRecord::new(r"C:\Users\x\docs", 0, 7, true);
        assert_eq!(d.name, "docs");
        assert_eq!(d.ext, "");
    }

    #[test]
    fn document_round_trips() {
        let (_, f) = build_schema();
        let r = FileRecord::new(r"C:\a\b.txt", 42, 1_234_567, false);
        assert_eq!(FileRecord::from_document(&r.to_document(&f), &f).unwrap(), r);
        let dir = FileRecord::new(r"C:\a", 9_000, 1, true);
        assert_eq!(FileRecord::from_document(&dir.to_document(&f), &f).unwrap(), dir);
    }

    #[test]
    fn schema_has_every_field_by_name() {
        let (schema, f) = build_schema();
        assert_eq!(Fields::from_schema(&schema).map(|g| g.path), Some(f.path));
        assert_eq!(schema.get_field_entry(f.name).name(), "name");
        assert_eq!(schema.get_field_entry(f.is_dir).name(), "is_dir");
    }
}
