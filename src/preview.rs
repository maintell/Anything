//! Preview pane content and in-place text editing.

use crate::i18n::{self, Lang, Strings};
use std::collections::BinaryHeap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui;
use encoding_rs::{GB18030, UTF_16BE, UTF_16LE};

/// Bytes shown when previewing (not editing) a text file.
const PREVIEW_BYTES: usize = 512 * 1024;
/// Largest file that can be edited inline. egui lays out the whole buffer as one text block on
/// every change, which gets slow well before this; larger files go to the external editor.
pub const EDIT_MAX_BYTES: u64 = 1024 * 1024;
const DIR_LIMIT: usize = 1000;
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "ico", "webp"];

/// Extensions whose files are text whatever bytes are in them: source, markup, config and logs.
/// A log with a stray NUL, a source file kept in GBK, a file with a control character in it — all
/// of them are read here, not dumped as hex.
const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "text", "log", "log1", "out", "md", "markdown", "mdown", "rst", "adoc", "asciidoc", "csv", "tsv", "json",
    "jsonc", "json5", "yaml", "yml", "toml", "ini", "cfg", "conf", "config", "properties", "env", "xml", "html",
    "htm", "xhtml", "shtml", "svg", "css", "scss", "sass", "less", "js", "mjs", "cjs", "jsx", "ts", "mts", "cts",
    "tsx", "vue", "svelte", "astro", "rs", "c", "h", "cc", "cp", "cpp", "cxx", "c++", "hh", "hpp", "hxx", "h++",
    "cs", "csx", "java", "kt", "kts", "scala", "groovy", "gradle", "clj", "cljs", "py", "pyi", "pyx", "rb", "rake",
    "php", "phtml", "pl", "pm", "lua", "go", "swift", "m", "mm", "dart", "ex", "exs", "erl", "hrl", "hs", "lhs",
    "ml", "mli", "fs", "fsx", "fsi", "vb", "vbs", "asm", "s", "sql", "sh", "bash", "zsh", "fish", "ksh", "ps1",
    "psm1", "psd1", "bat", "cmd", "awk", "sed", "make", "mk", "cmake", "ninja", "patch", "diff", "proto",
    "graphql", "gql", "tf", "tfvars", "hcl", "nix", "plist", "reg", "manifest", "service", "desktop", "url", "vtt",
    "srt", "ass", "tex", "bib", "sty", "cls", "po", "pot", "strings", "gitignore", "gitattributes", "gitmodules",
    "editorconfig", "dockerignore", "npmignore", "htaccess",
];

/// Files that are text without an extension to say so.
const TEXT_NAMES: &[&str] = &[
    "makefile",
    "gnumakefile",
    "dockerfile",
    "containerfile",
    "cmakelists.txt",
    "license",
    "licence",
    "copying",
    "readme",
    "changelog",
    "authors",
    "contributing",
    "hosts",
    "fstab",
    "crontab",
    "vagrantfile",
    "jenkinsfile",
    "procfile",
];

/// Extensions of Windows executables and libraries, whose file and product versions the shell
/// shows in its Properties dialog.
const EXECUTABLE_EXTENSIONS: &[&str] = &["exe", "dll", "sys", "ocx", "cpl", "scr", "drv", "efi", "mui", "ax", "com"];

/// Largest image file that is previewed.
const IMAGE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Largest image width or height that is decoded.
const IMAGE_MAX_SIDE: u32 = 16_384;
/// Most memory the decoder may allocate (about 64 megapixels as RGBA).
const IMAGE_MAX_ALLOC: u64 = 256 * 1024 * 1024;
/// Decoded images are scaled down to fit this square before they reach the UI.
const IMAGE_PREVIEW_SIDE: u32 = 2048;
/// Backups left in the backup folder this long are deleted when Anything starts.
const STALE_BACKUP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub enum Content {
    Text {
        /// The file's own text, decoded: what the editor writes back.
        text: String,
        /// The same text as the pane draws it: tabs expanded, control characters made visible.
        shown: String,
        /// Only the first [`PREVIEW_BYTES`] were read.
        truncated: bool,
    },
    Image(ImagePreview),
    Binary(String),
    Directory { entries: Vec<(bool, String)>, total: usize },
    Message(String),
}

/// How a text file's bytes were read. Shown in the pane when it is not UTF-8, so a reader who sees
/// Chinese where there should be Chinese knows what was assumed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Encoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Gb18030,
}

impl Encoding {
    /// The name to show; the encoding's own name, not a translated one.
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 BOM",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
            Self::Gb18030 => "GB18030",
        }
    }

    /// Whether editing it can write the bytes back unchanged. The editor writes UTF-8 (with or
    /// without the BOM it came with); the other encodings are read-only for now.
    pub fn is_utf8(self) -> bool {
        matches!(self, Self::Utf8 | Self::Utf8Bom)
    }
}

/// The version resource of a Windows executable: what the shell shows on the Details tab.
#[derive(Clone, Default, Debug)]
pub struct VersionInfo {
    pub file: String,
    pub product: String,
}

impl VersionInfo {
    fn is_empty(&self) -> bool {
        self.file.is_empty() && self.product.is_empty()
    }
}

/// An image decoded on the preview thread (first frame only, scaled to fit the pane). The UI
/// turns the pixels into a texture, which is freed together with the preview.
pub struct ImagePreview {
    pub pixels: Option<egui::ColorImage>,
    pub texture: Option<egui::TextureHandle>,
}

pub enum SaveError {
    /// The file was modified, replaced or deleted on disk after it was loaded.
    Conflict(Conflict),
    Io(String),
}

/// How the file on disk differs from the one being edited.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Conflict {
    /// Same file, different content.
    Changed,
    /// A different file now has this name (renamed over, or deleted and recreated).
    Replaced,
    /// Nothing has this name any more.
    Deleted,
}

impl Conflict {
    /// What happened, and what Overwrite would do about it (MIN-04).
    pub fn describe(self, t: &Strings) -> &'static str {
        match self {
            Conflict::Changed => t.conflict_changed,
            Conflict::Replaced => t.conflict_replaced,
            Conflict::Deleted => t.conflict_deleted,
        }
    }
}

/// Which file was loaded and what it contained; a save compares this with the file on disk.
/// Modification times are not enough: they can be preserved or reset by other programs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FileVersion {
    /// Volume and file id (device and inode elsewhere): a replaced file gets a new one.
    id: (u64, u128),
    /// Content length and hash. The hash (SipHash with fixed keys) is meant to catch accidental
    /// changes, not a deliberately crafted collision; the length must match as well.
    len: u64,
    hash: u64,
}

impl FileVersion {
    fn of(file: &fs::File, bytes: &[u8]) -> io::Result<FileVersion> {
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        Ok(FileVersion { id: file_id(file)?, len: bytes.len() as u64, hash: hasher.finish() })
    }
}

/// The file's volume serial number and file id. Uses the full 64-bit serial and 128-bit id
/// (`FileIdInfo`): ReFS ids do not fit the 64-bit index of `GetFileInformationByHandle`, which
/// is only the fallback for file systems without `FileIdInfo` (MIN-04).
fn file_id(file: &fs::File) -> io::Result<(u64, u128)> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        };
        // SAFETY: zero is a valid initial state for this plain struct.
        let mut ex: FILE_ID_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: the handle stays open for the call; `ex` is writable and its exact size is passed.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&raw mut ex).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if ok != 0 {
            return Ok((ex.VolumeSerialNumber, u128::from_le_bytes(ex.FileId.Identifier)));
        }
        // SAFETY: zero is a valid initial state for this plain struct.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle stays open for the call and `info` is writable.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
        Ok((u64::from(info.dwVolumeSerialNumber), u128::from(index)))
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok((meta.dev(), u128::from(meta.ino())))
    }
}

pub struct Preview {
    pub path: PathBuf,
    pub content: Content,
    pub editing: bool,
    /// Edit buffer with `\n` line endings.
    pub buffer: String,
    pub dirty: bool,
    /// Set when the last save stopped because the file differs on disk.
    pub conflict: Option<Conflict>,
    /// Why the file cannot be edited inline, if it cannot.
    pub not_editable: Option<String>,
    /// The complete file as it was read; `None` until the whole file has been read.
    loaded: Option<FileVersion>,
    /// The whole text of a truncated preview, read on the preview thread for editing.
    edit_text: Option<String>,
    /// Saves end every line with CRLF (else LF).
    crlf: bool,
    /// The file used both CRLF and LF; saving converts every line to one style.
    mixed_newlines: bool,
    bom: bool,
    /// How the text was decoded; `None` for anything that is not text.
    encoding: Option<Encoding>,
    /// The file's version resource, for a Windows executable or library.
    version: Option<VersionInfo>,
    /// The language its messages are in; a preview is built off the UI thread, so it carries the
    /// language it was asked for rather than reading one when it is shown.
    lang: Lang,
}

/// A preview request: generation, path, whether it is a folder, whether it is for editing, and
/// the language the preview's messages belong in.
type Request = (u64, PathBuf, bool, bool, Lang);

/// Serial background I/O: rapid selection changes do not spawn unbounded readers.
pub struct PreviewLoader {
    requests: Sender<Request>,
    results: Receiver<(u64, Preview)>,
    generation: u64,
    /// The newest generation requested, so the worker can abandon a folder listing early.
    latest: Arc<AtomicU64>,
}

impl PreviewLoader {
    pub fn new(on_result: impl Fn() + Send + 'static) -> Self {
        let (requests, rx) = unbounded::<Request>();
        let (tx, results) = unbounded();
        let latest = Arc::new(AtomicU64::new(0));
        let newest = Arc::clone(&latest);
        std::thread::Builder::new()
            .name("preview".into())
            .spawn(move || {
                // Once per run, before the first preview: off the UI thread, like all file I/O.
                remove_stale_backups(&backup_dir(), STALE_BACKUP);
                while let Ok(mut request) = rx.recv() {
                    // Skip selections made while the previous read was in progress.
                    while let Ok(newer) = rx.try_recv() {
                        request = newer;
                    }
                    let (generation, path, is_dir, edit, lang) = request;
                    let stale = || newest.load(Ordering::Relaxed) != generation;
                    let preview = if edit {
                        Preview::load_for_edit(&path, lang)
                    } else {
                        Preview::load_cancellable(&path, is_dir, &stale, lang)
                    };
                    if tx.send((generation, preview)).is_err() {
                        break;
                    }
                    on_result();
                }
            })
            .expect("spawn preview thread");
        Self { requests, results, generation: 0, latest }
    }

    pub fn submit(&mut self, path: PathBuf, is_dir: bool, lang: Lang) {
        self.send(path, is_dir, false, lang);
    }

    /// Requests a file preview that is also ready for editing (see [`Preview::load_for_edit`]).
    pub fn submit_edit(&mut self, path: PathBuf, lang: Lang) {
        self.send(path, false, true, lang);
    }

    fn send(&mut self, path: PathBuf, is_dir: bool, edit: bool, lang: Lang) {
        self.generation += 1;
        self.latest.store(self.generation, Ordering::Relaxed);
        let _ = self.requests.send((self.generation, path, is_dir, edit, lang));
    }

    /// Only the most recently requested preview may replace the pane.
    pub fn poll(&self) -> Option<Preview> {
        while let Ok((generation, preview)) = self.results.try_recv() {
            if generation == self.generation {
                return Some(preview);
            }
        }
        None
    }
}

impl Preview {
    /// The texts this preview writes; a preview is always built in the language it was asked for.
    fn t(&self) -> &'static Strings {
        self.lang.strings()
    }

    /// How the text was decoded, for the pane to show when it is not UTF-8.
    pub fn encoding(&self) -> Option<Encoding> {
        self.encoding.filter(|e| *e != Encoding::Utf8 || self.bom)
    }

    /// The executable's file and product versions, when the file has a version resource.
    pub fn version(&self) -> Option<&VersionInfo> {
        self.version.as_ref()
    }

    pub fn load(path: &Path, is_dir: bool, lang: Lang) -> Preview {
        Preview::load_cancellable(path, is_dir, &|| false, lang)
    }

    /// Like [`Preview::load`]; a folder listing stops early once `stale` returns true.
    pub fn load_cancellable(path: &Path, is_dir: bool, stale: &dyn Fn() -> bool, lang: Lang) -> Preview {
        let mut p = Preview {
            path: path.to_path_buf(),
            content: Content::Message(String::new()),
            editing: false,
            buffer: String::new(),
            dirty: false,
            conflict: None,
            not_editable: None,
            loaded: None,
            edit_text: None,
            crlf: false,
            mixed_newlines: false,
            bom: false,
            encoding: None,
            version: None,
            lang,
        };
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) => {
                p.not_editable = Some(p.t().reason_not_readable.into());
                p.content = Content::Message(i18n::fill(p.t().cannot_read_file, &[("error", &e.to_string())]));
                return p;
            }
        };
        // Check before reading content, enumerating folders, or handing images to egui.
        // Cloud placeholders must not be downloaded just because a row was selected.
        if is_cloud_placeholder(&meta) {
            p.not_editable = Some(p.t().reason_not_local.into());
            p.content = Content::Message(p.t().cloud_placeholder.into());
            return p;
        }
        p.content = if is_dir { load_dir(path, stale, lang) } else { p.load_file(&meta) };
        p
    }

    /// Like [`Preview::load`], but a truncated text file is also read in full for editing, so
    /// that read happens on the preview thread instead of the UI thread.
    pub fn load_for_edit(path: &Path, lang: Lang) -> Preview {
        let mut p = Preview::load(path, false, lang);
        if p.needs_full_read() {
            match p.read_full() {
                Ok(text) => p.edit_text = Some(text),
                Err(reason) => p.not_editable = Some(reason),
            }
        }
        p
    }

    /// Whether editing has to wait for [`Preview::load_for_edit`] to read the whole file.
    pub fn needs_full_read(&self) -> bool {
        !self.editing
            && self.can_edit()
            && self.edit_text.is_none()
            && matches!(self.content, Content::Text { truncated: true, .. })
    }

    /// Reads the whole file for editing through one handle, so the bytes and the recorded
    /// version match. The read itself stops past [`EDIT_MAX_BYTES`], even if the file grew
    /// since it was previewed. Errors are reasons for [`Preview::not_editable`].
    fn read_full(&mut self) -> Result<String, String> {
        let t = self.t();
        let unreadable = |e: io::Error| format!("{} ({e})", t.reason_not_readable);
        let file = fs::File::open(&self.path).map_err(unreadable)?;
        let meta = file.metadata().map_err(unreadable)?;
        if !meta.is_file() {
            return Err(t.not_regular_file.into());
        }
        if is_cloud_placeholder(&meta) {
            return Err(t.reason_not_local.into());
        }
        let mut bytes = Vec::new();
        (&file).take(EDIT_MAX_BYTES + 1).read_to_end(&mut bytes).map_err(unreadable)?;
        if bytes.len() as u64 > EDIT_MAX_BYTES {
            return Err(too_large_to_edit(t));
        }
        let version = FileVersion::of(&file, &bytes).map_err(unreadable)?;
        let (text, _, valid) = self.decode(&bytes, false);
        if !valid {
            return Err(t.reason_not_utf8.into());
        }
        self.loaded = Some(version);
        Ok(text)
    }

    fn load_file(&mut self, meta: &fs::Metadata) -> Content {
        let t = self.t();
        let ext = self.path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            self.not_editable = Some(t.reason_image.into());
            return match catch_decoder_panic(|| load_image(&self.path, t), t) {
                Ok(pixels) => Content::Image(ImagePreview { pixels: Some(pixels), texture: None }),
                Err(e) => Content::Message(i18n::fill(t.cannot_show_image, &[("error", &e)])),
            };
        }

        // The version resource is read for every file that can have one, hex dump or not: an
        // executable is usually shown as bytes, and its versions are the reason to look at it.
        self.version = version_info(&self.path).filter(|v| !v.is_empty());

        // One byte more than is shown tells whether the file is longer, whatever `meta` says now.
        let mut buf = Vec::with_capacity(PREVIEW_BYTES.min(meta.len() as usize) + 1);
        let file = match fs::File::open(&self.path).and_then(|f| (&f).take(PREVIEW_BYTES as u64 + 1).read_to_end(&mut buf).map(|_| f)) {
            Ok(f) => f,
            Err(e) => {
                self.not_editable = Some(t.reason_not_readable.into());
                return Content::Message(i18n::fill(t.cannot_read_file, &[("error", &e.to_string())]));
            }
        };
        if buf.iter().take(8192).any(|&b| b == 0) && !is_text_like(&self.path, &buf) {
            self.not_editable = Some(t.reason_binary.into());
            return Content::Binary(hex_dump(&buf[..buf.len().min(4096)]));
        }

        let truncated = buf.len() > PREVIEW_BYTES;
        buf.truncate(PREVIEW_BYTES);
        if !truncated {
            self.loaded = FileVersion::of(&file, &buf).ok();
        }
        if meta.len() > EDIT_MAX_BYTES {
            self.not_editable = Some(too_large_to_edit(t));
        }
        let (text, shown, valid) = self.decode(&buf, truncated);
        if !valid && self.not_editable.is_none() {
            self.not_editable = Some(t.reason_not_utf8.into());
        }
        Content::Text { text, shown, truncated }
    }

    /// Decodes bytes into the file's own text and the text the pane draws; records the encoding,
    /// the BOM and the line-ending style. The second value is whether writing it back as UTF-8
    /// reproduces the file, which is what editing needs.
    fn decode(&mut self, bytes: &[u8], truncated: bool) -> (String, String, bool) {
        let (encoding, body) = detect(bytes);
        let (decoded, valid) = match encoding {
            Encoding::Utf8 | Encoding::Utf8Bom => match std::str::from_utf8(body) {
                Ok(s) => (s.to_string(), true),
                // A truncated preview may cut a multi-byte character in half.
                Err(e) if truncated && e.error_len().is_none() => {
                    (String::from_utf8_lossy(&body[..e.valid_up_to()]).into_owned(), true)
                }
                Err(_) => (String::from_utf8_lossy(body).into_owned(), false),
            },
            Encoding::Utf16Le | Encoding::Utf16Be => {
                let decoder = if encoding == Encoding::Utf16Le { UTF_16LE } else { UTF_16BE };
                let (text, _, had_errors) = decoder.decode(body);
                (text.into_owned(), had_errors && !truncated)
            }
            Encoding::Gb18030 => {
                let (text, _, had_errors) = GB18030.decode(body);
                // GB18030 is the goal: a file that is neither valid UTF-8 nor decodable as GB18030
                // is shown as UTF-8 with replacement characters rather than as somebody else's text.
                if had_errors && !truncated {
                    self.encoding = Some(Encoding::Utf8);
                    let text = String::from_utf8_lossy(body).into_owned();
                    return (text.clone(), shown_text(&text), false);
                }
                (text.into_owned(), false)
            }
        };
        self.encoding = Some(encoding);
        self.bom = encoding == Encoding::Utf8Bom;
        // Mixed files are saved with their more common ending; the editor says so up front.
        let crlf = decoded.matches("\r\n").count();
        let lf = decoded.matches('\n').count() - crlf;
        self.crlf = crlf > 0 && crlf >= lf;
        self.mixed_newlines = crlf > 0 && lf > 0;
        let text = if crlf > 0 { decoded.replace("\r\n", "\n") } else { decoded };
        let shown = shown_text(&text);
        (text, shown, valid && encoding.is_utf8())
    }

    pub fn can_edit(&self) -> bool {
        matches!(self.content, Content::Text { .. }) && self.not_editable.is_none()
    }

    /// For a file that mixes CRLF and LF, the one line ending every line gets when it is saved.
    pub fn mixed_newlines_saved_as(&self) -> Option<&'static str> {
        self.mixed_newlines.then_some(if self.crlf { "CRLF" } else { "LF" })
    }

    pub fn begin_edit(&mut self, t: &Strings) -> Result<(), String> {
        // Already editing (context menu or F4 again): keep the buffer; only Reload discards it.
        if self.editing {
            return Ok(());
        }
        if let Some(reason) = &self.not_editable {
            return Err(i18n::fill(t.cannot_edit_inline, &[("reason", reason)]));
        }
        let Content::Text { text, truncated, .. } = &self.content else {
            return Err(t.only_text_editable.into());
        };
        self.buffer = if *truncated {
            // Never read here on the UI thread: `load_for_edit` reads it on the preview thread.
            self.edit_text.take().ok_or_else(|| t.whole_file_not_read.to_owned())?
        } else {
            text.clone()
        };
        self.editing = true;
        self.dirty = false;
        self.conflict = None;
        Ok(())
    }

    pub fn cancel_edit(&mut self) {
        self.editing = false;
        self.dirty = false;
        self.conflict = None;
        self.buffer.clear();
    }

    /// Writes the edit buffer on the calling thread: [`Preview::save_job`], [`SaveJob::run`]
    /// and [`Preview::finish_save`] in one go. The app runs the job on a worker instead.
    #[cfg(test)]
    pub fn save(&mut self, force: bool) -> Result<(), SaveError> {
        let done = self.save_job(force).run();
        self.finish_save(done)
    }

    /// Everything a save needs, detached from the preview so it can run on another thread. The
    /// job holds the bytes to write, but not a second copy of the buffer: only what the preview
    /// shows afterwards and a fingerprint to tell whether the buffer changed while it ran.
    pub fn save_job(&self, force: bool) -> SaveJob {
        let mut out = Vec::with_capacity(self.buffer.len() + 3);
        if self.bom {
            out.extend_from_slice(b"\xEF\xBB\xBF");
        }
        if self.crlf {
            // Written line by line, without a converted copy of the whole buffer.
            for (i, line) in self.buffer.split('\n').enumerate() {
                if i > 0 {
                    out.extend_from_slice(b"\r\n");
                }
                out.extend_from_slice(line.as_bytes());
            }
        } else {
            out.extend_from_slice(self.buffer.as_bytes());
        }
        let truncated = self.buffer.len() > PREVIEW_BYTES;
        let saved = SavedText {
            len: self.buffer.len(),
            hash: text_hash(&self.buffer),
            shown: truncate_at_char(&self.buffer, PREVIEW_BYTES),
            truncated,
        };
        SaveJob { path: self.path.clone(), out, saved, loaded: self.loaded, force }
    }

    /// Applies a finished save. Edits made while it ran keep the buffer dirty.
    pub fn finish_save(&mut self, done: SaveDone) -> Result<(), SaveError> {
        if done.path != self.path {
            return Err(SaveError::Io(self.t().save_race.into()));
        }
        match done.result {
            Ok(version) => {
                self.loaded = Some(version);
                let saved = done.saved;
                self.dirty = self.editing && (self.buffer.len() != saved.len || text_hash(&self.buffer) != saved.hash);
                self.conflict = None;
                self.content = Content::Text {
                    shown: shown_text(&saved.shown),
                    text: saved.shown,
                    truncated: saved.truncated,
                };
                Ok(())
            }
            Err(e) => {
                if let SaveError::Conflict(kind) = e {
                    self.conflict = Some(kind);
                }
                Err(e)
            }
        }
    }
}

/// The edit buffer a save wrote, as far as the preview needs it afterwards.
struct SavedText {
    /// Length and hash of the whole buffer (SipHash with fixed keys, like [`FileVersion`]).
    len: usize,
    hash: u64,
    /// What the preview shows once the save is done: at most [`PREVIEW_BYTES`] of it.
    shown: String,
    truncated: bool,
}

fn text_hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// A save detached from the preview (see [`Preview::save_job`]).
pub struct SaveJob {
    path: PathBuf,
    /// Bytes to write: the buffer with its byte-order mark and line endings restored.
    out: Vec<u8>,
    saved: SavedText,
    loaded: Option<FileVersion>,
    force: bool,
}

/// The outcome of a [`SaveJob`], for [`Preview::finish_save`].
pub struct SaveDone {
    path: PathBuf,
    saved: SavedText,
    result: Result<FileVersion, SaveError>,
}

impl SaveDone {
    /// The file and whether it was written, for when its preview has gone.
    pub fn into_outcome(self) -> (PathBuf, Result<(), SaveError>) {
        (self.path, self.result.map(|_| ()))
    }
}

impl SaveJob {
    /// Writes the file. Refuses when it was changed, replaced or deleted on disk since it was
    /// loaded, unless `force`. The file is checked and written through one handle, so swapping
    /// the path (rename, link, junction) in between cannot redirect the write. Memory stays
    /// within the loaded size: a different length is a conflict found without reading, and
    /// Overwrite streams the backup however large the file has grown (FC-13).
    pub fn run(self) -> SaveDone {
        let result = self.write();
        SaveDone { path: self.path, saved: self.saved, result }
    }

    fn write(&self) -> Result<FileVersion, SaveError> {
        let io_err = |e: io::Error| SaveError::Io(e.to_string());
        let file = match open_for_save(&self.path) {
            Ok(mut file) => {
                if !self.force {
                    self.check_unchanged(&file)?;
                }
                let name = self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                write_in_place(&mut file, &name, &self.out, &backup_dir()).map_err(io_err)?;
                file
            }
            // Deleted on disk: only an explicit Overwrite recreates it.
            Err(e) if e.kind() == io::ErrorKind::NotFound && !self.force => {
                return Err(SaveError::Conflict(Conflict::Deleted));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut file = fs::File::options().write(true).create_new(true).open(&self.path).map_err(io_err)?;
                file.write_all(&self.out).and_then(|()| file.sync_all()).map_err(io_err)?;
                file
            }
            Err(e) => return Err(io_err(e)),
        };
        FileVersion::of(&file, &self.out).map_err(io_err)
    }

    /// A conflict when the open file is not the version that was loaded. The content is read
    /// only when the identity and length match, so never more than the loaded size.
    fn check_unchanged(&self, file: &fs::File) -> Result<(), SaveError> {
        let io = |e: io::Error| SaveError::Io(e.to_string());
        let conflict = |kind| Err(SaveError::Conflict(kind));
        let Some(loaded) = self.loaded else { return conflict(Conflict::Changed) };
        if file_id(file).map_err(io)? != loaded.id {
            return conflict(Conflict::Replaced);
        }
        if file.metadata().map_err(io)?.len() != loaded.len {
            return conflict(Conflict::Changed);
        }
        let mut original = Vec::with_capacity(loaded.len as usize);
        file.take(loaded.len + 1).read_to_end(&mut original).map_err(io)?;
        if FileVersion::of(file, &original).map_err(io)? != loaded {
            return conflict(Conflict::Changed);
        }
        Ok(())
    }

}

/// Reads and decodes an image within byte, size and memory budgets. Only the first frame of an
/// animation is decoded, and the result is scaled down to [`IMAGE_PREVIEW_SIDE`].
fn load_image(path: &Path, t: &Strings) -> Result<egui::ColorImage, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    (&file).take(IMAGE_MAX_BYTES + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > IMAGE_MAX_BYTES {
        let limit = format!("{} MB", IMAGE_MAX_BYTES / (1024 * 1024));
        return Err(i18n::fill(t.image_too_large, &[("limit", &limit)]));
    }
    let mut reader = image::ImageReader::new(io::Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(IMAGE_MAX_SIDE);
    limits.max_image_height = Some(IMAGE_MAX_SIDE);
    limits.max_alloc = Some(IMAGE_MAX_ALLOC);
    reader.limits(limits);
    let mut image = reader.decode().map_err(|e| e.to_string())?;
    if image.width().max(image.height()) > IMAGE_PREVIEW_SIDE {
        image = image.thumbnail(IMAGE_PREVIEW_SIDE, IMAGE_PREVIEW_SIDE);
    }
    let rgba = image.into_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

/// Runs an image decoder on untrusted file content. A decoder that panics on a malformed file
/// is reported like any other decoding error instead of ending the preview thread, after which
/// no preview would load again. This relies on panics unwinding (no `panic = "abort"`).
fn catch_decoder_panic<T>(decode: impl FnOnce() -> Result<T, String>, t: &Strings) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode)).unwrap_or_else(|_| Err(t.decoder_failed.into()))
}

/// Offline, recall-on-open or recall-on-access files (cloud and HSM placeholders) would be
/// downloaded by opening or reading them.
fn is_cloud_placeholder(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        is_placeholder_attributes(meta.file_attributes())
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

#[cfg(windows)]
fn is_placeholder_attributes(attributes: u32) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    };
    attributes & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS) != 0
}

/// Opens the existing file for a save. Other programs may still read it, but on Windows they
/// cannot write, rename or delete it until the save is done.
fn open_for_save(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::File::options();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        options.share_mode(FILE_SHARE_READ);
    }
    options.open(path)
}

/// Where a save keeps a copy of the original until the new content is completely written.
fn backup_dir() -> PathBuf {
    if cfg!(test) {
        // One folder for every test run: backup names already carry the process id, and each
        // backup is deleted when its save completes, so nothing builds up between runs (MIN-04).
        std::env::temp_dir().join("anything-test-backup")
    } else {
        crate::index::data_dir().join("backup")
    }
}

/// Deletes backups in `dir` last written more than `max_age` ago: copies kept after a failed
/// restore (the error named them), or ones another program held open when the save tried to
/// delete them. Only an existing folder is swept, never through a junction or link (FC-18), and
/// only regular files in it.
fn remove_stale_backups(dir: &Path, max_age: Duration) {
    if fs::symlink_metadata(dir).is_err() || crate::index::ensure_own_dir(dir).is_err() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        // Not followed: a link's own metadata, which is not a regular file.
        let Ok(meta) = entry.metadata() else { continue };
        let stale = meta.modified().is_ok_and(|t| t.elapsed().is_ok_and(|age| age > max_age));
        if meta.is_file() && stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Overwrites `file` with `new` through its open handle, so permissions, attributes and hard
/// links are kept. The current content is first streamed to `backup_dir` (constant memory,
/// whatever the file's size); the copy is deleted once the write completes or the original has
/// been streamed back after a failure. Otherwise the error names it.
fn write_in_place(file: &mut fs::File, name: &str, new: &[u8], backup_dir: &Path) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let backup = write_backup(backup_dir, name, file)?;
    match overwrite(file, new) {
        Ok(()) => {
            let _ = fs::remove_file(&backup);
            Ok(())
        }
        Err(e) if restore(file, &backup).is_ok() => {
            let _ = fs::remove_file(&backup);
            Err(e)
        }
        Err(e) => Err(io::Error::new(e.kind(), format!("{e} (the original is saved as {})", backup.display()))),
    }
}

fn write_backup(dir: &Path, name: &str, source: &mut impl Read) -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    crate::index::ensure_own_dir(dir)?;
    loop {
        let path = dir.join(format!("{}-{}-{name}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let mut file = match fs::File::options().write(true).create_new(true).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if let Err(e) = io::copy(source, &mut file).and_then(|_| file.sync_all()) {
            let _ = fs::remove_file(&path);
            return Err(e);
        }
        return Ok(path);
    }
}

/// Streams the backup at `backup` back into `file` after a failed write.
fn restore(file: &mut fs::File, backup: &Path) -> io::Result<()> {
    let mut source = fs::File::open(backup)?;
    let len = source.metadata()?.len();
    file.seek(SeekFrom::Start(0))?;
    io::copy(&mut source, file)?;
    file.set_len(len)?;
    file.sync_all()
}

fn overwrite(file: &mut fs::File, bytes: &[u8]) -> io::Result<()> {
    let len = bytes.len() as u64;
    // Grow first, so running out of disk space fails before any byte is replaced.
    if len > file.metadata()?.len() {
        file.set_len(len)?;
    }
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.set_len(len)?;
    file.sync_all()
}

/// Why a file over [`EDIT_MAX_BYTES`] is not edited inline.
fn too_large_to_edit(t: &Strings) -> String {
    let limit = format!("{} MB", EDIT_MAX_BYTES / (1024 * 1024));
    i18n::fill(t.reason_too_large, &[("limit", &limit)])
}

fn truncate_at_char(s: &str, max: usize) -> String {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Lists a folder: folders first, then by case-insensitive name. Only the first [`DIR_LIMIT`]
/// entries in that order are kept (a max-heap of that size), so a folder with millions of
/// entries costs `DIR_LIMIT` entries of memory while the rest are only counted. The listing
/// stops early once `stale` says a newer preview was requested.
fn load_dir(path: &Path, stale: &dyn Fn() -> bool, lang: Lang) -> Content {
    let t = lang.strings();
    let rd = match fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => return Content::Message(i18n::fill(t.cannot_read_folder, &[("error", &e.to_string())])),
    };
    // (not a folder, lowercase name, name): ascending order is display order.
    let mut top: BinaryHeap<(bool, String, String)> = BinaryHeap::with_capacity(DIR_LIMIT + 1);
    let mut total = 0usize;
    for entry in rd.flatten() {
        if total.is_multiple_of(1024) && stale() {
            return Content::Message(t.preview_cancelled.into());
        }
        total += 1;
        let name = entry.file_name().to_string_lossy().into_owned();
        let key = (!entry.file_type().is_ok_and(|t| t.is_dir()), name.to_lowercase(), name);
        if top.len() < DIR_LIMIT {
            top.push(key);
        } else if top.peek().is_some_and(|last| key < *last) {
            top.pop();
            top.push(key);
        }
    }
    let entries = top.into_sorted_vec().into_iter().map(|(not_dir, _, name)| (!not_dir, name)).collect();
    Content::Directory { entries, total }
}

/// The encoding a file's first bytes claim, and the bytes left to decode once the BOM is off.
fn detect(bytes: &[u8]) -> (Encoding, &[u8]) {
    for (bom, encoding) in [
        (b"\xEF\xBB\xBF".as_slice(), Encoding::Utf8Bom),
        (b"\xFF\xFE".as_slice(), Encoding::Utf16Le),
        (b"\xFE\xFF".as_slice(), Encoding::Utf16Be),
    ] {
        if let Some(rest) = bytes.strip_prefix(bom) {
            return (encoding, rest);
        }
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => (Encoding::Utf8, bytes),
        // A preview cut in the middle of a character is still UTF-8.
        Err(e) if e.error_len().is_none() => (Encoding::Utf8, bytes),
        // Everything likely to hold Chinese text that is not UTF-8 is GBK, which GB18030 contains.
        Err(_) => (Encoding::Gb18030, bytes),
    }
}

/// The text as the pane draws it: tabs become spaces and every other control character a `·`, so a
/// stray NUL or an escape byte reads as a placeholder instead of as a box the font cannot draw.
/// What the editor holds, and what saving writes, is still the file's own text.
fn shown_text(text: &str) -> String {
    if !text.chars().any(|c| c != '\n' && c.is_control()) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 64);
    for c in text.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if c.is_control() => out.push('·'),
            c => out.push(c),
        }
    }
    out
}

/// Whether a file is read as text: source, markup, config and log files always are, whatever bytes
/// they hold, and so is anything else that has no NUL in its first 8 KiB.
fn is_text_like(path: &Path, sample: &[u8]) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let name = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if TEXT_EXTENSIONS.contains(&ext.as_str()) || TEXT_NAMES.contains(&name.as_str()) {
        return true;
    }
    !sample.contains(&0)
}

/// The version resource of a Windows executable or library. The shell's Details tab reads the same
/// block; Anything shows the two versions in the preview instead of asking the user to right-click.
#[cfg(windows)]
fn version_info(path: &Path) -> Option<VersionInfo> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};

    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if !EXECUTABLE_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(Some(0)).collect() };
    let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();

    let mut ignored = 0u32;
    // SAFETY: `file` is a NUL-terminated wide string and `ignored` is a valid out-pointer.
    let size = unsafe { GetFileVersionInfoSizeW(file.as_ptr(), &mut ignored) };
    if size == 0 {
        return None;
    }
    let mut block = vec![0u8; size as usize];
    // SAFETY: `block` is `size` bytes, which is what the call is told, and it only writes within it.
    if unsafe { GetFileVersionInfoW(file.as_ptr(), 0, size, block.as_mut_ptr().cast()) } == 0 {
        return None;
    }

    // The first translation gives the language and code page the strings below are filed under.
    let mut value: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut len = 0u32;
    let translation = wide(r"\VarFileInfo\Translation");
    // SAFETY: `block` is a valid version block and `translation` a NUL-terminated sub-block name;
    // the call only writes the pointer and length of a range inside `block`.
    let found = unsafe { VerQueryValueW(block.as_ptr().cast(), translation.as_ptr(), &mut value, &mut len) };
    if found == 0 || value.is_null() || len < 4 {
        return None;
    }
    // SAFETY: the call reported at least two 16-bit words at `value`.
    let (language, code_page) = unsafe { (*(value as *const u16), *((value as *const u16).add(1))) };

    let read = |name: &str| -> String {
        let key = wide(&format!(r"\StringFileInfo\{language:04x}{code_page:04x}\{name}"));
        let mut value: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        // SAFETY: as above: a sub-block name into a block this function owns, and an out-range.
        let found = unsafe { VerQueryValueW(block.as_ptr().cast(), key.as_ptr(), &mut value, &mut len) };
        if found == 0 || value.is_null() || len == 0 {
            return String::new();
        }
        // SAFETY: a string sub-block is `len` UTF-16 code units, terminator included.
        let units = unsafe { std::slice::from_raw_parts(value as *const u16, len as usize) };
        String::from_utf16_lossy(units).trim_end_matches('\0').trim().to_owned()
    };
    Some(VersionInfo { file: read("FileVersion"), product: read("ProductVersion") })
}

#[cfg(not(windows))]
fn version_info(_path: &Path) -> Option<VersionInfo> {
    None
}

/// Classic 16-bytes-per-row dump: offset, hex bytes, printable ASCII. Written straight into one
/// string, without a temporary per byte.
fn hex_dump(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    // Offset (10), 16 hex columns (48), separator (1), ASCII (16) and newline (1).
    let mut out = String::with_capacity(bytes.len().div_ceil(16) * 76);
    for (row, chunk) in bytes.chunks(16).enumerate() {
        let _ = write!(out, "{:08x}  ", row * 16);
        for b in chunk {
            let _ = write!(out, "{b:02x} ");
        }
        for _ in chunk.len()..16 {
            out.push_str("   ");
        }
        out.push(' ');
        out.extend(chunk.iter().map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' }));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    /// A preview read in English, whatever language this machine is set to.
    fn load_en(path: &Path, is_dir: bool) -> Preview {
        Preview::load(path, is_dir, Lang::En)
    }

    /// Writes a fixture. The folder is shared by every run and each name belongs to one test, so
    /// a run overwrites the files of the last one instead of leaving a new folder behind.
    fn temp(name: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join("anything-test-preview");
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, bytes).unwrap();
        p
    }

    /// MIN-02: mixed line endings are reported before saving and saved in the more common style.
    #[test]
    fn mixed_line_endings_are_announced() {
        let path = temp("mixed.txt", b"a\r\nb\nc\r\n");
        let mut p = load_en(&path, false);
        assert_eq!(p.mixed_newlines_saved_as(), Some("CRLF"));
        p.begin_edit(Lang::En.strings()).unwrap();
        assert_eq!(p.buffer, "a\nb\nc\n");
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"a\r\nb\r\nc\r\n");

        // Mostly LF: saved as LF, not converted to CRLF because of a single CRLF.
        let path = temp("mostly-lf.txt", b"a\nb\nc\r\n");
        let mut p = load_en(&path, false);
        assert_eq!(p.mixed_newlines_saved_as(), Some("LF"));
        p.begin_edit(Lang::En.strings()).unwrap();
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"a\nb\nc\n");

        assert_eq!(load_en(&temp("only-crlf.txt", b"a\r\nb\r\n"), false).mixed_newlines_saved_as(), None);
    }

    #[test]
    fn edits_preserve_bom_and_crlf() {
        let path = temp("crlf.txt", b"\xEF\xBB\xBFone\r\ntwo\r\n");
        let mut p = load_en(&path, false);
        assert!(matches!(&p.content, Content::Text { text, .. } if text == "one\ntwo\n"));
        p.begin_edit(Lang::En.strings()).unwrap();
        p.buffer.push_str("three\n");
        p.dirty = true;
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"\xEF\xBB\xBFone\r\ntwo\r\nthree\r\n");
        assert!(!p.dirty);
    }

    /// FC-05: a file that grew past the limit after it was previewed is not read past the limit,
    /// and a truncated preview is never read in full on the calling (UI) thread.
    #[test]
    fn edit_read_is_capped_and_off_the_ui_thread() {
        let path = temp("grows.txt", &vec![b'a'; 600 * 1024]);
        let mut p = load_en(&path, false);
        assert!(p.needs_full_read());
        fs::write(&path, vec![b'b'; 2 * 1024 * 1024]).unwrap();

        assert!(p.begin_edit(Lang::En.strings()).is_err());
        assert!(!p.editing && p.buffer.is_empty());
        let reason = p.read_full().unwrap_err();
        assert!(reason.contains("larger than 1 MB"), "{reason}");

        let p = Preview::load_for_edit(&path, Lang::En);
        assert!(!p.can_edit() && !p.needs_full_read());
        fs::remove_file(path).unwrap();
    }

    /// Inline editing used to admit 8 MB into one egui text field, which lays the whole buffer
    /// out again on every change. Past 1 MB the file is left to the external editor.
    #[test]
    fn files_over_a_megabyte_go_to_the_external_editor() {
        let path = temp("over-edit-limit.txt", &vec![b'a'; EDIT_MAX_BYTES as usize + 1]);
        let mut p = Preview::load_for_edit(&path, Lang::En);
        let reason = p.begin_edit(Lang::En.strings()).unwrap_err();
        assert!(reason.contains("larger than 1 MB") && reason.contains("external editor"), "{reason}");
        fs::write(&path, vec![b'a'; EDIT_MAX_BYTES as usize]).unwrap();
        assert!(Preview::load_for_edit(&path, Lang::En).begin_edit(Lang::En.strings()).is_ok());
        fs::remove_file(path).unwrap();
    }

    /// MIN-04: file identity comes from the full `FileIdInfo` id: two handles to one file agree,
    /// and a different file, even with the same content, does not.
    #[test]
    fn file_ids_identify_files() {
        let a = temp("id-a.txt", b"same");
        let b = temp("id-b.txt", b"same");
        let id = |p: &Path| file_id(&fs::File::open(p).unwrap()).unwrap();
        assert_eq!(id(&a), id(&a));
        assert_ne!(id(&a), id(&b));
        assert_ne!(id(&a).1, 0);
    }

    /// FC-18: backups are never written through a junction planted on the backup folder.
    #[cfg(windows)]
    #[test]
    fn backups_do_not_write_through_junctions() {
        let dir = std::env::temp_dir().join(format!("anything-backup-junction-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();
        let link = dir.join("link");
        crate::index::tests::junction(&link, &target);

        assert!(write_backup(&link, "f.txt", &mut &b"secret"[..]).is_err());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        fs::remove_dir(&link).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// FC-15: with the verbatim path the app now passes, `report.txt.` is previewed and saved
    /// itself. With a plain path Win32 stripped the dot, and both acted on `report.txt`.
    #[cfg(windows)]
    #[test]
    fn trailing_dot_names_are_previewed_and_saved_themselves() {
        let dir = std::env::temp_dir().join(format!("anything-preview-dots-{}", std::process::id()));
        let vdir = crate::util::fs_path(&dir.to_string_lossy());
        fs::create_dir_all(&vdir).unwrap();
        fs::write(vdir.join("report.txt"), "OTHER").unwrap();
        fs::write(vdir.join("report.txt."), "HIDDEN").unwrap();

        let path = crate::util::fs_path(&format!(r"{}\report.txt.", dir.display()));
        let mut p = load_en(&path, false);
        assert!(matches!(&p.content, Content::Text { text, .. } if text == "HIDDEN"));
        p.begin_edit(Lang::En.strings()).unwrap();
        p.buffer.push('!');
        p.dirty = true;
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read(vdir.join("report.txt.")).unwrap(), b"HIDDEN!");
        assert_eq!(fs::read(vdir.join("report.txt")).unwrap(), b"OTHER");
        fs::remove_dir_all(&vdir).unwrap();
    }

    /// FC-13: a file that grew after editing began is a conflict, found from its length without
    /// reading it. Overwrite still saves it: the backup is streamed, never held in memory, and
    /// removed once the write completes. Saving used to refuse such files entirely.
    #[test]
    fn grown_files_are_conflicts_and_overwrite_streams_the_backup() {
        let path = temp("save-grows.txt", b"small");
        let mut p = load_en(&path, false);
        p.begin_edit(Lang::En.strings()).unwrap();
        p.buffer.push('!');
        let big = 9 * 1024 * 1024;
        fs::write(&path, vec![b'b'; big]).unwrap();

        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Changed))));
        assert_eq!(fs::metadata(&path).unwrap().len(), big as u64);
        assert!(p.save(true).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"small!");
        assert!(!p.dirty && p.conflict.is_none());
        fs::remove_file(path).unwrap();
    }

    /// FC-13: a save runs as a detached job (the app runs it on a worker thread). Typing while it
    /// runs keeps the buffer dirty, and the result is not applied to another item's preview.
    #[test]
    fn save_jobs_run_detached_from_the_preview() {
        let path = temp("save-job.txt", b"one");
        let mut p = load_en(&path, false);
        p.begin_edit(Lang::En.strings()).unwrap();
        p.buffer = "two".into();
        p.dirty = true;
        let job = p.save_job(false);
        p.buffer.push_str(" and more");
        let done = std::thread::spawn(move || job.run()).join().unwrap();
        assert!(p.finish_save(done).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert!(p.dirty, "edits made during the save are still unsaved");

        let job = p.save_job(false);
        let mut other = load_en(&temp("save-job-other.txt", b"x"), false);
        assert!(other.finish_save(job.run()).is_err());
    }

    #[test]
    fn large_files_are_read_in_full_for_editing() {
        let mut text = "line\r\n".repeat(100_000);
        let path = temp("large.txt", text.as_bytes());
        let mut p = Preview::load_for_edit(&path, Lang::En);
        assert!(matches!(p.content, Content::Text { truncated: true, .. }));
        assert!(!p.needs_full_read());
        p.begin_edit(Lang::En.strings()).unwrap();
        assert_eq!(p.buffer, text.replace("\r\n", "\n"));

        p.buffer.push_str("end\n");
        text.push_str("end\r\n");
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        fs::remove_file(path).unwrap();
    }

    /// FC-03: starting an edit again on the same file must not reset unsaved work.
    #[test]
    fn re_entering_edit_keeps_unsaved_work() {
        let path = temp("reenter.txt", b"original");
        let mut p = load_en(&path, false);
        p.begin_edit(Lang::En.strings()).unwrap();
        p.buffer = "unsaved work".into();
        p.dirty = true;
        p.begin_edit(Lang::En.strings()).unwrap();
        assert_eq!(p.buffer, "unsaved work");
        assert!(p.dirty && p.editing);
        p.cancel_edit();
        p.begin_edit(Lang::En.strings()).unwrap();
        assert_eq!(p.buffer, "original");
        assert!(!p.dirty);
    }

    #[test]
    fn detects_conflicting_changes_on_disk() {
        let path = temp("conflict.txt", b"a\n");
        let mut p = load_en(&path, false);
        p.begin_edit(Lang::En.strings()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, b"changed elsewhere\n").unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_modified(SystemTime::now() + std::time::Duration::from_secs(5)).unwrap();
        p.buffer = "mine\n".into();
        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Changed))));
        assert_eq!(p.conflict, Some(Conflict::Changed));
        assert!(p.save(true).is_ok());
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine\n");
    }

    /// FC-04: a file deleted on disk is a conflict; only Overwrite recreates it.
    #[test]
    fn deleted_file_is_a_conflict() {
        let path = temp("deleted.txt", b"original");
        let mut p = load_en(&path, false);
        p.begin_edit(Lang::En.strings()).unwrap();
        p.buffer = "replacement".into();
        fs::remove_file(&path).unwrap();
        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Deleted))));
        assert!(!path.exists());
        assert!(p.save(true).is_ok());
        assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
    }

    /// FC-04: keeping the modification time does not hide a rewritten or replaced file.
    #[test]
    fn same_mtime_changes_are_conflicts() {
        let path = temp("same-mtime.txt", b"original");
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let mut p = load_en(&path, false);
        p.begin_edit(Lang::En.strings()).unwrap();
        p.buffer = "mine".into();

        fs::write(&path, b"ORIGINAL").unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Changed))), "rewritten in place");

        let other = temp("same-mtime-other.txt", b"original");
        fs::File::options().write(true).open(&other).unwrap().set_modified(mtime).unwrap();
        fs::rename(&other, &path).unwrap();
        // MIN-04: a replacement is reported as such, since Overwrite would write into it.
        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Replaced))), "replaced by another file");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    }

    /// FC-04: when a write fails and the original cannot be put back, a copy of it survives.
    #[test]
    fn failed_write_keeps_a_copy_of_the_original() {
        let path = temp("failed-write.txt", b"original");
        let dir = std::env::temp_dir().join(format!("anything-backup-failed-{}", std::process::id()));
        // A read-only handle makes both the write and the restore fail.
        let mut file = fs::File::open(&path).unwrap();
        let err = write_in_place(&mut file, "failed-write.txt", b"new content", &dir).unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"original");
        let backups: Vec<PathBuf> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(backups.len(), 1);
        assert!(err.to_string().contains(&backups[0].display().to_string()), "{err}");
        assert_eq!(fs::read(&backups[0]).unwrap(), b"original");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn successful_saves_leave_no_backup() {
        let path = temp("no-backup.txt", b"before");
        let dir = std::env::temp_dir().join(format!("anything-backup-ok-{}", std::process::id()));
        let mut file = open_for_save(&path).unwrap();
        write_in_place(&mut file, "no-backup.txt", b"after, and longer", &dir).unwrap();
        drop(file);
        assert_eq!(fs::read(&path).unwrap(), b"after, and longer");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Backups a save could not delete, or kept after a failed restore, used to pile up forever.
    /// Week-old ones are now swept at startup; recent ones may still be needed and stay.
    #[test]
    fn stale_backups_are_swept() {
        let dir = std::env::temp_dir().join(format!("anything-backup-sweep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let old = dir.join("1-0-old.txt");
        let recent = dir.join("1-1-recent.txt");
        fs::write(&old, b"old").unwrap();
        fs::write(&recent, b"recent").unwrap();
        let week_ago = SystemTime::now() - STALE_BACKUP - Duration::from_secs(60);
        fs::File::options().write(true).open(&old).unwrap().set_modified(week_ago).unwrap();

        remove_stale_backups(&dir, STALE_BACKUP);
        assert!(!old.exists());
        assert!(recent.exists());
        fs::remove_dir_all(&dir).unwrap();
        remove_stale_backups(&dir, STALE_BACKUP);
        assert!(!dir.exists(), "a missing backup folder is not created");
    }

    /// FC-18: the sweep never deletes through a junction planted on the backup folder.
    #[cfg(windows)]
    #[test]
    fn backup_sweep_does_not_follow_junctions() {
        let dir = std::env::temp_dir().join(format!("anything-backup-sweep-junction-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();
        let victim = target.join("important.txt");
        fs::write(&victim, b"keep").unwrap();
        let week_ago = SystemTime::now() - STALE_BACKUP - Duration::from_secs(60);
        fs::File::options().write(true).open(&victim).unwrap().set_modified(week_ago).unwrap();
        let link = dir.join("link");
        crate::index::tests::junction(&link, &target);

        remove_stale_backups(&link, STALE_BACKUP);
        let kept = victim.exists();
        fs::remove_dir(&link).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(kept);
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbaImage::new(width, height)
            .write_to(&mut io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    #[test]
    fn binary_and_images_are_not_editable() {
        let bin = temp("data.bin", &[0, 1, 2, 3, 255]);
        let p = load_en(&bin, false);
        assert!(matches!(p.content, Content::Binary(_)));
        assert!(!p.can_edit());
        let img = temp("pic.png", &png(2, 2));
        let p = load_en(&img, false);
        assert!(matches!(p.content, Content::Image(_)));
        assert!(!p.can_edit());
    }

    #[test]
    fn hex_dump_layout() {
        let dump = hex_dump(b"0123456789abcdef\x00 ~");
        let pad = " ".repeat(3 * 13);
        assert_eq!(
            dump,
            format!(
                "00000000  30 31 32 33 34 35 36 37 38 39 61 62 63 64 65 66  0123456789abcdef\n\
                 00000010  00 20 7e {pad} . ~\n"
            )
        );
    }

    /// FC-08: images are read from the local path (no `file://` URI that the loader turned into
    /// a network path), decoded on the preview thread and scaled down for the pane.
    #[test]
    fn images_are_decoded_locally_and_scaled() {
        // `#`, spaces and non-ASCII characters broke URI-based loading.
        let path = temp("wide #1 ünïcode.png", &png(4096, 1024));
        match load_en(&path, false).content {
            Content::Image(ImagePreview { pixels: Some(pixels), .. }) => assert_eq!(pixels.size, [2048, 512]),
            _ => panic!("expected a decoded image"),
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn oversized_or_broken_images_are_not_decoded() {
        let broken = temp("broken.png", b"not really a png");
        assert!(matches!(load_en(&broken, false).content, Content::Message(m) if m.starts_with("Cannot show image")));
        // A PNG header claiming more pixels than the side limit is refused before decoding.
        let huge = temp("huge.png", &png(IMAGE_MAX_SIDE + 1, 1));
        assert!(matches!(load_en(&huge, false).content, Content::Message(m) if m.starts_with("Cannot show image")));
        fs::remove_file(broken).unwrap();
        fs::remove_file(huge).unwrap();
    }

    /// A decoder panic on a malformed image used to end the preview thread (or, with
    /// `panic = "abort"`, the app); it is now an error shown in the pane.
    #[test]
    fn image_decoder_panics_become_errors() {
        let result: Result<(), String> = catch_decoder_panic(|| panic!("malformed chunk"), Lang::En.strings());
        assert_eq!(result.unwrap_err(), "the image decoder failed on this file");
        assert_eq!(catch_decoder_panic(|| Ok::<_, String>(7), Lang::En.strings()), Ok(7));
    }

    /// MIN-01: a big folder keeps only `DIR_LIMIT` entries (still in display order) and the
    /// listing stops as soon as a newer preview is requested.
    #[test]
    fn folder_listing_is_bounded_and_cancellable() {
        let dir = std::env::temp_dir().join(format!("anything-preview-big-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Zed folder")).unwrap();
        for i in 0..DIR_LIMIT + 5 {
            fs::write(dir.join(format!("file {i:04}.txt")), b"").unwrap();
        }

        let p = load_en(&dir, true);
        let Content::Directory { entries, total } = p.content else { panic!("expected a folder listing") };
        assert_eq!(total, DIR_LIMIT + 6);
        assert_eq!(entries.len(), DIR_LIMIT);
        assert_eq!(entries[0], (true, "Zed folder".to_string()), "folders first");
        assert_eq!(entries[1].1, "file 0000.txt");
        assert_eq!(entries[DIR_LIMIT - 1].1, format!("file {:04}.txt", DIR_LIMIT - 2));

        let cancelled = Preview::load_cancellable(&dir, true, &|| true, Lang::En);
        assert!(matches!(cancelled.content, Content::Message(m) if m.contains("cancelled")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn background_previews_only_deliver_the_latest_selection() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let first = temp("first.txt", b"first preview");
        let last = temp("last.txt", b"last preview");
        let (ready_tx, ready_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        let first_result = AtomicBool::new(true);
        let mut loader = PreviewLoader::new(move || {
            ready_tx.send(()).unwrap();
            if first_result.swap(false, Ordering::Relaxed) {
                // Hold the worker while the UI changes selection, without timing races.
                let _ = release_rx.recv();
            }
        });
        loader.submit(first.clone(), false, Lang::En);
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        fs::write(&first, b"updated preview").unwrap();
        loader.submit(last.clone(), false, Lang::En);
        // Returning to the same path must still discard its older result.
        loader.submit(first.clone(), false, Lang::En);
        assert!(loader.poll().is_none());
        release_tx.send(()).unwrap();
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let preview = loader.poll().expect("latest preview");
        assert_eq!(preview.path, first);
        assert!(matches!(preview.content, Content::Text { text, .. } if text == "updated preview"));
        fs::remove_file(first).unwrap();
        fs::remove_file(last).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn offline_items_are_not_read_or_sent_to_image_loaders() {
        use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
        use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW};

        let text = temp("offline.txt", b"local text");
        let image = temp("offline.png", &png(1, 1));
        let folder = text.parent().unwrap().join("offline-folder");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("child.txt"), b"child").unwrap();
        for (path, is_dir) in [(&text, false), (&image, false), (&folder, true)] {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            let attributes = fs::metadata(path).unwrap().file_attributes();
            // SAFETY: NUL-terminated path to a disposable test fixture.
            assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), attributes | FILE_ATTRIBUTE_OFFLINE) }, 0);
            let mut preview = load_en(path, is_dir);
            // Restore before assertions so a failed check doesn't leave an offline fixture.
            // SAFETY: same NUL-terminated path as above.
            assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), attributes) }, 0);
            assert!(matches!(&preview.content, Content::Message(msg) if msg.contains("cloud download")));
            assert!(!preview.can_edit());
            assert!(preview.begin_edit(Lang::En.strings()).is_err());
        }
        assert!(matches!(load_en(&text, false).content, Content::Text { text, .. } if text == "local text"));
        assert!(matches!(load_en(&image, false).content, Content::Image(_)));
        assert!(matches!(load_en(&folder, true).content, Content::Directory { total: 1, .. }));
        fs::remove_file(text).unwrap();
        fs::remove_file(image).unwrap();
        fs::remove_dir_all(folder).unwrap();
    }

    /// Recall-on-open placeholders were opened and read, which downloads them. Only a sync
    /// provider can set the attribute, so the check is tested on attribute values.
    #[cfg(windows)]
    /// A file kept in GBK reads as Chinese: those bytes are not UTF-8, and a preview of them used
    /// to be replacement characters.
    #[test]
    fn gbk_text_reads_as_chinese() {
        let path = temp("gbk.txt", b"\xD6\xD0\xCE\xC4");
        let p = load_en(&path, false);
        assert!(matches!(&p.content, Content::Text { shown, .. } if shown == "中文"));
        assert_eq!(p.encoding(), Some(Encoding::Gb18030));
        // Saving writes UTF-8, so a GBK file is shown but not edited in place.
        assert!(p.not_editable.is_some());
    }

    #[test]
    fn utf16_with_a_bom_reads_as_text() {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "hi 中文".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let path = temp("utf16.txt", &bytes);
        let p = load_en(&path, false);
        assert!(matches!(&p.content, Content::Text { shown, .. } if shown == "hi 中文"));
        assert_eq!(p.encoding(), Some(Encoding::Utf16Le));
    }

    /// A NUL or an escape byte inside a log is drawn as a placeholder instead of as a box, and the
    /// text that would be saved keeps the file's own bytes.
    #[test]
    fn control_characters_are_made_visible() {
        let path = temp("control.txt", b"a\x07b\x00c\td\n");
        let p = load_en(&path, false);
        let Content::Text { text, shown, .. } = &p.content else { panic!("text expected") };
        assert_eq!(shown, "a·b·c    d\n");
        assert_eq!(text, "a\x07b\x00c\td\n");
    }

    /// Source, markup, config and log files are text even when a byte in them is not.
    #[test]
    fn source_files_are_text_whatever_bytes_they_hold() {
        let path = temp("main.c", b"int main(void) {\n\0 return 0;\n}\n");
        assert!(matches!(load_en(&path, false).content, Content::Text { .. }));
        // A file with no extension and no text to go on is still a hex dump.
        let path = temp("blob", b"\x00\x01\x02");
        assert!(matches!(load_en(&path, false).content, Content::Binary(_)));
    }

    /// What Windows shows on an executable's Details tab, read for the preview instead.
    #[cfg(windows)]
    #[test]
    fn an_executable_reports_its_versions() {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:/Windows".into());
        let notepad = PathBuf::from(windir).join("System32").join("notepad.exe");
        if !notepad.exists() {
            return;
        }
        let v = version_info(&notepad).expect("notepad.exe has a version resource");
        assert!(!v.file.is_empty(), "{v:?}");
        assert!(!v.product.is_empty(), "{v:?}");
        assert!(version_info(&temp("plain.txt", b"hi")).is_none());
    }

    #[test]
    fn every_placeholder_attribute_skips_the_preview() {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            FILE_ATTRIBUTE_RECALL_ON_OPEN,
        };
        for attribute in [FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS] {
            assert!(is_placeholder_attributes(attribute | FILE_ATTRIBUTE_ARCHIVE), "{attribute:#x}");
        }
        assert!(!is_placeholder_attributes(FILE_ATTRIBUTE_ARCHIVE));
    }
}
