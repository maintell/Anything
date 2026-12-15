//! The desktop UI.

use crate::actions;
use crate::hotkey::{self, Background, BarSignals, DEFAULT_HOTKEY, Hotkey};
use crate::i18n::{self, Lang, Strings};
use crate::index::{ATTR_HIDDEN, ATTR_SYSTEM, SortKey, Source, data_dir};
use crate::indexer::{Drive, IndexEvent, Indexer, Phase, fixed_drives};
use crate::mft_helper::MftHelper;
use crate::preview::{Content, Preview, PreviewLoader, SaveError};
use crate::quick_bar::{self, QuickBar};
use crate::search::{SearchOptions, Sort};
use crate::tantivy_engine::location;
use crate::tantivy_engine::{PAGE_ROWS, Pager, Row, Volumes};
use crate::theme::{self, Palette};
use crate::util::{format_filetime, format_size, fs_path, group_digits, local_offset, volume_name, win32_alias};
use eframe::egui::{
    self, Align, Color32, CornerRadius, Key, Layout, Margin, Modifiers, RichText, Stroke, StrokeKind, Vec2,
};
use egui_extras::{Column, TableBuilder};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const KEY_EDITOR: &str = "editor";
const KEY_EXCLUDED: &str = "excluded_drives";
const KEY_MAX_AGE: &str = "reindex_after_minutes";
const KEY_PREVIEW: &str = "show_preview";
const KEY_OPTIONS: &str = "search_options";
const KEY_SORT: &str = "sort";
const KEY_QUICK_SEARCH: &str = "quick_search";
const KEY_HOTKEY: &str = "quick_search_hotkey";
const KEY_CLOSE_NOTICE_SHOWN: &str = "close_notice_shown";
const KEY_LANG: &str = "language";
/// Which volume the index is written on (`tantivy_engine::location`). The folder inside it is not a
/// setting: it is always `.anything`.
const KEY_INDEX_DRIVE: &str = "index_drive";
/// Dropped from the settings file: an earlier build stored a whole path here.
const KEY_INDEX_ROOT_OLD: &str = "index_root";
/// Upper end of the "re-index when older than" setting: one week.
const MAX_AGE_LIMIT_MINUTES: u64 = 10_080;
/// How long a status message stays in the status bar.
const STATUS_DURATION: Duration = Duration::from_secs(6);
/// The text fields the result keys (arrows, Enter, F4 …) keep working in: the search box and the
/// read-only preview text. Any other focused text field gets those keys itself.
const SEARCH_BOX_ID: &str = "search_box";
const PREVIEW_TEXT_ID: &str = "preview_text";

/// What to do once a save or a prompt has finished.
enum Pending {
    /// The item to select, by full path: rows move when the index updates, and a row is only known
    /// once its page has been fetched.
    Select { path: String },
    Close,
}

/// A save running on a worker thread.
struct Saving {
    done: std::sync::mpsc::Receiver<crate::preview::SaveDone>,
    /// What to do once it succeeds.
    then: Option<Pending>,
}

/// An elevated launch of the external editor waiting for the user's confirmation.
struct EditorConfirm {
    /// The editor command line; its arguments are passed to the program.
    command: String,
    file: PathBuf,
    /// The program the editor command resolved to, which is what runs once confirmed.
    program: Result<PathBuf, String>,
}

/// What closing the window comes to, once no edits stand in the way.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CloseStep {
    Exit,
    Hide,
    /// Say once that Anything keeps running, before hiding for the first time.
    NoticeThenHide,
}

/// The notice only makes sense on a window the user can see and has just closed; anything else
/// (an outside close of a hidden window) must not use it up unseen.
fn close_step(has_background: bool, quitting: bool, notice_shown: bool, window_visible: bool) -> CloseStep {
    if !has_background || quitting {
        CloseStep::Exit
    } else if notice_shown || !window_visible {
        CloseStep::Hide
    } else {
        CloseStep::NoticeThenHide
    }
}

/// Where Tab takes the keyboard focus in the main window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TabMove {
    /// From the search box to the results.
    ToResults,
    /// From the results back to the search box, with its text selected.
    ToSearchBox,
}

/// Takes a plain Tab for switching between the search box and the results, in place of egui's own
/// focus traversal. Any other focused text field (the preview text, the inline editor) keeps it.
fn take_tab(ctx: &egui::Context) -> Option<TabMove> {
    let search_box = egui::Id::unique(SEARCH_BOX_ID);
    let tab_move = if ctx.memory(|m| m.has_focus(search_box)) {
        TabMove::ToResults
    } else if ctx.text_edit_focused() {
        return None;
    } else {
        TabMove::ToSearchBox
    };
    if !ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab)) {
        return None;
    }
    ctx.memory_mut(|m| {
        // egui read the Tab when the pass began and would hand the focus to the next widget.
        m.move_focus(egui::FocusDirection::None);
        match tab_move {
            TabMove::ToResults => m.surrender_focus(search_box),
            TabMove::ToSearchBox => m.request_focus(search_box),
        }
    });
    Some(tab_move)
}

/// Selects all of `text` in the text field `id`, so typing replaces it.
fn select_all_text(ctx: &egui::Context, id: egui::Id, text: &str) {
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(text.chars().count()));
    state.cursor.set_char_range(Some(all));
    state.store(ctx, id);
}

/// What becomes of the text in the settings' hotkey field.
#[derive(Clone, PartialEq, Eq, Debug)]
enum HotkeyEdit {
    /// The user is still typing.
    Wait,
    /// The hotkey in effect stays as it is: the field shows it again, nothing is registered.
    Keep,
    /// Register this hotkey.
    Apply(Hotkey),
    /// The text is no hotkey, for this reason.
    Invalid(crate::hotkey::HotkeyError),
}

/// The field is settled when it loses the focus, or when Settings closes: that takes the field
/// away without it ever losing the focus, and a hotkey typed there would stay on display without
/// being registered. Text that is no hotkey then gives way to the hotkey in effect, as nothing is
/// left to say what is wrong with it.
///
/// Registering again the hotkey that is already registered would lose a press made meanwhile, so
/// an unchanged hotkey that works is kept. One that does not work is registered again when the
/// user leaves the field with it, in case whatever held it has let go, but not on every close.
fn hotkey_edit(text: &str, in_effect: Hotkey, works: bool, lost_focus: bool, settings_closed: bool) -> HotkeyEdit {
    if !lost_focus && !settings_closed {
        return HotkeyEdit::Wait;
    }
    match Hotkey::parse(text) {
        Ok(hotkey) if hotkey == in_effect && (works || !lost_focus) => HotkeyEdit::Keep,
        Ok(hotkey) => HotkeyEdit::Apply(hotkey),
        Err(_) if settings_closed => HotkeyEdit::Keep,
        Err(e) => HotkeyEdit::Invalid(e),
    }
}

/// The search options to remember. `Shift+Enter` in the bar switches the main window to the
/// default options, to show the bar's results; that lasts for the session, and the user's own
/// options are still the ones saved, unless the user changes an option in the meantime.
fn options_to_save(options: SearchOptions, before_bar: Option<SearchOptions>) -> SearchOptions {
    match before_bar {
        Some(own) if options == SearchOptions::default() => own,
        _ => options,
    }
}

#[derive(Clone, Copy)]
enum RowAction {
    Open,
    Reveal,
    Properties,
    EditInline,
    EditExternal,
    CopyPath,
    CopyName,
}

pub struct AnythingApp {
    indexer: Indexer,
    pager: Pager,
    drives: Vec<Drive>,
    /// The disks' indexes, memory-mapped: the process holds a page of results, not the index.
    volumes: Arc<Volumes>,

    query: String,
    options: SearchOptions,
    /// The user's own options while the default ones of a query from the bar stand in for them.
    options_before_bar: Option<SearchOptions>,
    sort: Sort,
    /// The order the results are in, which `sort` gets ahead of while a search runs.
    shown_sort: Sort,
    needs_search: bool,
    latest_generation: u64,
    searching: bool,
    search_error: Option<String>,
    search_time: Duration,
    /// How many entries the shown query matches.
    total: usize,
    /// The pages of the shown result, by page index (row `r` is on page `r / PAGE_ROWS`). Only the
    /// pages on screen are ever fetched.
    pages: BTreeMap<usize, Arc<Vec<Row>>>,
    /// Pages asked for and not answered yet.
    pages_asked: BTreeSet<usize>,

    selected: Option<Row>,
    selected_row: Option<usize>,
    /// Full path of the selected entry, which is what survives a new search.
    selected_path: Option<String>,
    /// A row to select once its page arrives.
    select_when_loaded: Option<usize>,
    scroll_to_selected: bool,
    visible_rows: usize,

    show_preview: bool,
    preview: Option<Preview>,
    preview_loader: PreviewLoader,
    preview_request: Option<PathBuf>,
    edit_when_ready: bool,
    pending: Option<Pending>,
    saving: Option<Saving>,
    /// The NTFS helper being started (UAC prompt, connection).
    helper_start: Option<std::sync::mpsc::Receiver<std::io::Result<MftHelper>>>,
    allow_close: bool,
    /// The user asked to exit, as opposed to closing the window while the tray icon stays.
    quitting: bool,

    quick_bar: Arc<Mutex<QuickBar>>,
    bar_signals: Arc<BarSignals>,
    /// Queries the bar hands over to this window.
    from_bar: crossbeam_channel::Receiver<String>,
    /// The hotkey and tray icon. While this exists, closing the window hides it.
    background: Option<Background>,
    quick_search: bool,
    /// The hotkey in the settings field, possibly half-typed.
    hotkey_text: String,
    /// Why the text in the hotkey field is no hotkey.
    hotkey_text_error: Option<String>,
    /// The last valid hotkey that was asked for.
    hotkey: Hotkey,
    /// Why quick search or its hotkey does not work.
    hotkey_error: Option<String>,
    /// The notice about keeping running is open.
    close_notice: bool,
    close_notice_shown: bool,

    editor: String,
    /// Elevated only: the editor command the user agreed to run as administrator this session,
    /// and the program it resolved to then. The command comes from settings or the environment,
    /// which unelevated code can change.
    editor_confirmed: Option<(String, PathBuf)>,
    /// Elevated only: a file waiting for that confirmation before it opens in the editor.
    editor_confirm: Option<EditorConfirm>,
    /// Failures of shell actions (open, show in folder, properties), which run on worker threads.
    shell_errors: (std::sync::mpsc::Sender<String>, std::sync::mpsc::Receiver<String>),
    /// Elevated only: editor commands resolved on a worker thread, as `PATH` can name slow or dead
    /// shares; each waits there for the confirmation.
    editor_resolved: (std::sync::mpsc::Sender<EditorConfirm>, std::sync::mpsc::Receiver<EditorConfirm>),
    excluded: BTreeSet<char>,
    /// The volume the index sits on, as `X:\.anything`. `None` only when no volume has a letter.
    index_drive: Option<char>,
    max_age_minutes: u64,
    show_settings: bool,
    /// Settings was shown on the last pass, so that closing it, however it happens, is noticed.
    settings_shown: bool,
    /// Where the index moved to, sent by the worker that copied it so the window can reopen it.
    move_done: (std::sync::mpsc::Sender<PathBuf>, std::sync::mpsc::Receiver<PathBuf>),
    show_help: bool,
    focus_search: bool,
    status: Option<(String, Instant)>,
    /// Wakes the window when the status text expires.
    egui_ctx: egui::Context,
    tz_offset: i64,
    /// The language of everything this window and the bar show.
    lang: Lang,
    /// Whether the system font that draws Chinese was found; `false` with Chinese chosen means
    /// boxes, which Settings says rather than leaving the user to wonder.
    cjk_font: bool,
}

impl AnythingApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let get = |key: &str| cc.storage.and_then(|s| s.get_string(key));
        // The first start follows the system; afterwards the language chosen in Settings stands.
        let lang = get(KEY_LANG).and_then(|tag| Lang::parse(&tag)).unwrap_or_else(Lang::detect);
        // Before any text is laid out, so nothing is drawn with fonts that lack its glyphs.
        let cjk_font = i18n::install_fonts(&cc.egui_ctx, lang);
        let editor = get(KEY_EDITOR).filter(|s| !s.trim().is_empty()).unwrap_or_else(actions::default_editor);
        let excluded: BTreeSet<char> = get(KEY_EXCLUDED).unwrap_or_default().chars().filter(char::is_ascii_uppercase).collect();
        // Pinned on the first start to the volume the index would have gone to anyway: a setting
        // that resolves somewhere else on the next start would look for an index that is not there.
        let index_drive = get(KEY_INDEX_DRIVE)
            .and_then(|s| s.trim().chars().next())
            .filter(char::is_ascii_uppercase)
            .or_else(location::recommended_drive);
        // Clamped like the settings field, so an edited value cannot overflow the duration.
        let max_age_minutes = get(KEY_MAX_AGE).and_then(|s| s.parse().ok()).unwrap_or(60).min(MAX_AGE_LIMIT_MINUTES);
        let show_preview = get(KEY_PREVIEW).is_none_or(|s| s == "1");
        let flags = get(KEY_OPTIONS).unwrap_or_default();
        let options = SearchOptions {
            match_case: flags.contains('c'),
            match_path: flags.contains('p'),
            regex: flags.contains('r'),
        };
        let sort = get(KEY_SORT).map(|s| decode_sort(&s)).unwrap_or_default();

        let ctx = cc.egui_ctx.clone();
        let pager = Pager::new(move || ctx.request_repaint());
        let ctx = cc.egui_ctx.clone();
        let mut indexer = Indexer::new(move || ctx.request_repaint(), location::resolve(index_drive));
        let ctx = cc.egui_ctx.clone();
        let preview_loader = PreviewLoader::new(move || ctx.request_repaint());

        let drives = fixed_drives();
        let included: Vec<Drive> = drives.iter().filter(|d| !excluded.contains(&d.letter)).cloned().collect();
        // The indexes of an earlier run are opened memory-mapped before anything is indexed, so a
        // start shows the last results at once and an index that is up to date is never rebuilt.
        let mut opened = Volumes::at(location::resolve(index_drive));
        for drive in &included {
            if let Ok(engine) = opened.open(drive.letter) {
                opened.insert(drive.letter, engine);
            }
        }
        let volumes = Arc::new(opened);
        indexer.start(included, Duration::from_secs(max_age_minutes * 60), false);

        let quick_search = get(KEY_QUICK_SEARCH).is_none_or(|s| s == "1");
        let hotkey = get(KEY_HOTKEY)
            .and_then(|s| Hotkey::parse(&s).ok())
            .unwrap_or_else(|| Hotkey::parse(DEFAULT_HOTKEY).expect("the default is valid"));
        let bar_signals = Arc::new(BarSignals::default());
        let (to_main, from_bar) = crossbeam_channel::unbounded();
        let shell_errors = std::sync::mpsc::channel();
        let quick_bar = Arc::new(Mutex::new(QuickBar::new(
            cc.egui_ctx.clone(),
            Arc::clone(&bar_signals),
            to_main,
            shell_errors.0.clone(),
            lang,
        )));

        let mut app = AnythingApp {
            indexer,
            pager,
            drives,
            volumes,
            query: String::new(),
            options,
            options_before_bar: None,
            sort,
            shown_sort: sort,
            needs_search: true,
            latest_generation: 0,
            searching: false,
            search_error: None,
            search_time: Duration::ZERO,
            total: 0,
            pages: BTreeMap::new(),
            pages_asked: BTreeSet::new(),
            selected: None,
            selected_row: None,
            selected_path: None,
            select_when_loaded: None,
            scroll_to_selected: false,
            visible_rows: 20,
            show_preview,
            preview: None,
            preview_loader,
            preview_request: None,
            edit_when_ready: false,
            pending: None,
            saving: None,
            helper_start: None,
            allow_close: false,
            quitting: false,
            quick_bar,
            bar_signals,
            from_bar,
            background: None,
            quick_search,
            hotkey_text: hotkey.to_string(),
            hotkey_text_error: None,
            hotkey,
            hotkey_error: None,
            close_notice: false,
            close_notice_shown: get(KEY_CLOSE_NOTICE_SHOWN).is_some_and(|s| s == "1"),
            editor,
            editor_confirmed: None,
            editor_confirm: None,
            shell_errors,
            editor_resolved: std::sync::mpsc::channel(),
            excluded,
            index_drive,
            max_age_minutes,
            show_settings: false,
            settings_shown: false,
            move_done: std::sync::mpsc::channel(),
            show_help: false,
            focus_search: true,
            status: None,
            egui_ctx: cc.egui_ctx.clone(),
            tz_offset: local_offset(),
            lang,
            cjk_font,
        };
        // The hotkey and tray icon exist on Windows only.
        if app.quick_search && cfg!(windows) {
            app.start_background(&cc.egui_ctx);
        }
        app
    }

    // ── Quick search and the background window ──

    fn start_background(&mut self, ctx: &egui::Context) {
        match Background::start(self.hotkey, ctx.clone(), Arc::clone(&self.bar_signals)) {
            Ok(background) => self.background = Some(background),
            Err(e) => {
                let t = self.t();
                self.hotkey_error = Some(i18n::fill(t.quick_search_unavailable, &[("error", &e.to_string())]));
            }
        }
    }

    /// Settles the hotkey field once it has lost the focus or Settings has closed.
    fn apply_hotkey_text(&mut self, lost_focus: bool, settings_closed: bool) {
        let works = self.hotkey_error.is_none();
        match hotkey_edit(&self.hotkey_text, self.hotkey, works, lost_focus, settings_closed) {
            HotkeyEdit::Wait => {}
            HotkeyEdit::Keep => {
                self.hotkey_text = self.hotkey.to_string();
                self.hotkey_text_error = None;
            }
            HotkeyEdit::Apply(hotkey) => {
                self.hotkey = hotkey;
                self.hotkey_text = hotkey.to_string();
                self.hotkey_text_error = None;
                // Without the background thread, the error says why that is not running.
                if let Some(background) = &self.background {
                    self.hotkey_error = None;
                    background.set_hotkey(hotkey);
                }
            }
            HotkeyEdit::Invalid(e) => self.hotkey_text_error = Some(e.text(self.t())),
        }
    }

    fn show_main(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
        self.focus_search = true;
    }

    /// Exits the program. Unsaved edits need the window, to ask about them.
    fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        if self.saving.is_some() || self.preview.as_ref().is_some_and(|p| p.dirty) {
            self.show_main(ctx);
        }
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
    }

    /// Finishes closing the window, now that no edits stand in the way.
    fn close_window(&mut self, ctx: &egui::Context) {
        let visible = ctx.input(|i| i.viewport().visible()) != Some(false);
        match close_step(self.background.is_some(), self.quitting, self.close_notice_shown, visible) {
            CloseStep::Exit => {
                self.allow_close = true;
                ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
            }
            CloseStep::Hide => ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Visible(false)),
            CloseStep::NoticeThenHide => self.close_notice = true,
        }
    }

    /// Says once, the first time closing the window would hide it, that Anything keeps running and
    /// how to quit. It is a dialog rather than a tray balloon, because Windows drops those silently
    /// while notifications are off, which would use up the only time this is shown.
    fn close_notice_modal(&mut self, ctx: &egui::Context) {
        if !self.close_notice {
            return;
        }
        let mut keep_running = false;
        let mut exit = false;
        let t = self.t();
        let hotkey = self.hotkey.to_string();
        let modal = egui::Modal::new(egui::Id::unique("close-notice")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading(t.close_notice_title);
            ui.label(i18n::fill(t.close_notice_body, &[("hotkey", &hotkey)]));
            if let Some(err) = &self.hotkey_error {
                ui.add_space(4.0);
                ui.colored_label(ui.visuals().error_fg_color, i18n::fill(t.close_notice_error, &[("error", err)]));
            }
            ui.add_space(4.0);
            ui.label(t.close_notice_how_to_quit);
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                keep_running = ui.button(t.keep_running).clicked();
                exit = ui.button(t.exit_now).clicked();
            });
        });
        // Dismissing it leaves the window open and answers nothing, so it can ask again.
        if modal.should_close() && !keep_running && !exit {
            self.close_notice = false;
        }
        if keep_running || exit {
            self.close_notice = false;
            self.close_notice_shown = true;
        }
        if exit {
            self.quit(ctx);
        } else if keep_running {
            self.close_window(ctx);
        }
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) || self.allow_close {
            return;
        }
        if let Some(saving) = self.saving.as_mut() {
            // Close once the save in progress has finished.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            saving.then = Some(Pending::Close);
        } else if self.preview.as_ref().is_some_and(|p| p.dirty) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.pending = Some(Pending::Close);
            // Closed while hidden (a logoff, the taskbar): the question needs the window.
            self.show_main(ctx);
        } else if self.background.is_some() && !self.quitting {
            // Only the window goes away; the hotkey and the tray icon stay.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_window(ctx);
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        if self.options != SearchOptions::default() {
            // The user has chosen options again since a query came from the bar.
            self.options_before_bar = None;
        }
        while let Ok(query) = self.from_bar.try_recv() {
            // The bar searches with the default options, so this shows the same results. They
            // stand in for the user's own only in this session: those are still what is saved.
            if self.options != SearchOptions::default() {
                self.options_before_bar = Some(self.options);
            }
            self.options = SearchOptions::default();
            self.query = query;
            self.submit_search();
            self.show_main(ctx);
        }
        while let Some(background) = &self.background {
            let event = match background.events.try_recv() {
                Ok(event) => event,
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    // No tray icon or hotkey is left to bring a hidden window back.
                    self.background = None;
                    self.hotkey_error = Some(self.t().quick_search_stopped.into());
                    self.show_main(ctx);
                    break;
                }
            };
            match event {
                hotkey::Event::ShowMain => self.show_main(ctx),
                hotkey::Event::Quit => self.quit(ctx),
                hotkey::Event::HotkeyRegistered(result) => {
                    if let Err(e) = &result {
                        self.set_status(e.clone());
                    }
                    self.hotkey_error = result.err();
                }
            }
        }
    }

    /// Tells the bar about the indexes it searches.
    fn publish_index(&self) {
        self.quick_bar.lock().unwrap_or_else(|e| e.into_inner()).set_volumes(Arc::clone(&self.volumes));
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
        // An idle window paints nothing on its own, and the text would stay up for good.
        self.egui_ctx.request_repaint_after(STATUS_DURATION);
    }

    /// The text of the current language.
    fn t(&self) -> &'static Strings {
        self.lang.strings()
    }

    /// Switches the language of everything on screen, and of the next start, without a restart.
    fn set_language(&mut self, ctx: &egui::Context, lang: Lang) {
        if lang == self.lang {
            return;
        }
        self.lang = lang;
        // Only a language the built-in fonts cannot draw loads the system font, and only once.
        if !self.cjk_font {
            self.cjk_font = i18n::install_fonts(ctx, lang);
        }
        hotkey::set_tray_language(lang);
        self.quick_bar.lock().unwrap_or_else(|e| e.into_inner()).set_language(lang);
        ctx.request_repaint();
    }

    fn max_age(&self) -> Duration {
        Duration::from_secs(self.max_age_minutes * 60)
    }

    fn included_drives(&self) -> Vec<Drive> {
        self.drives.iter().filter(|d| !self.excluded.contains(&d.letter)).cloned().collect()
    }

    // ── Background results ──

    fn poll(&mut self) {
        while let Ok(event) = self.indexer.events.try_recv() {
            match event {
                IndexEvent::Ready { letter, engine } => {
                    if self.excluded.contains(&letter) {
                        continue;
                    }
                    // A new snapshot rather than a mutation: a search already running keeps the set
                    // it started with, and the next one sees this drive.
                    let mut volumes = (*self.volumes).clone();
                    volumes.insert(letter, engine);
                    self.volumes = Arc::new(volumes);
                    self.needs_search = true;
                    self.publish_index();
                }
            }
        }

        // The index moved to another volume: the worker that copied it hands back the root, and the
        // indexes there are opened before the next search, so nothing is rebuilt.
        while let Ok(root) = self.move_done.1.try_recv() {
            self.indexer.set_root(root.clone());
            let mut volumes = Volumes::at(root);
            for drive in self.included_drives() {
                if let Ok(engine) = volumes.open(drive.letter) {
                    volumes.insert(drive.letter, engine);
                }
            }
            self.volumes = Arc::new(volumes);
            self.needs_search = true;
            self.publish_index();
        }

        while let Ok(res) = self.pager.results.try_recv() {
            if res.generation != self.latest_generation {
                continue;
            }
            self.searching = false;
            if let Some(err) = res.error {
                // Keep the previous results visible while the query is being typed.
                self.search_error = Some(err);
                continue;
            }
            self.search_error = None;
            self.search_time = res.elapsed;
            self.shown_sort = res.sort;
            let page = res.offset / PAGE_ROWS;
            // A page that came back empty for a result that has rows belongs to a query that is no
            // longer the one being shown: asking again must be possible, so nothing is kept for it.
            if res.page.rows.is_empty() && page > 0 && page * PAGE_ROWS < self.total {
                self.pages_asked.remove(&page);
                continue;
            }
            if page == 0 {
                // A new query: its total replaces the old one, and its first page replaces every
                // page that belonged to the query before.
                self.total = res.page.total;
                self.pages.clear();
                self.pages_asked.clear();
            }
            self.pages_asked.remove(&page);
            let rows = Arc::new(res.page.rows);
            self.pages.insert(page, Arc::clone(&rows));
            self.restore_selection();
            self.select_pending_row();
        }

        if let Some(preview) = self.preview_loader.poll()
            && self.preview_request.as_ref() == Some(&preview.path)
        {
            self.preview_request = None;
            self.preview = Some(preview);
            if std::mem::take(&mut self.edit_when_ready) {
                self.start_edit();
            }
        }

        if self.needs_search {
            self.needs_search = false;
            self.searching = true;
            self.latest_generation = self.pager.search(Arc::clone(&self.volumes), &self.query, self.options, self.sort);
        }
    }

    // ── Rows and pages ──

    /// The row `row` of the shown result, when its page has arrived.
    fn row_at(&self, row: usize) -> Option<&Row> {
        self.pages.get(&(row / PAGE_ROWS))?.get(row % PAGE_ROWS)
    }

    /// Asks for the page holding `row`, unless it is here or on its way.
    fn ask_page(&mut self, row: usize) {
        let page = row / PAGE_ROWS;
        if self.pages.contains_key(&page) || !self.pages_asked.insert(page) {
            return;
        }
        self.pager.page(self.latest_generation, page * PAGE_ROWS);
    }

    /// The row whose path is `path`, if its page has been fetched.
    fn row_of_path(&self, path: &str) -> Option<usize> {
        for (page, rows) in &self.pages {
            if let Some(at) = rows.iter().position(|row| row.record.path == path) {
                return Some(page * PAGE_ROWS + at);
            }
        }
        None
    }

    /// Finds the previously selected entry again, now that the results have changed. Only the pages
    /// that have been fetched can be searched, so an entry that moved out of them is dropped: the
    /// alternative is to fetch every page to find one row.
    fn restore_selection(&mut self) {
        self.selected = None;
        self.selected_row = None;
        let Some(path) = self.selected_path.clone() else { return };
        match self.row_of_path(&path) {
            Some(row) => {
                self.selected_row = Some(row);
                self.selected = self.row_at(row).cloned();
            }
            None => {
                self.selected_path = None;
                if !self.preview.as_ref().is_some_and(|p| p.dirty) {
                    self.preview = None;
                    self.preview_request = None;
                    self.edit_when_ready = false;
                }
            }
        }
    }

    /// Selects the row a request asked for, once its page has arrived.
    fn select_pending_row(&mut self) {
        let Some(row) = self.select_when_loaded else { return };
        if self.pages.contains_key(&(row / PAGE_ROWS)) {
            self.select_when_loaded = None;
            self.select(row);
        }
    }

    fn submit_search(&mut self) {
        self.needs_search = true;
    }

    // ── Selection ──

    fn request_select(&mut self, row: usize) {
        if row >= self.total {
            return;
        }
        if self.selected_row == Some(row) {
            return;
        }
        if self.saving.is_some() {
            self.set_status(self.t().still_saving);
            return;
        }
        let Some(record) = self.row_at(row).map(|row| row.record.clone()) else {
            // The row is further down than the fetched pages: ask for it and select it then.
            self.ask_page(row);
            self.select_when_loaded = Some(row);
            return;
        };
        if self.preview.as_ref().is_some_and(|p| p.dirty) {
            self.pending = Some(Pending::Select { path: record.path });
            return;
        }
        self.select(row);
    }

    fn select(&mut self, row: usize) {
        let Some(entry) = self.row_at(row).cloned() else { return };
        self.selected_path = Some(entry.record.path.clone());
        self.selected_row = Some(row);
        self.selected = Some(entry);
        self.scroll_to_selected = true;
        self.load_preview();
    }

    /// Selects the item a pending selection named.
    fn select_pending(&mut self, path: &str) {
        if let Some(row) = self.row_of_path(path) {
            self.select(row);
        }
    }

    fn load_preview(&mut self) {
        if !self.show_preview {
            return;
        }
        let Some(entry) = self.selected.as_ref() else { return };
        let path = fs_path(&entry.record.path);
        if self.preview.as_ref().is_some_and(|p| p.path == path || p.dirty)
            || self.preview_request.as_ref() == Some(&path)
        {
            return;
        }
        self.request_preview(path, entry.record.is_dir);
    }

    fn request_preview(&mut self, path: PathBuf, is_dir: bool) {
        self.preview = None;
        self.edit_when_ready = false;
        self.preview_request = Some(path.clone());
        self.preview_loader.submit(path, is_dir, self.lang);
    }

    /// Starts editing the loaded preview. A truncated text preview is first read in full on the
    /// preview thread (the current preview stays visible); editing starts when that arrives.
    fn start_edit(&mut self) {
        let t = self.t();
        let Some(p) = self.preview.as_mut() else { return };
        if p.needs_full_read() {
            let path = p.path.clone();
            self.preview_request = Some(path.clone());
            self.preview_loader.submit_edit(path, self.lang);
            self.edit_when_ready = true;
            self.set_status(t.reading_whole_file);
        } else if let Err(e) = p.begin_edit(t) {
            self.set_status(e);
        }
    }

    fn run_action(&mut self, action: RowAction, ctx: &egui::Context) {
        let Some(entry) = self.selected.clone() else { return };
        let record = entry.record;
        let full = record.path.clone();
        // File-system calls (preview, edit) use the verbatim path; the shell and external programs
        // only take plain paths, so items Win32 would resolve to another file are refused (FC-15).
        let path = fs_path(&full);
        let shell_path = if cfg!(windows) && win32_alias(&full) {
            Err(std::io::Error::other(self.t().win32_alias_refused))
        } else {
            Ok(PathBuf::from(&full))
        };
        let name = record.name.clone();
        let result = match action {
            // The shell can block for seconds (slow share, placeholder, handler load): worker thread.
            RowAction::Open => shell_path.and_then(|p| self.shell_in_background(ctx, move || actions::open(&p))),
            RowAction::Reveal => shell_path.and_then(|p| self.shell_in_background(ctx, move || actions::reveal(&p))),
            RowAction::Properties => shell_path.and_then(|p| self.shell_in_background(ctx, move || actions::properties(&p))),
            RowAction::EditExternal => shell_path.and_then(|p| {
                let editor = self.editor.clone();
                if !self.indexer.elevated {
                    // Resolving looks through every PATH directory, which can hang on a dead
                    // share, so it runs on the worker thread with the launch.
                    return self.shell_in_background(ctx, move || {
                        let program = actions::editor_program(&editor)?;
                        actions::edit_with(&program, &editor, &p)
                    });
                }
                // Elevated, the editor would run as administrator: confirm the command first, once
                // it has resolved (FC-18). The program confirmed is the program launched.
                let resolved = self.editor_resolved.0.clone();
                let repaint = ctx.clone();
                actions::in_background(
                    move || {
                        let program = actions::editor_program(&editor).map_err(|e| e.to_string());
                        let _ = resolved.send(EditorConfirm { command: editor, file: p, program });
                        repaint.request_repaint();
                        Ok(())
                    },
                    |_| {},
                )
            }),
            RowAction::CopyPath => {
                ctx.copy_text(full.clone());
                self.set_status(self.t().copied_path);
                Ok(())
            }
            RowAction::CopyName => {
                ctx.copy_text(name);
                self.set_status(self.t().copied_name);
                Ok(())
            }
            RowAction::EditInline => {
                if !self.show_preview {
                    self.show_preview = true;
                    self.load_preview();
                }
                if self.preview_request.as_ref() == Some(&path) {
                    self.edit_when_ready = true;
                }
                if self.preview.as_ref().is_some_and(|p| p.path == path) {
                    self.start_edit();
                }
                Ok(())
            }
        };
        if let Err(e) = result {
            self.set_status(i18n::fill(self.t().failed, &[("error", &e.to_string())]));
        }
    }

    /// Runs a shell action on a worker thread; a failure reaches the status bar through
    /// [`Self::poll_shell`].
    fn shell_in_background(
        &self,
        ctx: &egui::Context,
        action: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> std::io::Result<()> {
        let errors = self.shell_errors.0.clone();
        let repaint = ctx.clone();
        actions::in_background(action, move |result| {
            if let Err(e) = result {
                let _ = errors.send(e.to_string());
                repaint.request_repaint();
            }
        })
    }

    fn poll_shell(&mut self, ctx: &egui::Context) {
        while let Ok(e) = self.shell_errors.1.try_recv() {
            self.set_status(i18n::fill(self.t().failed, &[("error", &e.to_string())]));
        }
        while let Ok(confirm) = self.editor_resolved.1.try_recv() {
            // A command that now resolves to another program is asked about again.
            let confirmed = self.editor_confirmed.as_ref().is_some_and(|(command, confirmed)| {
                *command == confirm.command && confirm.program.as_ref().is_ok_and(|p| p == confirmed)
            });
            match confirm {
                EditorConfirm { command, file, program: Ok(program) } if confirmed => {
                    if let Err(e) = self.shell_in_background(ctx, move || actions::edit_with(&program, &command, &file)) {
                        self.set_status(i18n::fill(self.t().failed, &[("error", &e.to_string())]));
                    }
                }
                confirm => self.editor_confirm = Some(confirm),
            }
        }
    }

    fn rescan(&mut self) {
        let drives = self.included_drives();
        self.indexer.start(drives, self.max_age(), true);
        self.set_status(self.t().reindexing);
    }

    /// Starts the elevated NTFS helper (UAC prompt) on a background thread. The window keeps
    /// running without administrator rights (FC-18); NTFS drives are re-indexed once it is up.
    fn start_fast_indexing(&mut self, ctx: &egui::Context) {
        if self.helper_start.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new().name("start NTFS helper".into()).spawn(move || {
            let _ = tx.send(MftHelper::launch());
            repaint.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.helper_start = Some(rx);
                self.set_status(self.t().starting_helper);
            }
            Err(e) => {
                let t = self.t();
                self.set_status(i18n::fill(t.could_not_start_helper, &[("error", &e.to_string())]));
            }
        }
    }

    fn poll_helper_start(&mut self) {
        let Some(rx) = &self.helper_start else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(std::io::Error::other("the start thread stopped")),
        };
        self.helper_start = None;
        match result {
            Ok(helper) => {
                self.indexer.set_mft_helper(helper);
                let drives = self.included_drives();
                self.indexer.start(drives, self.max_age(), true);
                self.set_status(self.t().fast_indexing_on);
            }
            Err(e) => {
                let t = self.t();
                self.set_status(i18n::fill(t.fast_indexing_unavailable, &[("error", &e.to_string())]));
            }
        }
    }

    /// Starts saving the edit buffer on a worker thread, so the window stays responsive while
    /// the file is checked, backed up, written and flushed (FC-13). `then` runs once the save
    /// succeeds (switching to another result, or closing).
    fn save_edit(&mut self, force: bool, then: Option<Pending>, ctx: &egui::Context) {
        if self.saving.is_some() {
            self.set_status(self.t().still_saving);
            return;
        }
        let Some(p) = self.preview.as_ref() else { return };
        let job = p.save_job(force);
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new().name("save".into()).spawn(move || {
            let _ = tx.send(job.run());
            repaint.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.saving = Some(Saving { done: rx, then });
                self.set_status(self.t().saving);
            }
            Err(e) => {
                let t = self.t();
                self.set_status(i18n::fill(t.save_failed, &[("error", &e.to_string())]));
            }
        }
    }

    /// Applies a finished save, then continues with whatever waited for it.
    fn poll_save(&mut self, ctx: &egui::Context) {
        let Some(saving) = &self.saving else { return };
        let done = match saving.done.try_recv() {
            Ok(done) => done,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.saving = None;
                self.quitting = false;
                self.set_status(self.t().save_thread_stopped);
                return;
            }
        };
        let then = self.saving.take().and_then(|s| s.then);
        let file_name = |path: &std::path::Path| path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (name, result, dirty) = match self.preview.as_mut() {
            Some(p) => {
                let name = file_name(&p.path);
                let result = p.finish_save(done);
                (name, result, p.dirty)
            }
            // The preview went away while saving. The save still happened (or failed), and
            // whatever waited for it still has to go on.
            None => {
                let (path, result) = done.into_outcome();
                (file_name(&path), result, false)
            }
        };
        match result {
            Ok(()) => {
                let t = self.t();
                self.set_status(i18n::fill(t.saved_file, &[("name", &name)]));
                match then {
                    // Typed while saving: ask again rather than drop those edits.
                    Some(next) if dirty => self.pending = Some(next),
                    Some(Pending::Select { path }) => {
                        self.preview = None;
                        self.select_pending(&path);
                    }
                    Some(Pending::Close) => self.close_window(ctx),
                    None => {}
                }
            }
            Err(SaveError::Conflict(kind)) => {
                self.quitting = false;
                let t = self.t();
                let choose = if self.preview.is_some() { t.choose_overwrite_reload } else { "" };
                let message = i18n::fill(t.not_saved, &[("reason", kind.describe(t)), ("choose", choose)]);
                self.set_status(message);
            }
            Err(SaveError::Io(e)) => {
                self.quitting = false;
                let message = i18n::fill(self.t().save_failed, &[("error", &e)]);
                self.set_status(message);
            }
        }
    }

    // ── Keyboard ──

    fn handle_keys(&mut self, ctx: &egui::Context) {
        // Settings and Help keep egui's Tab order between their own fields.
        if !self.show_settings && !self.show_help {
            match take_tab(ctx) {
                Some(TabMove::ToResults) => {
                    if self.selected_row.is_none() {
                        self.request_select(0);
                    }
                }
                Some(TabMove::ToSearchBox) => select_all_text(ctx, egui::Id::unique(SEARCH_BOX_ID), &self.query),
                None => {}
            }
        }
        let editing_text = ctx.text_edit_focused()
            && ctx
                .memory(|m| m.focused())
                .is_some_and(|id| id != egui::Id::unique(SEARCH_BOX_ID) && id != egui::Id::unique(PREVIEW_TEXT_ID));
        // Settings and Help take Enter and the arrows for their own buttons, not for the results.
        let dialog_open = self.show_settings || self.show_help;
        let mut nav: isize = 0;
        let mut jump: Option<bool> = None; // Some(true) = end, Some(false) = start
        let mut action = None;
        let (mut f1, mut f2, mut f5, mut find, mut save, mut esc) = (false, false, false, false, false, false);
        let page = self.visible_rows.max(1) as isize;

        ctx.input_mut(|i| {
            f1 = i.consume_key(Modifiers::NONE, Key::F1);
            f2 = i.consume_key(Modifiers::NONE, Key::F2);
            f5 = i.consume_key(Modifiers::NONE, Key::F5);
            find = i.consume_key(Modifiers::COMMAND, Key::F);
            save = i.consume_key(Modifiers::COMMAND, Key::S);
            if editing_text {
                return;
            }
            esc = i.consume_key(Modifiers::NONE, Key::Escape);
            if dialog_open {
                return;
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                nav = 1;
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                nav = -1;
            }
            if i.consume_key(Modifiers::NONE, Key::PageDown) {
                nav = page;
            }
            if i.consume_key(Modifiers::NONE, Key::PageUp) {
                nav = -page;
            }
            if i.consume_key(Modifiers::COMMAND, Key::Home) {
                jump = Some(false);
            }
            if i.consume_key(Modifiers::COMMAND, Key::End) {
                jump = Some(true);
            }
            if i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::C) {
                action = Some(RowAction::CopyPath);
            } else if i.consume_key(Modifiers::COMMAND, Key::Enter) {
                action = Some(RowAction::Reveal);
            } else if i.consume_key(Modifiers::ALT, Key::Enter) {
                action = Some(RowAction::Properties);
            } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                action = Some(RowAction::Open);
            } else if i.consume_key(Modifiers::COMMAND, Key::E) {
                action = Some(RowAction::EditExternal);
            } else if i.consume_key(Modifiers::NONE, Key::F4) {
                action = Some(RowAction::EditInline);
            }
        });

        if f1 {
            self.show_help = !self.show_help;
        }
        // Hiding the pane mid-edit would take Save and Discard away with it.
        if f2 && !self.preview.as_ref().is_some_and(|p| p.editing) {
            self.show_preview = !self.show_preview;
            self.load_preview();
        }
        if f5 {
            self.rescan();
        }
        if find {
            self.focus_search = true;
        }
        if save && self.preview.as_ref().is_some_and(|p| p.editing) {
            self.save_edit(false, None, ctx);
        }
        if esc {
            if self.show_help || self.show_settings {
                self.show_help = false;
                self.show_settings = false;
            } else if !self.query.is_empty() {
                self.query.clear();
                self.submit_search();
            }
            self.focus_search = true;
        }

        let len = self.total;
        if len > 0 {
            if nav != 0 {
                let target = match self.selected_row {
                    Some(r) => (r as isize + nav).clamp(0, len as isize - 1) as usize,
                    None => 0,
                };
                self.request_select(target);
            }
            match jump {
                Some(true) => self.request_select(len - 1),
                Some(false) => self.request_select(0),
                None => {}
            }
        }
        if let Some(a) = action {
            if self.selected.is_none() && len > 0 && matches!(a, RowAction::Open) {
                self.request_select(0);
            }
            self.run_action(a, ctx);
        }
    }

    // ── Panels ──

    fn menu_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let t = self.t();
        let p = Palette::of_ui(ui);
        let mut chosen_lang = None;
        // Text on the window's own background, with a hover pill: a row of framed buttons would be
        // the loudest thing on the window, and these are the least used.
        {
            let widgets = &mut ui.style_mut().visuals.widgets;
            for visuals in [&mut widgets.inactive, &mut widgets.hovered, &mut widgets.active, &mut widgets.open] {
                visuals.weak_bg_fill = Color32::TRANSPARENT;
                visuals.bg_stroke = Stroke::NONE;
            }
            widgets.hovered.weak_bg_fill = p.hover;
            widgets.active.weak_bg_fill = p.press;
            ui.spacing_mut().button_padding = Vec2::new(10.0, 4.0);
            ui.spacing_mut().item_spacing.x = 6.0;
        }
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button(t.menu_file, |ui| {
                if ui.add(egui::Button::new(t.menu_reindex).shortcut_text("F5")).clicked() {
                    self.rescan();
                    ui.close();
                }
                if cfg!(windows)
                    && !self.indexer.fast_indexing()
                    && ui.add_enabled(self.helper_start.is_none(), egui::Button::new(t.menu_fast_indexing)).clicked()
                {
                    ui.close();
                    self.start_fast_indexing(ctx);
                }
                if ui.button(t.menu_settings).clicked() {
                    self.show_settings = true;
                    ui.close();
                }
                ui.menu_button(t.menu_language, |ui| {
                    for lang in Lang::ALL {
                        if ui.radio(self.lang == lang, lang.endonym()).clicked() {
                            chosen_lang = Some(lang);
                            ui.close();
                        }
                    }
                });
                ui.separator();
                if ui.button(t.menu_exit).clicked() {
                    self.quit(ctx);
                }
            });
            ui.menu_button(t.menu_search, |ui| {
                let before = self.options;
                ui.checkbox(&mut self.options.match_case, t.menu_match_case);
                ui.checkbox(&mut self.options.match_path, t.menu_match_path);
                ui.checkbox(&mut self.options.regex, t.menu_regex);
                if self.options != before {
                    self.submit_search();
                }
            });
            ui.menu_button(t.menu_view, |ui| {
                let editing = self.preview.as_ref().is_some_and(|p| p.editing);
                let item = egui::Button::selectable(self.show_preview, t.menu_preview_pane).shortcut_text("F2");
                if ui.add_enabled(!editing, item).clicked() {
                    self.show_preview = !self.show_preview;
                    self.load_preview();
                    ui.close();
                }
            });
            ui.menu_button(t.menu_help, |ui| {
                if ui.add(egui::Button::new(t.menu_help_shortcuts).shortcut_text("F1")).clicked() {
                    self.show_help = true;
                    ui.close();
                }
            });
        });
        if let Some(lang) = chosen_lang {
            self.set_language(ctx, lang);
        }
    }

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let p = Palette::of_ui(ui);
        ui.add_space(8.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), theme::SEARCH_HEIGHT), egui::Sense::hover());
        let id = egui::Id::unique(SEARCH_BOX_ID);
        // Read before the field is drawn: a click on it repaints, so the ring is a frame behind at
        // worst and never lags behind a keystroke.
        let focused = ui.memory(|m| m.has_focus(id));
        if ui.is_rect_visible(rect) {
            let stroke = if focused { Stroke::new(1.5, p.accent) } else { Stroke::new(1.0, p.stroke_strong) };
            ui.painter().rect(rect, CornerRadius::same(10), p.surface, stroke, StrokeKind::Inside);
            theme::search_icon(
                ui.painter(),
                egui::pos2(rect.left() + 16.0, rect.center().y),
                15.0,
                if focused { p.accent } else { p.ink3 },
            );
        }

        let field = egui::Rect::from_min_max(rect.min + Vec2::new(34.0, 1.0), rect.max - Vec2::new(10.0, 1.0));
        let mut changed = false;
        theme::inside(ui, field, Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            // A toggle takes the same hover fill as a row, and only the one that is on keeps a
            // background: three filled pills would compete with the field itself.
            ui.style_mut().visuals.widgets.hovered.weak_bg_fill = p.hover;
            ui.style_mut().visuals.widgets.hovered.bg_stroke = Stroke::NONE;
            ui.style_mut().visuals.widgets.inactive.bg_stroke = Stroke::NONE;
            ui.style_mut().visuals.widgets.active.bg_stroke = Stroke::NONE;
            let toggle = |ui: &mut egui::Ui, on: &mut bool, label: &str, tip: &str| {
                let (fill, color) = if *on { (p.accent_soft, p.accent) } else { (Color32::TRANSPARENT, p.ink3) };
                let button = egui::Button::new(RichText::new(label).monospace().size(theme::SMALL).color(color))
                    .fill(fill)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(26.0, 22.0));
                if ui.add(button).on_hover_text(tip).clicked() {
                    *on = !*on;
                    true
                } else {
                    false
                }
            };
            changed |= toggle(ui, &mut self.options.regex, ".*", t.menu_regex);
            changed |= toggle(ui, &mut self.options.match_path, "\\", t.menu_match_path);
            changed |= toggle(ui, &mut self.options.match_case, "Aa", t.menu_match_case);

            let resp = ui.add_sized(
                [ui.available_width(), theme::SEARCH_HEIGHT - 8.0],
                egui::TextEdit::singleline(&mut self.query)
                    .id(id)
                    .hint_text(t.search_hint)
                    .font(egui::FontId::proportional(theme::BODY))
                    .frame(egui::Frame::NONE)
                    .margin(Margin::symmetric(0, 5))
                    .align(egui::Align2::LEFT_CENTER),
            );
            if self.focus_search {
                resp.request_focus();
                self.focus_search = false;
            }
            if resp.changed() {
                changed = true;
            }
            if resp.gained_focus() || resp.lost_focus() {
                // The ring is drawn from the focus of the last frame; one repaint keeps it honest.
                ui.ctx().request_repaint();
            }
        });
        if changed {
            self.submit_search();
        }
        if let Some(err) = &self.search_error {
            ui.add_space(2.0);
            ui.label(RichText::new(format!("⚠ {err}")).size(theme::SMALL).color(p.bad));
        }
        ui.add_space(6.0);
    }

    fn status_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let t = self.t();
        let p = Palette::of_ui(ui);
        // One row, centred: the count, the time, anything the window has to say, and the drives.
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.set_height(theme::CHIP_HEIGHT);
            let entries = self.volumes.total_entries();
            let count = group_digits(self.total);
            let text = if self.query.trim().is_empty() {
                i18n::fill(i18n::plural(t.objects, self.total), &[("count", &count)])
            } else {
                let total_text = group_digits(entries);
                i18n::fill(i18n::plural(t.of_objects, entries), &[("count", &count), ("total", &total_text)])
            };
            theme::line(ui, RichText::new(text).size(13.0).color(p.ink));
            if self.searching {
                ui.spinner();
            } else if self.total > 0 || !self.query.is_empty() {
                let ms = format!("{:.0} ms", self.search_time.as_secs_f64() * 1000.0);
                theme::line(ui, RichText::new(ms).monospace().size(theme::SMALL).color(p.ink3));
            }
            if let Some((msg, at)) = &self.status
                && at.elapsed() < STATUS_DURATION
            {
                theme::divider(ui);
                theme::line(ui, RichText::new(msg).size(theme::SMALL).color(p.warn));
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let statuses: Vec<_> = self.indexer.status.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
                for s in statuses.iter().rev() {
                    drive_chip(ui, s, t);
                }
                if cfg!(windows) && !self.indexer.fast_indexing() {
                    let button = egui::Button::new(RichText::new(t.fast_indexing).size(theme::SMALL))
                        .corner_radius(CornerRadius::same(theme::CHIP_HEIGHT as u8 / 2))
                        .min_size(Vec2::new(0.0, theme::CHIP_HEIGHT));
                    if ui
                        .add_enabled(self.helper_start.is_none(), button)
                        .on_hover_text(t.fast_indexing_tip)
                        .clicked()
                    {
                        self.start_fast_indexing(ctx);
                    }
                    theme::divider(ui);
                }
            });
        });
    }

    fn results_table(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let t = self.t();
        let p = Palette::of_ui(ui);
        if self.total == 0 {
            self.empty_results(ui);
            return;
        }

        let row_height = theme::ROW_HEIGHT;
        self.visible_rows = ((ui.available_height() - theme::HEADER_HEIGHT) / row_height).max(1.0) as usize;
        let mut clicked: Option<usize> = None;
        let mut double_clicked = false;
        let mut menu_action: Option<(usize, RowAction)> = None;
        let mut header_click: Option<SortKey> = None;
        let selected_row = self.selected_row;
        let tz_offset = self.tz_offset;

        // The two text columns take what is left after the fixed ones, so that the size and date
        // columns stay on screen in a narrow window instead of behind a horizontal scroll.
        let width = ui.available_width().max(260.0);
        let (size_width, date_width) = (84.0, 140.0);
        let rest = (width - size_width - date_width).max(190.0);
        let name = rest * 0.38;
        let path = rest * 0.62;

        let mut table = TableBuilder::new(ui)
            // Resized columns are remembered per window width: a width the user chose on a wide
            // window would otherwise push the size and date columns out of a narrow one.
            .id_salt(("results", (width / 40.0) as i32))
            .striped(false)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::initial(name).at_least(110.0).clip(true))
            .column(Column::initial(path).at_least(80.0).clip(true))
            .column(Column::initial(size_width).at_least(64.0))
            .column(Column::remainder().at_least(110.0))
            .min_scrolled_height(0.0);
        if self.scroll_to_selected {
            if let Some(row) = self.selected_row {
                table = table.scroll_to_row(row, None);
            }
            self.scroll_to_selected = false;
        }

        let sort = self.sort;
        table
            .header(theme::HEADER_HEIGHT, |mut header| {
                for (key, title) in [
                    (SortKey::Name, t.col_name),
                    (SortKey::Path, t.col_path),
                    (SortKey::Size, t.col_size),
                    (SortKey::Modified, t.col_modified),
                ] {
                    header.col(|ui| {
                        // The rule under the header is drawn a cell at a time: cells are gapless, so
                        // the four pieces read as one line.
                        let cell = ui.max_rect();
                        // No button padding, so a header sits exactly over the column it names.
                        ui.spacing_mut().button_padding = Vec2::ZERO;
                        let arrow = theme::sort_arrow(sort.key == key, sort.descending);
                        let label = egui::Button::new(RichText::new(title).size(theme::SMALL).color(p.ink3)).frame(false);
                        if matches!(key, SortKey::Size) {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if !arrow.is_empty() {
                                    ui.label(RichText::new(arrow).size(theme::SMALL).color(p.accent));
                                }
                                if ui.add(label).clicked() {
                                    header_click = Some(key);
                                }
                            });
                        } else {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 3.0;
                                if ui.add(label).clicked() {
                                    header_click = Some(key);
                                }
                                if !arrow.is_empty() {
                                    ui.label(RichText::new(arrow).size(theme::SMALL).color(p.accent));
                                }
                            });
                        }
                        ui.painter().hline(cell.x_range(), cell.bottom() - 0.5, Stroke::new(1.0, p.stroke));
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, self.total, |mut row| {
                    let i = row.index();
                    // A row whose page has not arrived is a placeholder that asks for it: the list
                    // stays scrollable at its full length while the page is being fetched.
                    let Some(record) = self.row_at(i).map(|row| row.record.clone()) else {
                        self.ask_page(i);
                        for _ in 0..4 {
                            row.col(|ui| {
                                ui.add(egui::Label::new(RichText::new("…").size(theme::SMALL).color(p.ink3)));
                            });
                        }
                        return;
                    };
                    let is_selected = selected_row == Some(i);
                    row.set_selected(is_selected);
                    let dim = record.attrs & (ATTR_HIDDEN | ATTR_SYSTEM) != 0;
                    let name_color = if dim { p.ink3 } else { p.ink };

                    row.col(|ui| {
                        let cell = ui.max_rect();
                        if is_selected {
                            // The accent marks the row's own edge, so a selected row is findable
                            // without reading the fill.
                            let bar = egui::Rect::from_min_size(cell.left_top(), Vec2::new(2.0, cell.height()));
                            ui.painter().rect_filled(bar, CornerRadius::same(1), p.accent);
                        }
                        let (icon, _) = ui.allocate_exact_size(Vec2::new(16.0, row_height), egui::Sense::hover());
                        theme::paint_icon(ui.painter(), icon, record.is_dir, 16.0, &p);
                        ui.add_space(1.0);
                        ui.add(egui::Label::new(RichText::new(&record.name).color(name_color)).truncate().selectable(false));
                    });
                    row.col(|ui| {
                        ui.add(
                            egui::Label::new(RichText::new(record.parent()).size(theme::SMALL).color(p.ink2))
                                .truncate()
                                .selectable(false),
                        );
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(format_size(record.size)).monospace().size(theme::SMALL).color(p.ink2))
                                    .selectable(false),
                            );
                        });
                    });
                    row.col(|ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format_filetime(record.modified, tz_offset)).monospace().size(theme::SMALL).color(p.ink2),
                            )
                            .selectable(false),
                        );
                    });

                    let resp = row.response();
                    if resp.clicked() || resp.secondary_clicked() {
                        clicked = Some(i);
                    }
                    if resp.double_clicked() {
                        clicked = Some(i);
                        double_clicked = true;
                    }
                    resp.context_menu(|ui| {
                        let items = [
                            (t.open, RowAction::Open),
                            (t.show_in_folder, RowAction::Reveal),
                            (t.edit_inline, RowAction::EditInline),
                            (t.edit_external, RowAction::EditExternal),
                            (t.copy_path, RowAction::CopyPath),
                            (t.copy_name, RowAction::CopyName),
                            (t.properties, RowAction::Properties),
                        ];
                        for (label, act) in items {
                            if matches!(act, RowAction::EditInline | RowAction::EditExternal) && record.is_dir
                                || matches!(act, RowAction::Properties) && !cfg!(windows)
                            {
                                continue;
                            }
                            if ui.button(label).clicked() {
                                menu_action = Some((i, act));
                                ui.close();
                            }
                        }
                    });
                });
            });

        if let Some(key) = header_click {
            self.sort = if self.sort.key == key {
                Sort { key, descending: !self.sort.descending }
            } else {
                Sort { key, descending: matches!(key, SortKey::Size | SortKey::Modified) }
            };
            self.submit_search();
        }
        if let Some(row) = clicked {
            self.request_select(row);
            self.scroll_to_selected = false;
        }
        if double_clicked && self.selected_row == clicked {
            self.run_action(RowAction::Open, ctx);
        }
        if let Some((row, act)) = menu_action {
            self.request_select(row);
            if self.selected_row == Some(row) {
                self.run_action(act, ctx);
            }
        }
    }

    /// What the list says when it has nothing to show: which state it is in, and for an empty
    /// search, what can be typed into the field.
    fn empty_results(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let p = Palette::of_ui(ui);
        let unindexed = self.volumes.is_empty();
        let (msg, hint) = if unindexed && self.indexer.is_busy() {
            (t.indexing_drives, None)
        } else if self.searching {
            (t.searching, None)
        } else if unindexed {
            (t.no_drives_indexed, None)
        } else {
            (t.no_results, Some(t.search_hint))
        };
        ui.centered_and_justified(|ui| {
            ui.vertical_centered(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(52.0, 52.0), egui::Sense::hover());
                if unindexed {
                    theme::paint_icon(ui.painter(), rect, true, 46.0, &p);
                } else {
                    theme::search_icon(ui.painter(), rect.center(), 46.0, p.ink3);
                }
                ui.add_space(12.0);
                ui.label(RichText::new(msg).size(15.0).color(p.ink2));
                if let Some(hint) = hint {
                    ui.add_space(5.0);
                    ui.label(RichText::new(hint).size(theme::SMALL).color(p.ink3));
                }
            });
        });
    }

fn preview_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let t = self.t();
        let p = Palette::of_ui(ui);
        let Some(entry) = self.selected.clone() else {
            ui.add_space(14.0);
            ui.vertical_centered(|ui| {
                ui.add_space(20.0);
                ui.label(RichText::new(t.select_to_preview).size(theme::SMALL).color(p.ink3));
            });
            return;
        };
        self.load_preview();
        let e = entry.record.clone();
        let name = e.name.clone();
        let path = e.path.clone();
        // Which reader built the index of that drive: the status of the volume the row is on.
        let source = self
            .indexer
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&entry.volume)
            .and_then(|s| s.source)
            .unwrap_or(Source::Walk);

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let (icon, _) = ui.allocate_exact_size(Vec2::splat(18.0), egui::Sense::hover());
            theme::paint_icon(ui.painter(), icon, e.is_dir, 18.0, &p);
            ui.add(egui::Label::new(RichText::new(&name).size(theme::HEADING).color(p.ink)).truncate().selectable(false));
        });
        ui.add(egui::Label::new(RichText::new(&path).size(theme::SMALL).color(p.ink2)).truncate().selectable(false))
            .on_hover_text(&path);
        ui.add_space(2.0);
        ui.label(
            RichText::new(i18n::fill(
                t.indexed_by,
                &[
                    ("size", &format_size(e.size)),
                    ("date", &format_filetime(e.modified, self.tz_offset)),
                    (
                        "source",
                        match source {
                            Source::Mft => t.source_mft,
                            Source::Walk => t.source_walk,
                        },
                    ),
                ],
            ))
            .size(theme::SMALL)
            .color(p.ink3),
        );
        // What the file says about itself: how its text was decoded, and, for an executable, the
        // two versions the shell shows on its Details tab.
        let mut facts: Vec<String> = Vec::new();
        if let Some(encoding) = self.preview.as_ref().and_then(|p| p.encoding()) {
            facts.push(i18n::fill(t.encoding, &[("encoding", encoding.name())]));
        }
        if let Some(v) = self.preview.as_ref().and_then(|p| p.version()) {
            if !v.file.is_empty() {
                facts.push(format!("{} {}", t.file_version, v.file));
            }
            if !v.product.is_empty() {
                facts.push(format!("{} {}", t.product_version, v.product));
            }
        }
        if !facts.is_empty() {
            ui.label(RichText::new(facts.join(" · ")).size(theme::SMALL).color(p.ink2));
        }
        ui.add_space(6.0);

        let mut action = None;
        let (mut begin_edit, mut save, mut force_save, mut cancel, mut reload) = (false, false, false, false, false);
        let editing = self.preview.as_ref().is_some_and(|p| p.editing);
        let can_edit = self.preview.as_ref().is_some_and(|p| p.can_edit());
        let not_editable = self.preview.as_ref().and_then(|p| p.not_editable.clone());

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            // One accent button: what a click or a double click does.
            if theme::primary_button(ui, t.open).clicked() {
                action = Some(RowAction::Open);
            }
            if ui.button(t.show_in_folder).clicked() {
                action = Some(RowAction::Reveal);
            }
            if ui.button(t.copy_path).clicked() {
                action = Some(RowAction::CopyPath);
            }
            if !e.is_dir {
                if !editing {
                    let resp = ui.add_enabled(can_edit, egui::Button::new(t.edit));
                    let resp = match &not_editable {
                        Some(reason) => resp.on_disabled_hover_text(i18n::fill(t.cannot_edit_inline, &[("reason", reason)])),
                        None => resp.on_hover_text(t.edit_hint),
                    };
                    if resp.clicked() {
                        begin_edit = true;
                    }
                }
                if ui.button(t.external_editor).on_hover_text(format!("{} (Ctrl+E)", self.editor)).clicked() {
                    action = Some(RowAction::EditExternal);
                }
            }
            if cfg!(windows) && ui.button(t.properties).clicked() {
                action = Some(RowAction::Properties);
            }
        });

        if editing {
            let (dirty, conflict) = self.preview.as_ref().map_or((false, None), |p| (p.dirty, p.conflict));
            let saving = self.saving.is_some();
            ui.horizontal(|ui| {
                if ui.add_enabled(dirty && !saving, egui::Button::new(t.save)).on_hover_text("Ctrl+S").clicked() {
                    save = true;
                }
                if ui.add_enabled(!saving, egui::Button::new(if dirty { t.discard_changes } else { t.done })).clicked() {
                    cancel = true;
                }
                if saving {
                    ui.spinner();
                    ui.weak(t.saving);
                } else if dirty {
                    ui.colored_label(ui.visuals().warn_fg_color, t.modified);
                }
            });
            if let Some(style) = self.preview.as_ref().and_then(|p| p.mixed_newlines_saved_as()) {
                let warning = i18n::fill(t.mixed_newlines, &[("style", style)]);
                ui.colored_label(ui.visuals().warn_fg_color, warning);
            }
            if let Some(kind) = conflict {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(ui.visuals().error_fg_color, kind.describe(t));
                    if ui.add_enabled(!saving, egui::Button::new(t.overwrite)).clicked() {
                        force_save = true;
                    }
                    if ui.add_enabled(!saving, egui::Button::new(t.reload_from_disk)).clicked() {
                        reload = true;
                    }
                });
            }
        }
        ui.add_space(8.0);
        // The body of the pane, on its own surface: a text, an image or a folder listing reads as
        // content rather than as more chrome.
        let pal = p;
        egui::Frame::new()
            .fill(pal.surface)
            .stroke(Stroke::new(1.0, pal.stroke))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                if let Some(p) = self.preview.as_mut() {
                    if p.editing {
                        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                            let resp = ui.add(
                                egui::TextEdit::multiline(&mut p.buffer)
                                    .code_editor()
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(40)
                                    .lock_focus(true),
                            );
                            if resp.changed() {
                                p.dirty = true;
                            }
                        });
                    } else {
                        show_content(ui, &mut p.content, t);
                    }
                } else if self.preview_request.is_some() {
                    ui.label(RichText::new(t.loading_preview).size(theme::SMALL).color(pal.ink3));
                }
            });

        if begin_edit {
            self.start_edit();
        }
        if save {
            self.save_edit(false, None, ctx);
        }
        if force_save {
            self.save_edit(true, None, ctx);
        }
        if cancel && let Some(p) = self.preview.as_mut() {
            p.cancel_edit();
        }
        if reload {
            self.request_preview(fs_path(&path), e.is_dir);
        }
        if let Some(a) = action {
            self.run_action(a, ctx);
        }
    }

    fn unsaved_modal(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.pending else { return };
        let name = self
            .preview
            .as_ref()
            .and_then(|p| p.path.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let closing = matches!(pending, Pending::Close);
        let mut choice = None;
        let t = self.t();
        let modal = egui::Modal::new(egui::Id::unique("unsaved-changes")).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.heading(t.unsaved_title);
            ui.label(i18n::fill(t.unsaved_question, &[("name", &name)]));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(t.save).clicked() {
                    choice = Some(0);
                }
                if ui.button(t.dont_save).clicked() {
                    choice = Some(1);
                }
                if ui.button(t.cancel).clicked() {
                    choice = Some(2);
                }
            });
        });
        if modal.should_close() && choice.is_none() {
            choice = Some(2);
        }
        let Some(choice) = choice else { return };
        let pending = self.pending.take();
        match choice {
            // Saving runs in the background; the pending step follows once it succeeds.
            0 => return self.save_edit(false, pending, ctx),
            1 => {
                if let Some(p) = self.preview.as_mut() {
                    p.cancel_edit();
                }
            }
            _ => {
                self.quitting = false;
                return;
            }
        }
        match pending {
            Some(Pending::Select { path }) => {
                self.preview = None;
                self.select_pending(&path);
            }
            Some(Pending::Close) if closing => self.close_window(ctx),
            _ => {}
        }
    }

    /// Asks before an elevated instance runs the configured editor as administrator. The command
    /// comes from saved settings or the environment, both of which unelevated programs of the same
    /// user can change, so it is shown with the program it resolved to, and confirming runs exactly
    /// that program (FC-18).
    fn editor_confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &self.editor_confirm else { return };
        let mut choice = None;
        let t = self.t();
        let modal = egui::Modal::new(egui::Id::unique("confirm-elevated-editor")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(t.editor_admin_title);
            ui.label(t.editor_admin_body);
            ui.add_space(4.0);
            ui.label(RichText::new(&confirm.command).monospace());
            match &confirm.program {
                Ok(p) => ui.weak(i18n::fill(t.program, &[("path", &p.display().to_string())])),
                Err(e) => ui.colored_label(Color32::RED, e),
            };
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(confirm.program.is_ok(), egui::Button::new(t.run_as_admin)).clicked() {
                    choice = Some(true);
                }
                if ui.button(t.cancel).clicked() {
                    choice = Some(false);
                }
            });
        });
        if modal.should_close() && choice.is_none() {
            choice = Some(false);
        }
        let Some(run) = choice else { return };
        let Some(EditorConfirm { command, file, program: Ok(program) }) = self.editor_confirm.take() else { return };
        if run {
            self.editor_confirmed = Some((command.clone(), program.clone()));
            if let Err(e) = self.shell_in_background(ctx, move || actions::edit_with(&program, &command, &file)) {
                self.set_status(i18n::fill(self.t().failed, &[("error", &e.to_string())]));
            }
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut changed_drives: Vec<(char, bool)> = Vec::new();
        let mut clear_cache = false;
        // The volume the user picked in the index location list, applied after the window is drawn.
        let mut move_index: Option<char> = None;
        let (mut quick_toggled, mut hotkey_lost_focus) = (false, false);
        let mut chosen_lang = None;
        let root = location::resolve(self.index_drive);
        let t = self.t();
        let cjk_font = self.cjk_font;
        egui::Window::new(t.settings)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            // Centred when it first appears, and draggable from there on.
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .show(ctx, |ui| {
                ui.strong(t.language);
                ui.horizontal(|ui| {
                    for lang in Lang::ALL {
                        if ui.radio(self.lang == lang, lang.endonym()).clicked() {
                            chosen_lang = Some(lang);
                        }
                    }
                });
                ui.weak(t.language_note);
                // Chinese without a Chinese font is boxes, which looks like a bug in the program.
                if !cjk_font && self.lang.needs_cjk() {
                    ui.colored_label(ui.visuals().warn_fg_color, t.font_missing);
                }
                ui.add_space(10.0);

                ui.strong(t.external_editor_section);
                ui.label(t.editor_help);
                ui.text_edit_singleline(&mut self.editor);
                ui.add_space(10.0);

                ui.strong(t.drives);
                for d in &self.drives {
                    let mut on = !self.excluded.contains(&d.letter);
                    let mut label = volume_name(d.letter);
                    if !d.label.is_empty() {
                        label.push_str(&format!("  {}", d.label));
                    }
                    if !d.filesystem.is_empty() {
                        label.push_str(&format!("  ({})", d.filesystem));
                    }
                    if ui.checkbox(&mut on, label).changed() {
                        changed_drives.push((d.letter, on));
                    }
                }
                ui.add_space(10.0);

                ui.strong(t.index);
                ui.horizontal(|ui| {
                    ui.label(t.max_age);
                    ui.add(egui::DragValue::new(&mut self.max_age_minutes).range(0..=MAX_AGE_LIMIT_MINUTES).suffix(t.minutes));
                });
                if ui.button(t.delete_cached_indexes).clicked() {
                    clear_cache = true;
                }
                ui.add_space(8.0);
                // One choice, one click: picking a volume moves the indexes there. The move copies
                // whole indexes, so it waits for a running index to finish.
                ui.label(t.index_location);
                let chosen = location::drive_in_use(self.index_drive);
                ui.add_enabled_ui(!self.indexer.is_busy(), |ui| {
                    for d in &self.drives {
                        let mut label = volume_name(d.letter);
                        if let Some(free) = location::free_bytes(d.letter) {
                            label.push_str("  ");
                            label.push_str(&i18n::fill(t.index_drive_free, &[("size", &format_size(free))]));
                        }
                        if ui.radio(chosen == Some(d.letter), label).clicked() && self.index_drive != Some(d.letter) {
                            move_index = Some(d.letter);
                        }
                    }
                });
                ui.weak(i18n::fill(t.index_location_now, &[("path", &root.display().to_string())]));

                // The hotkey and tray icon exist on Windows only.
                if cfg!(windows) {
                    ui.strong(t.quick_search_section);
                    quick_toggled = ui
                        .checkbox(&mut self.quick_search, t.quick_search_checkbox)
                        .on_hover_text(t.quick_search_help)
                        .changed();
                    ui.add_enabled_ui(self.quick_search, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(t.hotkey);
                            let resp = ui.add(egui::TextEdit::singleline(&mut self.hotkey_text).desired_width(140.0));
                            hotkey_lost_focus = resp.lost_focus();
                        });
                    });
                    if let Some(err) = self.hotkey_text_error.as_ref().or(self.hotkey_error.as_ref()) {
                        ui.colored_label(ui.visuals().error_fg_color, err);
                    }
                }
            });
        self.show_settings = open;
        if let Some(lang) = chosen_lang {
            self.set_language(ctx, lang);
        }
        // However Settings closed (its button, Esc), the field went with it without losing focus.
        let settings_closed = std::mem::replace(&mut self.settings_shown, open) && !open;

        if quick_toggled {
            // A half-typed hotkey gives way to the one that will actually be registered, so the
            // field never shows something other than what is in effect.
            if let Ok(hotkey) = Hotkey::parse(&self.hotkey_text) {
                self.hotkey = hotkey;
            }
            self.hotkey_text = self.hotkey.to_string();
            self.hotkey_text_error = None;
            self.hotkey_error = None;
            if self.quick_search {
                self.start_background(ctx);
            } else {
                self.background = None;
            }
        } else {
            self.apply_hotkey_text(hotkey_lost_focus, settings_closed);
        }

        for (letter, on) in changed_drives {
            if on {
                self.excluded.remove(&letter);
                if let Some(d) = self.drives.iter().find(|d| d.letter == letter).cloned() {
                    self.indexer.start(vec![d], self.max_age(), false);
                }
            } else {
                self.excluded.insert(letter);
                self.indexer.remove(letter);
                let mut volumes = (*self.volumes).clone();
                volumes.remove(letter);
                self.volumes = Arc::new(volumes);
                self.publish_index();
                self.submit_search();
            }
        }
        if clear_cache {
            // The in-memory engine kept its caches in the data directory; the disk-backed one keeps
            // them in `X:\.anything`. Both are dropped, so "delete the indexes" means one thing
            // whichever engine is reading them. A directory that is not there is not a failure.
            let legacy = std::fs::remove_dir_all(data_dir().join("index")).or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(e)
                }
            });
            match legacy.and(location::clear(&root).map(|_| ())) {
                Ok(()) => self.set_status(self.t().cache_deleted),
                Err(e) => {
                    let message = i18n::fill(self.t().cache_delete_failed, &[("error", &e.to_string())]);
                    self.set_status(message);
                }
            }
        }
        if let Some(to) = move_index {
            // The setting is adopted at once; the copy itself may be hundreds of megabytes, so it
            // runs on a worker thread and reports a failure through the usual status line. The
            // worker then hands back the new root, and the window reopens the indexes there.
            let from_dir = location::resolve(self.index_drive);
            let to_dir = location::root_for(to);
            self.index_drive = Some(to);
            if from_dir != to_dir {
                let message = i18n::fill(self.t().index_moving, &[("path", &to_dir.display().to_string())]);
                self.set_status(message);
                let done = self.move_done.0.clone();
                let reopened = to_dir.clone();
                let _ = self.shell_in_background(ctx, move || {
                    location::migrate(&from_dir, &to_dir)?;
                    let _ = done.send(reopened);
                    Ok(())
                });
            }
        }
    }

    fn help_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_help;
        let t = self.t();
        let hotkey = self.hotkey.to_string();
        egui::Window::new(t.help_title)
            .open(&mut open)
            .default_width(520.0)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    let rows: &[(&str, &str)] = &[
                        ("foo bar", t.help_and),
                        ("\"foo bar\"", t.help_phrase),
                        ("!foo", t.help_negation),
                        ("foo|bar", t.help_or),
                        ("*.rs   a?c", t.help_wildcards),
                        ("src\\main", t.help_path_term),
                        ("ext:pdf;docx", t.help_ext),
                        ("file:   folder:", t.help_kind),
                        ("size:>100mb", t.help_size),
                        ("dm:today", t.help_dm),
                        ("dm:2026-01-31", t.help_dm_date),
                        ("regex:^a.*z$", t.help_regex),
                        ("path:foo", t.help_path),
                    ];
                    ui.strong(t.help_search);
                    egui::Grid::new("syntax").striped(true).num_columns(2).show(ui, |ui| {
                        for (q, d) in rows {
                            ui.monospace(*q);
                            ui.label(*d);
                            ui.end_row();
                        }
                    });
                    ui.add_space(10.0);
                    ui.strong(t.help_keyboard);
                    let keys: &[(&str, &str)] = &[
                        ("⬆ ⬇  PgUp PgDn", t.help_key_move),
                        ("Enter / double-click", t.help_key_open),
                        ("Ctrl+Enter", t.help_key_reveal),
                        ("Alt+Enter", t.help_key_properties),
                        ("F4", t.help_key_edit_inline),
                        ("Ctrl+S", t.help_key_save),
                        ("Ctrl+E", t.help_key_edit_external),
                        ("Ctrl+Shift+C", t.help_key_copy_path),
                        ("Ctrl+F / Esc", t.help_key_focus),
                        ("Tab", t.help_key_tab),
                        ("F2", t.help_key_preview),
                        ("F5", t.help_key_reindex),
                    ];
                    egui::Grid::new("keys").striped(true).num_columns(2).show(ui, |ui| {
                        for (k, d) in keys {
                            ui.monospace(*k);
                            ui.label(*d);
                            ui.end_row();
                        }
                    });
                    // The hotkey and the bar exist on Windows only.
                    if cfg!(windows) {
                        ui.add_space(10.0);
                        ui.strong(t.help_bar);
                        ui.label(i18n::fill(t.help_bar_intro, &[("hotkey", &hotkey)]));
                        let bar_keys: &[(&str, &str)] = &[
                            ("Up / Down", t.help_key_move),
                            ("Enter", t.help_key_open),
                            ("Ctrl+Enter", t.help_key_reveal),
                            ("Shift+Enter", t.help_bar_all),
                            ("Ctrl+Shift+C", t.help_key_copy_path),
                            ("Esc", t.help_bar_close),
                        ];
                        egui::Grid::new("bar-keys").striped(true).num_columns(2).show(ui, |ui| {
                            for (k, d) in bar_keys {
                                ui.monospace(*k);
                                ui.label(*d);
                                ui.end_row();
                            }
                        });
                    }
                });
            });
        self.show_help = open;
    }
}

fn show_content(ui: &mut egui::Ui, content: &mut Content, t: &Strings) {
    let pal = Palette::of_ui(ui);
    // Uploaded once; the texture is freed when the preview is replaced.
    if let Content::Image(image) = content
        && let Some(pixels) = image.pixels.take()
    {
        image.texture = Some(ui.ctx().load_texture("preview-image", pixels, egui::TextureOptions::LINEAR));
    }
    match &*content {
        Content::Text { shown, truncated, .. } => {
            if *truncated {
                ui.weak(t.showing_beginning);
            }
            egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                let mut view: &str = shown;
                ui.add(
                    egui::TextEdit::multiline(&mut view)
                        .id(egui::Id::unique(PREVIEW_TEXT_ID))
                        .code_editor()
                        .desired_width(f32::INFINITY),
                );
            });
        }
        Content::Image(image) => {
            if let Some(texture) = &image.texture {
                egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                    ui.add(egui::Image::new(texture).max_size(ui.available_size()).maintain_aspect_ratio(true));
                });
            }
        }
        Content::Binary(dump) => {
            ui.weak(t.binary_file);
            egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(dump).monospace()).extend());
            });
        }
        Content::Directory { entries, total } => {
            let count = group_digits(*total);
            ui.weak(i18n::fill(i18n::plural(t.directory_items, *total), &[("count", &count)]));
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                for (is_dir, name) in entries {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let (icon, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
                        theme::paint_icon(ui.painter(), icon, *is_dir, 14.0, &pal);
                        ui.label(RichText::new(name).color(if *is_dir { pal.ink } else { pal.ink2 }));
                    });
                }
                if *total > entries.len() {
                    let more = (total - entries.len()).to_string();
                    ui.weak(i18n::fill(t.directory_more, &[("count", &more)]));
                }
            });
        }
        Content::Message(msg) => {
            ui.weak(msg);
        }
    }
}

fn drive_chip(ui: &mut egui::Ui, s: &crate::indexer::VolumeStatus, t: &Strings) {
    use std::sync::atomic::Ordering;
    let p = Palette::of_ui(ui);
    let letter = volume_name(s.drive.letter);
    let progress = s.progress.load(Ordering::Relaxed);
    let total = s.total.load(Ordering::Relaxed);
    let (text, dot, tip) = match &s.phase {
        Phase::Waiting => (letter, p.ink3, t.drive_waiting.to_string()),
        Phase::Indexing(Source::Mft) => {
            let pct = (progress * 100).checked_div(total).unwrap_or(0);
            (format!("{letter} {pct}%"), p.accent, t.drive_reading_mft.to_string())
        }
        Phase::Indexing(Source::Walk) => (
            format!("{letter} {}", group_digits(progress)),
            p.accent,
            if cfg!(windows) { t.drive_scanning_admin } else { t.drive_scanning }.to_string(),
        ),
        Phase::Ready => {
            let count = group_digits(s.entries);
            let mut tip = i18n::fill(i18n::plural(t.drive_entries, s.entries), &[("count", &count)]);
            if let Some(src) = s.source {
                let source = match src {
                    Source::Mft => t.source_mft,
                    Source::Walk => t.source_walk,
                };
                tip.push_str(&format!(" · {source}"));
            }
            if let Some(at) = s.built_at {
                tip.push_str(&format!(" · {}", i18n::fill(t.drive_indexed, &[("ago", &ago(at, t))])));
            }
            if let Some(took) = s.build_time {
                let seconds = format!("{:.1}", took.as_secs_f64());
                tip.push_str(&format!(" · {}", i18n::fill(t.drive_build_time, &[("seconds", &seconds)])));
            }
            if s.refreshing {
                tip.push_str(&format!(" · {}", t.drive_refreshing));
            }
            if s.skipped > 0 {
                let skipped = group_digits(s.skipped);
                let line = i18n::fill(i18n::plural(t.drive_skipped, s.skipped), &[("count", &skipped)]);
                tip.push_str(&format!("\n{line}"));
            }
            if s.not_followed > 0 {
                let folders = group_digits(s.not_followed);
                let line = i18n::fill(i18n::plural(t.drive_not_followed, s.not_followed), &[("count", &folders)]);
                tip.push_str(&format!("\n{line}"));
            }
            if let Some(err) = &s.cache_error {
                tip.push_str(&format!("\n{}", i18n::fill(t.drive_cache_error, &[("error", err)])));
            }
            // A dot says the state without a glyph for each one: green is indexed, the accent is
            // being worked on (or refreshed), every drive is otherwise quiet.
            (letter, if s.refreshing { p.accent } else { p.good }, tip)
        }
        Phase::Failed(err) => (letter, p.bad, i18n::fill(t.index_failed, &[("error", err)])),
    };
    // The dot says what the drive is doing; a spinner beside it only made the row taller than the
    // text it sits next to.
    theme::chip(ui, &text, Some(dot)).on_hover_text(tip);
}

fn ago(t: SystemTime, s: &Strings) -> String {
    let secs = t.elapsed().unwrap_or_default().as_secs();
    let count = |unit: u64| (secs / unit).to_string();
    match secs {
        0..=59 => s.ago_just_now.into(),
        60..=3599 => i18n::fill(s.ago_minutes, &[("count", &count(60))]),
        3600..=86_399 => i18n::fill(s.ago_hours, &[("count", &count(3600))]),
        _ => {
            let days = secs / 86_400;
            i18n::fill(i18n::plural(s.ago_days, days as usize), &[("count", &days.to_string())])
        }
    }
}

fn encode_sort(s: Sort) -> String {
    let key = match s.key {
        SortKey::Name => "name",
        SortKey::Path => "path",
        SortKey::Size => "size",
        SortKey::Modified => "modified",
    };
    format!("{key}:{}", if s.descending { "desc" } else { "asc" })
}

fn decode_sort(s: &str) -> Sort {
    let (key, dir) = s.split_once(':').unwrap_or((s, "asc"));
    let key = match key {
        "path" => SortKey::Path,
        "size" => SortKey::Size,
        "modified" => SortKey::Modified,
        _ => SortKey::Name,
    };
    Sort { key, descending: dir == "desc" }
}

impl eframe::App for AnythingApp {
    /// Also runs while the window is hidden, when `ui` does not: everything that has to keep going
    /// then (the tray icon, indexing for the bar, closing) belongs here.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_close_request(ctx);
        self.poll_background(ctx);
        self.poll();
        self.poll_save(ctx);
        self.poll_helper_start();
        self.poll_shell(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        if self.background.is_some() {
            // The bar is its own window and would otherwise follow the theme that window reports;
            // it takes this one's instead, so the two never disagree.
            let dark = ui.visuals().dark_mode;
            self.quick_bar.lock().unwrap_or_else(|e| e.into_inner()).set_dark(dark);
            quick_bar::register(&ctx, &self.quick_bar);
        }
        if self.pending.is_none() && self.editor_confirm.is_none() && !self.close_notice {
            self.handle_keys(&ctx);
        }
        self.poll();
        if self.indexer.is_busy() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        let p = Palette::of_ui(ui);
        // The window is one grey; only the list gets a surface of its own, so the results are the
        // one thing that reads as content.
        let bar = egui::Frame::new().fill(p.bg).inner_margin(Margin { left: 10, right: 10, top: 4, bottom: 2 });
        let strip = egui::Frame::new().fill(p.bg).inner_margin(Margin::symmetric(12, 0));
        // The footer keeps air above and below, so its pills are not clipped by the window's own
        // rounded corner.
        let footer = egui::Frame::new().fill(p.bg).inner_margin(Margin { left: 12, right: 12, top: 6, bottom: 6 });
        let list = egui::Frame::new().fill(p.surface).inner_margin(Margin { left: 10, right: 10, top: 0, bottom: 0 });
        egui::Panel::top("menu").frame(bar).show_separator_line(false).show(ui, |ui| self.menu_bar(ui, &ctx));
        egui::Panel::top("search").frame(strip).show_separator_line(false).show(ui, |ui| self.search_bar(ui));
        egui::Panel::bottom("status").frame(footer).show_separator_line(false).show(ui, |ui| self.status_bar(ui, &ctx));
        if self.show_preview {
            egui::Panel::right("preview")
                .resizable(true)
                .default_size(420.0)
                .min_size(240.0)
                .frame(strip)
                .show(ui, |ui| self.preview_panel(ui, &ctx));
        }
        egui::CentralPanel::default().frame(list).show(ui, |ui| self.results_table(ui, &ctx));

        self.settings_window(&ctx);
        self.help_window(&ctx);
        self.unsaved_modal(&ctx);
        self.editor_confirm_modal(&ctx);
        self.close_notice_modal(&ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        storage.set_string(KEY_EDITOR, self.editor.clone());
        storage.set_string(KEY_EXCLUDED, self.excluded.iter().collect());
        storage.set_string(KEY_MAX_AGE, self.max_age_minutes.to_string());
        storage.set_string(KEY_PREVIEW, if self.show_preview { "1" } else { "0" }.into());
        let options = options_to_save(self.options, self.options_before_bar);
        let mut flags = String::new();
        if options.match_case {
            flags.push('c');
        }
        if options.match_path {
            flags.push('p');
        }
        if options.regex {
            flags.push('r');
        }
        storage.set_string(KEY_OPTIONS, flags);
        storage.set_string(KEY_SORT, encode_sort(self.sort));
        storage.set_string(KEY_QUICK_SEARCH, if self.quick_search { "1" } else { "0" }.into());
        // Not the field's text, which may be half-typed.
        storage.set_string(KEY_HOTKEY, self.hotkey.to_string());
        storage.set_string(KEY_CLOSE_NOTICE_SHOWN, if self.close_notice_shown { "1" } else { "0" }.into());
        storage.set_string(KEY_LANG, self.lang.tag().into());
        storage.set_string(KEY_INDEX_DRIVE, self.index_drive.map(String::from).unwrap_or_default());
        // An earlier build stored a whole path under this name; it means nothing now.
        storage.remove_string(KEY_INDEX_ROOT_OLD);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Asks the background thread to remove the tray icon; main waits briefly for it to finish.
        self.background = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notice_comes_once_before_the_first_hide() {
        assert_eq!(close_step(true, false, false, true), CloseStep::NoticeThenHide);
        assert_eq!(close_step(true, false, true, true), CloseStep::Hide);
    }

    #[test]
    fn exiting_never_stops_for_the_notice() {
        assert_eq!(close_step(true, true, false, true), CloseStep::Exit);
        assert_eq!(close_step(false, false, false, true), CloseStep::Exit);
    }

    /// An outside close of a hidden window must not use up the notice where nobody can see it.
    #[test]
    fn a_hidden_window_does_not_use_up_the_notice() {
        assert_eq!(close_step(true, false, false, false), CloseStep::Hide);
    }

    #[test]
    fn an_unchanged_working_hotkey_is_not_registered_again() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        assert_eq!(hotkey_edit("alt+space", alt_space, true, true, false), HotkeyEdit::Keep);
        assert_eq!(hotkey_edit("Alt+Space", alt_space, true, false, true), HotkeyEdit::Keep);
    }

    #[test]
    fn a_hotkey_that_failed_is_registered_again() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        assert_eq!(hotkey_edit("Alt+Space", alt_space, false, true, false), HotkeyEdit::Apply(alt_space));
        // Not each time Settings closes, though, only when the user leaves the field with it.
        assert_eq!(hotkey_edit("Alt+Space", alt_space, false, false, true), HotkeyEdit::Keep);
    }

    #[test]
    fn a_new_hotkey_is_registered_and_a_wrong_one_explained() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        let ctrl_k = Hotkey::parse("Ctrl+K").unwrap();
        assert_eq!(hotkey_edit("Ctrl+K", alt_space, true, true, false), HotkeyEdit::Apply(ctrl_k));
        assert!(matches!(hotkey_edit("Ctrl+", alt_space, true, true, false), HotkeyEdit::Invalid(_)));
    }

    #[test]
    fn the_hotkey_waits_while_it_is_typed() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        assert_eq!(hotkey_edit("Ctrl+K", alt_space, true, false, false), HotkeyEdit::Wait);
    }

    /// Closing Settings with the caret still in the field never produces a lost focus.
    #[test]
    fn closing_settings_registers_the_typed_hotkey() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        let ctrl_k = Hotkey::parse("Ctrl+K").unwrap();
        assert_eq!(hotkey_edit("Ctrl+K", alt_space, true, false, true), HotkeyEdit::Apply(ctrl_k));
    }

    #[test]
    fn closing_settings_on_a_half_typed_hotkey_shows_the_one_in_effect() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        assert_eq!(hotkey_edit("Ctrl+", alt_space, true, false, true), HotkeyEdit::Keep);
        assert_eq!(hotkey_edit("Ctrl+", alt_space, false, false, true), HotkeyEdit::Keep);
    }

    /// `Shift+Enter` from the bar used to overwrite the saved options with the defaults.
    #[test]
    fn a_query_from_the_bar_does_not_replace_the_saved_options() {
        let own = SearchOptions { regex: true, match_case: true, ..Default::default() };
        assert_eq!(options_to_save(SearchOptions::default(), Some(own)), own);
        assert_eq!(options_to_save(own, None), own);
    }

    #[test]
    fn options_chosen_after_a_query_from_the_bar_are_saved() {
        let own = SearchOptions { regex: true, ..Default::default() };
        let chosen = SearchOptions { match_path: true, ..Default::default() };
        assert_eq!(options_to_save(chosen, Some(own)), chosen);
    }

    fn tab() -> egui::RawInput {
        egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        }
    }

    /// One frame of the search box, a button after it and another text field, with Tab taken as
    /// `handle_keys` takes it.
    fn frame(ctx: &egui::Context, input: egui::RawInput, query: &mut String, other: &mut String) -> Option<TabMove> {
        let mut moved = None;
        let mut output = ctx.run_ui(input, |ui| {
            moved = take_tab(ui.ctx());
            if moved == Some(TabMove::ToSearchBox) {
                select_all_text(ui.ctx(), egui::Id::unique(SEARCH_BOX_ID), query);
            }
            ui.add(egui::TextEdit::singleline(&mut *query).id(egui::Id::unique(SEARCH_BOX_ID)));
            let _ = ui.button("Next");
            ui.add(egui::TextEdit::singleline(&mut *other).id(egui::Id::unique("other")));
        });
        // No renderer takes the font texture here.
        output.textures_delta.clear();
        moved
    }

    fn focused(ctx: &egui::Context) -> Option<egui::Id> {
        ctx.memory(|m| m.focused())
    }

    /// Tab used to hand the focus from the search box to the next widget in egui's order.
    #[test]
    fn tab_moves_from_the_search_box_to_the_results() {
        let ctx = egui::Context::default();
        let (mut query, mut other) = ("report".to_string(), String::new());
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);
        ctx.memory_mut(|m| m.request_focus(egui::Id::unique(SEARCH_BOX_ID)));
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);

        assert_eq!(frame(&ctx, tab(), &mut query, &mut other), Some(TabMove::ToResults));
        assert_eq!(focused(&ctx), None);
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);
        assert_eq!(focused(&ctx), None);
    }

    #[test]
    fn tab_from_the_results_selects_the_whole_query() {
        let ctx = egui::Context::default();
        let (mut query, mut other) = ("report".to_string(), String::new());
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);

        assert_eq!(frame(&ctx, tab(), &mut query, &mut other), Some(TabMove::ToSearchBox));
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);
        assert_eq!(focused(&ctx), Some(egui::Id::unique(SEARCH_BOX_ID)));
        let range = egui::TextEdit::load_state(&ctx, egui::Id::unique(SEARCH_BOX_ID)).and_then(|s| s.cursor.char_range());
        let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(6));
        assert_eq!(range.map(|r| r.as_sorted_char_range()), Some(all.as_sorted_char_range()));
    }

    #[test]
    fn other_text_fields_keep_tab() {
        let ctx = egui::Context::default();
        let (mut query, mut other) = ("report".to_string(), String::new());
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);
        ctx.memory_mut(|m| m.request_focus(egui::Id::unique("other")));
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);

        assert_eq!(frame(&ctx, tab(), &mut query, &mut other), None);
    }
}
