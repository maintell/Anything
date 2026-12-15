//! The interface language.
//!
//! Every piece of text the interface shows lives in one table per language, declared once with
//! [`strings!`]: a field missing from one language is a compile error, and a template whose
//! `{placeholders}` differ between languages fails [`tests::every_placeholder_is_in_every_language`].
//! Messages made of several parts are composed with [`fill`]; `one|other` templates are picked
//! with [`plural`].

use eframe::egui;

/// The interface languages. Adding one means a variant here, a table below and, for a script the
/// built-in fonts do not cover, an entry in [`CJK_FONTS`] (or a list of its own, if the script is
/// not a CJK one).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Lang {
    #[default]
    En,
    ZhHans,
}

impl Lang {
    /// In the order Settings lists them.
    pub const ALL: [Lang; 2] = [Lang::En, Lang::ZhHans];

    /// The tag saved in the settings file and taken from `ANYTHING_LANG`.
    pub fn tag(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::ZhHans => "zh-Hans",
        }
    }

    /// The language's name in that language, so whoever cannot read the current one finds theirs.
    pub fn endonym(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::ZhHans => "简体中文",
        }
    }

    pub fn strings(self) -> &'static Strings {
        match self {
            Lang::En => &EN,
            Lang::ZhHans => &ZH_HANS,
        }
    }

    /// Whether the interface text needs glyphs the built-in fonts lack. A CJK font is loaded
    /// anyway (file names are the user's, not the interface's), so `false` only means the warning
    /// about missing glyphs applies if this language is chosen.
    pub fn needs_cjk(self) -> bool {
        matches!(self, Lang::ZhHans)
    }

    /// Reads a tag the way `ANYTHING_LANG`, the settings file or a system locale spells it: `en`,
    /// `en-US`, `zh`, `zh-CN`, `zh-Hans-CN`. Chinese of any script reads simplified: it is the
    /// only Chinese table, and it is closer to `zh-Hant` than English is.
    pub fn parse(tag: &str) -> Option<Lang> {
        let tag = tag.trim().replace('_', "-").to_ascii_lowercase();
        match tag.split('-').next()? {
            "en" => Some(Lang::En),
            "zh" => Some(Lang::ZhHans),
            _ => None,
        }
    }

    /// The language to start in: `ANYTHING_LANG` when it is set, else the system's.
    pub fn detect() -> Lang {
        std::env::var("ANYTHING_LANG").ok().and_then(|tag| Lang::parse(&tag)).unwrap_or_else(Lang::system)
    }

    /// The language Windows or the desktop session is in, English when that is neither Chinese nor
    /// a locale this program can read.
    fn system() -> Lang {
        system_language()
    }
}

#[cfg(windows)]
fn system_language() -> Lang {
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
    // SAFETY: no pointers or buffers involved; the call only reads the user's interface language.
    let langid = unsafe { GetUserDefaultUILanguage() };
    // The low 10 bits are the primary language, 0x04 being Chinese.
    if langid & 0x3FF == 0x04 { Lang::ZhHans } else { Lang::En }
}

#[cfg(not(windows))]
fn system_language() -> Lang {
    for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(name)
            && let Some(lang) = Lang::parse(&value)
        {
            return lang;
        }
    }
    Lang::En
}

/// One language's text. Built by [`strings!`]; use [`Lang::strings`] to pick the current one.
pub struct Strings {
    // ── Menus ──
    pub menu_file: &'static str,
    pub menu_search: &'static str,
    pub menu_view: &'static str,
    pub menu_help: &'static str,
    pub menu_reindex: &'static str,
    pub menu_fast_indexing: &'static str,
    pub menu_settings: &'static str,
    pub menu_exit: &'static str,
    pub menu_match_case: &'static str,
    pub menu_match_path: &'static str,
    pub menu_regex: &'static str,
    pub menu_preview_pane: &'static str,
    pub menu_help_shortcuts: &'static str,
    pub menu_language: &'static str,

    // ── Search bar ──
    pub search_hint: &'static str,

    // ── Status bar ──
    pub objects: &'static str,
    pub of_objects: &'static str,
    pub fast_indexing: &'static str,
    pub fast_indexing_tip: &'static str,
    pub still_saving: &'static str,
    pub copied_path: &'static str,
    pub copied_name: &'static str,
    pub failed: &'static str,
    pub reindexing: &'static str,
    pub starting_helper: &'static str,
    pub could_not_start_helper: &'static str,
    pub fast_indexing_on: &'static str,
    pub fast_indexing_unavailable: &'static str,
    pub saving: &'static str,
    pub save_failed: &'static str,
    pub save_thread_stopped: &'static str,
    pub saved_file: &'static str,
    pub not_saved: &'static str,
    pub choose_overwrite_reload: &'static str,
    pub reading_whole_file: &'static str,
    pub quick_search_stopped: &'static str,
    pub quick_search_unavailable: &'static str,

    // ── Drive chips ──
    pub drive_waiting: &'static str,
    pub drive_reading_mft: &'static str,
    pub drive_scanning_admin: &'static str,
    pub drive_scanning: &'static str,
    pub drive_entries: &'static str,
    pub drive_indexed: &'static str,
    pub drive_build_time: &'static str,
    pub drive_refreshing: &'static str,
    pub drive_skipped: &'static str,
    pub drive_not_followed: &'static str,
    pub drive_cache_error: &'static str,
    pub index_failed: &'static str,
    pub ago_just_now: &'static str,
    pub ago_minutes: &'static str,
    pub ago_hours: &'static str,
    pub ago_days: &'static str,

    // ── Results ──
    pub no_results: &'static str,
    pub searching: &'static str,
    pub indexing_drives: &'static str,
    pub no_drives_indexed: &'static str,
    pub col_name: &'static str,
    pub col_path: &'static str,
    pub col_size: &'static str,
    pub col_modified: &'static str,

    // ── Row actions ──
    pub open: &'static str,
    pub show_in_folder: &'static str,
    pub edit_inline: &'static str,
    pub edit_external: &'static str,
    pub copy_path: &'static str,
    pub copy_name: &'static str,
    pub properties: &'static str,

    // ── Preview pane ──
    pub select_to_preview: &'static str,
    pub indexed_by: &'static str,
    /// `{encoding}` — how a text file was decoded, shown when it is not plain UTF-8.
    pub encoding: &'static str,
    pub file_version: &'static str,
    pub product_version: &'static str,
    pub source_mft: &'static str,
    pub source_walk: &'static str,
    pub edit: &'static str,
    pub cannot_edit_inline: &'static str,
    pub only_text_editable: &'static str,
    pub save_race: &'static str,
    pub image_too_large: &'static str,
    pub decoder_failed: &'static str,
    pub whole_file_not_read: &'static str,
    pub edit_hint: &'static str,
    pub external_editor: &'static str,
    pub save: &'static str,
    pub discard_changes: &'static str,
    pub done: &'static str,
    pub modified: &'static str,
    pub mixed_newlines: &'static str,
    pub overwrite: &'static str,
    pub reload_from_disk: &'static str,
    pub loading_preview: &'static str,
    pub showing_beginning: &'static str,
    pub binary_file: &'static str,
    pub directory_items: &'static str,
    pub directory_more: &'static str,
    pub reason_not_readable: &'static str,
    pub reason_not_local: &'static str,
    pub reason_image: &'static str,
    pub reason_binary: &'static str,
    pub reason_too_large: &'static str,
    pub reason_not_utf8: &'static str,
    pub cannot_read_file: &'static str,
    pub cannot_read_folder: &'static str,
    pub cannot_show_image: &'static str,
    pub preview_cancelled: &'static str,
    pub not_regular_file: &'static str,
    pub cloud_placeholder: &'static str,

    // ── Conflict and save errors ──
    pub conflict_changed: &'static str,
    pub conflict_replaced: &'static str,
    pub conflict_deleted: &'static str,

    // ── Modals ──
    pub unsaved_title: &'static str,
    pub unsaved_question: &'static str,
    pub dont_save: &'static str,
    pub cancel: &'static str,
    pub editor_admin_title: &'static str,
    pub editor_admin_body: &'static str,
    pub program: &'static str,
    pub run_as_admin: &'static str,
    pub close_notice_title: &'static str,
    pub close_notice_body: &'static str,
    pub close_notice_error: &'static str,
    pub close_notice_how_to_quit: &'static str,
    pub keep_running: &'static str,
    pub exit_now: &'static str,

    // ── Settings ──
    pub settings: &'static str,
    pub language: &'static str,
    pub language_note: &'static str,
    pub font_missing: &'static str,
    pub external_editor_section: &'static str,
    pub editor_help: &'static str,
    pub drives: &'static str,
    pub index: &'static str,
    pub max_age: &'static str,
    pub minutes: &'static str,
    pub cache_path: &'static str,
    pub delete_cached_indexes: &'static str,
    pub index_root_help: &'static str,
    pub index_root_auto: &'static str,
    pub index_root_recommend: &'static str,
    pub index_root_move: &'static str,
    pub index_root_move_help: &'static str,
    pub index_root_now: &'static str,
    pub index_moving: &'static str,
    pub cache_deleted: &'static str,
    pub cache_delete_failed: &'static str,
    pub quick_search_section: &'static str,
    pub quick_search_checkbox: &'static str,
    pub quick_search_help: &'static str,
    pub hotkey: &'static str,

    // ── Hotkey errors ──
    pub hotkey_unknown_key: &'static str,
    pub hotkey_more_than_one_key: &'static str,
    pub hotkey_no_key: &'static str,
    pub hotkey_needs_modifier: &'static str,
    pub hotkey_unavailable: &'static str,

    /// Windows would resolve some names (`a.`, `CON`, a trailing space) to another item.
    pub win32_alias_refused: &'static str,

    // ── Tray menu ──
    pub tray_open: &'static str,
    pub tray_search: &'static str,
    pub tray_exit: &'static str,

    // ── Quick search bar ──
    pub bar_hint: &'static str,
    pub bar_footer: &'static str,

    // ── Help window ──
    pub help_title: &'static str,
    pub help_search: &'static str,
    pub help_keyboard: &'static str,
    pub help_bar: &'static str,
    pub help_bar_intro: &'static str,
    pub help_and: &'static str,
    pub help_phrase: &'static str,
    pub help_negation: &'static str,
    pub help_or: &'static str,
    pub help_wildcards: &'static str,
    pub help_path_term: &'static str,
    pub help_ext: &'static str,
    pub help_kind: &'static str,
    pub help_size: &'static str,
    pub help_dm: &'static str,
    pub help_dm_date: &'static str,
    pub help_regex: &'static str,
    pub help_path: &'static str,
    pub help_key_move: &'static str,
    pub help_key_open: &'static str,
    pub help_key_reveal: &'static str,
    pub help_key_properties: &'static str,
    pub help_key_edit_inline: &'static str,
    pub help_key_save: &'static str,
    pub help_key_edit_external: &'static str,
    pub help_key_copy_path: &'static str,
    pub help_key_focus: &'static str,
    pub help_key_tab: &'static str,
    pub help_key_preview: &'static str,
    pub help_key_reindex: &'static str,
    pub help_bar_all: &'static str,
    pub help_bar_close: &'static str,
}

/// Declares the text of every language at once: `field: "English" / "other"`.
macro_rules! strings {
    ($($field:ident: $en:literal / $zh:literal),* $(,)?) => {
        static EN: Strings = Strings { $($field: $en,)* };
        static ZH_HANS: Strings = Strings { $($field: $zh,)* };

        #[cfg(test)]
        const ALL_TEXT: &[(&str, &str, &str)] = &[$( (stringify!($field), $en, $zh), )*];
    };
}

strings! {
    // ── Menus ──
    menu_file: "File" / "文件",
    menu_search: "Search" / "搜索",
    menu_view: "View" / "视图",
    menu_help: "Help" / "帮助",
    menu_reindex: "Re-index all drives" / "重新索引所有驱动器",
    menu_fast_indexing: "Fast NTFS indexing (asks for administrator rights)" / "快速 NTFS 索引（会请求管理员权限）",
    menu_settings: "Settings…" / "设置…",
    menu_exit: "Exit" / "退出",
    menu_match_case: "Match case" / "区分大小写",
    menu_match_path: "Match full path" / "匹配完整路径",
    menu_regex: "Regular expression" / "正则表达式",
    menu_preview_pane: "Preview pane" / "预览窗格",
    menu_help_shortcuts: "Search syntax & shortcuts" / "搜索语法与快捷键",
    menu_language: "Language" / "语言",

    // ── Search bar ──
    search_hint: "Search everything…   e.g.  report ext:pdf   *.rs   size:>100mb   dm:today   folder:src"
        / "搜索所有内容…   例如  report ext:pdf   *.rs   size:>100mb   dm:today   folder:src",

    // ── Status bar ──
    objects: "{count} object|{count} objects" / "{count} 个对象",
    of_objects: "{count} of {total} object|{count} of {total} objects" / "{count} / 共 {total} 个对象",
    fast_indexing: "⚡ Fast NTFS indexing" / "⚡ 快速 NTFS 索引",
    fast_indexing_tip: "Starts a small helper with administrator rights (one UAC prompt) that reads the NTFS master file table: indexing takes seconds instead of minutes. Anything itself keeps running without them."
        / "启动一个具有管理员权限的小型辅助进程（一次 UAC 提示）直接读取 NTFS 主文件表：索引只需几秒而不是几分钟。Anything 本身始终以普通权限运行。",
    still_saving: "Still saving…" / "仍在保存…",
    copied_path: "Copied full path" / "已复制完整路径",
    copied_name: "Copied name" / "已复制名称",
    failed: "Failed: {error}" / "失败：{error}",
    reindexing: "Re-indexing all drives…" / "正在重新索引所有驱动器…",
    starting_helper: "Starting the NTFS helper…" / "正在启动 NTFS 辅助进程…",
    could_not_start_helper: "Could not start the NTFS helper: {error}" / "无法启动 NTFS 辅助进程：{error}",
    fast_indexing_on: "Fast NTFS indexing is on: re-indexing NTFS drives…" / "已开启快速 NTFS 索引：正在重新索引 NTFS 驱动器…",
    fast_indexing_unavailable: "Fast NTFS indexing is not available: {error}" / "快速 NTFS 索引不可用：{error}",
    saving: "Saving…" / "正在保存…",
    save_failed: "Save failed: {error}" / "保存失败：{error}",
    save_thread_stopped: "Save failed: the save thread stopped" / "保存失败：保存线程已停止",
    saved_file: "Saved {name}" / "已保存 {name}",
    not_saved: "Not saved. {reason}{choose}" / "未保存。{reason}{choose}",
    choose_overwrite_reload: " Choose Overwrite or Reload." / "请选择“覆盖”或“从磁盘重新加载”。",
    reading_whole_file: "Reading the whole file for editing…" / "正在读取整个文件以便编辑…",
    quick_search_stopped: "Quick search stopped unexpectedly. Turn it off and on to restart it."
        / "快捷搜索意外停止。关闭再打开即可重新启动。",
    quick_search_unavailable: "Quick search is not available: {error}" / "快捷搜索不可用：{error}",

    // ── Drive chips ──
    drive_waiting: "Waiting" / "等待中",
    drive_reading_mft: "Reading the NTFS master file table" / "正在读取 NTFS 主文件表",
    drive_scanning_admin: "Scanning folders (run as administrator for much faster indexing)"
        / "正在扫描文件夹（以管理员身份运行可大幅加快索引）",
    drive_scanning: "Scanning folders" / "正在扫描文件夹",
    drive_entries: "{count} entry|{count} entries" / "{count} 项|{count} 项",
    drive_indexed: "indexed {ago}" / "索引于 {ago}",
    drive_build_time: "in {seconds} s" / "耗时 {seconds} 秒",
    drive_refreshing: "refreshing now" / "正在刷新",
    drive_skipped: "{count} item could not be read and is missing|{count} items could not be read and are missing"
        / "{count} 项无法读取，已缺失",
    drive_not_followed: "{count} folder was not entered (links, mounted drives, system folders, repeated paths)|{count} folders were not entered (links, mounted drives, system folders, repeated paths)"
        / "{count} 个文件夹未进入（链接、挂载的驱动器、系统文件夹、重复路径）",
    drive_cache_error: "The index could not be cached: {error}" / "索引无法写入缓存：{error}",
    index_failed: "Indexing failed: {error}" / "索引失败：{error}",
    ago_just_now: "just now" / "刚刚",
    ago_minutes: "{count} min ago" / "{count} 分钟前",
    ago_hours: "{count} h ago" / "{count} 小时前",
    ago_days: "{count} day ago|{count} days ago" / "{count} 天前|{count} 天前",

    // ── Results ──
    no_results: "No results" / "没有结果",
    searching: "Searching…" / "正在搜索…",
    indexing_drives: "Indexing drives…" / "正在索引驱动器…",
    no_drives_indexed: "No drives indexed. Check File > Settings." / "没有已索引的驱动器，请检查“文件 > 设置”。",
    col_name: "Name" / "名称",
    col_path: "Path" / "路径",
    col_size: "Size" / "大小",
    col_modified: "Date Modified" / "修改日期",

    // ── Row actions ──
    open: "Open" / "打开",
    show_in_folder: "Show in folder" / "在文件夹中显示",
    edit_inline: "Edit in preview pane" / "在预览窗格中编辑",
    edit_external: "Open in external editor" / "用外部编辑器打开",
    copy_path: "Copy full path" / "复制完整路径",
    copy_name: "Copy name" / "复制名称",
    properties: "Properties" / "属性",

    // ── Preview pane ──
    select_to_preview: "Select a result to preview it here." / "选择一个结果即可在此预览。",
    indexed_by: "{size} · {date} · indexed by {source}" / "{size} · {date} · 索引方式：{source}",
    encoding: "encoding: {encoding}" / "编码：{encoding}",
    file_version: "file version" / "文件版本",
    product_version: "product version" / "产品版本",
    source_mft: "NTFS MFT" / "NTFS 主文件表",
    source_walk: "folder scan" / "文件夹扫描",
    edit: "✏ Edit" / "✏ 编辑",
    cannot_edit_inline: "Cannot edit inline: {reason}" / "无法在预览窗格中编辑：{reason}",
    only_text_editable: "Only text files can be edited inline" / "只有文本文件可以在预览窗格中编辑",
    save_race: "another item was opened while saving" / "保存过程中打开了另一个项目",
    image_too_large: "larger than {limit}" / "超过 {limit}",
    decoder_failed: "the image decoder failed on this file" / "图片解码器无法处理该文件",
    whole_file_not_read: "The whole file has not been read for editing yet" / "整份文件尚未读取完成，暂时无法编辑",
    edit_hint: "Edit this file here (F4)" / "在此编辑该文件（F4）",
    external_editor: "External editor" / "外部编辑器",
    save: "💾 Save" / "💾 保存",
    discard_changes: "Discard changes" / "放弃修改",
    done: "Done" / "完成",
    modified: "⏺ modified" / "⏺ 已修改",
    mixed_newlines: "This file mixes CRLF and LF line endings. Saving uses {style} for every line."
        / "该文件混用了 CRLF 与 LF 换行，保存时所有行统一使用 {style}。",
    overwrite: "Overwrite" / "覆盖",
    reload_from_disk: "Reload from disk" / "从磁盘重新加载",
    loading_preview: "Loading preview…" / "正在加载预览…",
    showing_beginning: "Showing the beginning of the file." / "仅显示文件开头部分。",
    binary_file: "Binary file" / "二进制文件",
    directory_items: "{count} item|{count} items" / "{count} 项|{count} 项",
    directory_more: "… {count} more" / "… 还有 {count} 项",
    reason_not_readable: "file not readable" / "文件无法读取",
    reason_not_local: "not available locally" / "本地不可用",
    reason_image: "image" / "图片",
    reason_binary: "binary file" / "二进制文件",
    reason_too_large: "larger than {limit}; use the external editor (Ctrl+E)" / "超过 {limit}，请用外部编辑器（Ctrl+E）",
    reason_not_utf8: "the editor writes UTF-8, and this file is in another encoding" / "编辑器按 UTF-8 保存，而这个文件是别的编码",
    cannot_read_file: "Cannot read file: {error}" / "无法读取文件：{error}",
    cannot_read_folder: "Cannot read folder: {error}" / "无法读取文件夹：{error}",
    cannot_show_image: "Cannot show image: {error}" / "无法显示图片：{error}",
    preview_cancelled: "Preview cancelled" / "预览已取消",
    not_regular_file: "not a regular file" / "不是普通文件",
    cloud_placeholder: "Not fully available on this device. Preview skipped to avoid a cloud download. Download it in your sync app, then select another result and return."
        / "该文件在本设备上并非完整可用。为避免触发云端下载，已跳过预览。请在同步应用中下载完成后，重新选择其他结果再回来。",

    // ── Conflict and save errors ──
    conflict_changed: "This file was changed on disk since you opened it. Overwrite replaces those changes."
        / "打开之后该文件在磁盘上被修改过，覆盖会替换掉这些修改。",
    conflict_replaced: "A different file has replaced this one on disk since you opened it. Overwrite writes into that file."
        / "打开之后该文件已在磁盘上被另一个文件替换，覆盖会写入那个文件。",
    conflict_deleted: "This file was deleted on disk since you opened it. Overwrite creates it again."
        / "打开之后该文件已从磁盘上删除，覆盖会重新创建它。",

    // ── Modals ──
    unsaved_title: "Unsaved changes" / "有未保存的修改",
    unsaved_question: "Save your changes to {name}?" / "要保存对 {name} 的修改吗？",
    dont_save: "Don't save" / "不保存",
    cancel: "Cancel" / "取消",
    editor_admin_title: "Run the editor as administrator?" / "要以管理员身份运行编辑器吗？",
    editor_admin_body: "Anything is running as administrator, so the external editor would too."
        / "Anything 正以管理员身份运行，外部编辑器也会以同样的身份运行。",
    program: "Program: {path}" / "程序：{path}",
    run_as_admin: "Run as administrator" / "以管理员身份运行",
    close_notice_title: "Anything keeps running" / "Anything 会继续运行",
    close_notice_body: "Closing the window keeps Anything in the notification area, so {hotkey} can open quick search from anywhere."
        / "关闭窗口后 Anything 会留在通知区域，因此在任何地方按 {hotkey} 都能打开快捷搜索。",
    close_notice_error: "{error}. Choose another hotkey in File > Settings."
        / "{error}。请在“文件 > 设置”中更换热键。",
    close_notice_how_to_quit: "To quit, use File > Exit or right-click the icon. To close normally instead, turn off quick search in File > Settings."
        / "退出请使用“文件 > 退出”或右键单击托盘图标；若希望关闭窗口就退出，请在“文件 > 设置”中关闭快捷搜索。",
    keep_running: "Keep running" / "继续运行",
    exit_now: "Exit now" / "立即退出",

    // ── Settings ──
    settings: "Settings" / "设置",
    language: "Language" / "语言",
    language_note: "Applies to this window and the quick search bar." / "应用于主窗口和快捷搜索栏。",
    font_missing: "No Chinese font was found in the system, so Chinese text may show as boxes. Installing one (Microsoft YaHei, SimHei or Noto Sans CJK) fixes it."
        / "系统中没有找到中文字体，中文可能显示为方框。安装任意中文字体（微软雅黑、黑体或思源黑体）即可解决。",
    external_editor_section: "External editor" / "外部编辑器",
    editor_help: "Command used by “External editor” and Ctrl+E. The file path is appended."
        / "“外部编辑器”与 Ctrl+E 使用的命令，文件路径会追加在其后。",
    drives: "Drives" / "驱动器",
    index: "Index" / "索引",
    max_age: "Re-index on startup when older than" / "启动时索引超过此时长就重新索引",
    minutes: " min" / " 分钟",
    cache_path: "Cache: {path}" / "缓存：{path}",
    delete_cached_indexes: "Delete cached indexes" / "删除索引缓存",
    index_root_help: "Index location — one directory per drive, read on every search" / "索引位置——每个盘一个目录，每次搜索都会读取",
    index_root_auto: "the drive with the most free space" / "剩余空间最大的盘",
    index_root_recommend: "Use the emptiest drive" / "用空间最多的盘",
    index_root_move: "Move it here" / "迁移到这里",
    index_root_move_help: "Copies the index directories to the new location and deletes the old ones. Takes effect the next time a drive is indexed." / "把索引目录复制到新位置并删除旧的。下次索引某个盘时生效。",
    index_root_now: "Now: {path}" / "当前：{path}",
    index_moving: "Moving the index to {path}…" / "正在把索引迁移到 {path}…",
    cache_deleted: "Deleted cached indexes; they are rebuilt on the next re-index" / "索引缓存已删除，下次重新索引时会重建",
    cache_delete_failed: "Could not delete cache: {error}" / "无法删除缓存：{error}",
    quick_search_section: "Quick search" / "快捷搜索",
    quick_search_checkbox: "Search from anywhere with a hotkey" / "用热键在任何地方搜索",
    quick_search_help: "Closing the window then keeps Anything running in the notification area; use Exit to quit."
        / "此时关闭窗口只会让 Anything 留在通知区域；要退出请使用“退出”。",
    hotkey: "Hotkey" / "热键",

    // ── Hotkey errors ──
    hotkey_unknown_key: "Unknown key “{key}”" / "无法识别的按键“{key}”",
    hotkey_more_than_one_key: "“{text}” names more than one key" / "“{text}” 指定了不止一个按键",
    hotkey_no_key: "“{text}” does not name a key" / "“{text}” 没有指定按键",
    hotkey_needs_modifier: "Add Ctrl, Alt or Win (only F1–F24 work without one)" / "请加上 Ctrl、Alt 或 Win（只有 F1–F24 可以不带修饰键）",
    hotkey_unavailable: "{hotkey} is not available: {error}" / "{hotkey} 不可用：{error}",
    win32_alias_refused: "the name ends in a dot or space or is a device name, so Windows would open a different item"
        / "该名称以点或空格结尾，或者是设备名，Windows 会打开另一个项目",

    // ── Tray menu ──
    tray_open: "Open Anything" / "打开 Anything",
    tray_search: "Quick search" / "快捷搜索",
    tray_exit: "Exit" / "退出",

    // ── Quick search bar ──
    bar_hint: "Search files, folders and programs…" / "搜索文件、文件夹和程序…",
    bar_footer: "{count} result   ·   Enter open   ·   Ctrl+Enter show in folder   ·   Shift+Enter all results|{count} results   ·   Enter open   ·   Ctrl+Enter show in folder   ·   Shift+Enter all results"
        / "{count} 个结果   ·   Enter 打开   ·   Ctrl+Enter 在文件夹中显示   ·   Shift+Enter 全部结果|{count} 个结果   ·   Enter 打开   ·   Ctrl+Enter 在文件夹中显示   ·   Shift+Enter 全部结果",

    // ── Help window ──
    help_title: "Search syntax & shortcuts" / "搜索语法与快捷键",
    help_search: "Search" / "搜索",
    help_keyboard: "Keyboard" / "键盘",
    help_bar: "Quick search bar" / "快捷搜索栏",
    help_bar_intro: "{hotkey} opens it from anywhere (File > Settings to change or turn off)."
        / "在任何地方按 {hotkey} 打开（在“文件 > 设置”中可以更改或关闭）。",
    help_and: "names containing foo and bar" / "名称同时包含 foo 和 bar",
    help_phrase: "names containing the exact text foo bar" / "名称包含完整的文本 foo bar",
    help_negation: "names not containing foo" / "名称不包含 foo",
    help_or: "names containing foo or bar" / "名称包含 foo 或 bar",
    help_wildcards: "wildcards, matched against the whole name" / "通配符，与整个名称匹配",
    help_path_term: "a term with \\ or / matches the full path" / "带 \\ 或 / 的词与完整路径匹配",
    help_ext: "file extension" / "文件扩展名",
    help_kind: "only files / only folders (folder:src works too)" / "只看文件 / 只看文件夹（folder:src 同样可用）",
    help_size: "size; also >=, <, <=, 1mb..10mb, empty" / "大小；还支持 >=、<、<=、1mb..10mb、empty",
    help_dm: "modified: today, yesterday, 24h, 7d, 2w, 1y" / "修改时间：today、yesterday、24h、7d、2w、1y",
    help_dm_date: "modified that day; also >date, <date, a..b" / "该日修改；还支持 >日期、<日期、a..b",
    help_regex: "regular expression on the name" / "对名称使用正则表达式",
    help_path: "match this term against the full path" / "用该词与完整路径匹配",
    help_key_move: "move the selection" / "移动选择",
    help_key_open: "open" / "打开",
    help_key_reveal: "show in folder" / "在文件夹中显示",
    help_key_properties: "properties" / "属性",
    help_key_edit_inline: "edit in the preview pane" / "在预览窗格中编辑",
    help_key_save: "save the file being edited" / "保存正在编辑的文件",
    help_key_edit_external: "open in the external editor" / "用外部编辑器打开",
    help_key_copy_path: "copy full path" / "复制完整路径",
    help_key_focus: "focus the search box / clear it" / "聚焦搜索框 / 清空搜索框",
    help_key_tab: "switch between the search box and the results" / "在搜索框与结果之间切换",
    help_key_preview: "toggle the preview pane" / "开关预览窗格",
    help_key_reindex: "re-index all drives" / "重新索引所有驱动器",
    help_bar_all: "show all results in this window" / "在主窗口中显示全部结果",
    help_bar_close: "close the bar" / "关闭快捷搜索栏",
}

/// Puts `args` into the `{name}` placeholders of `template`. A name with no argument is left as it
/// is written, which the tests below catch rather than the interface showing `{error}`.
pub fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let name = &after[..close];
        match args.iter().find(|(key, _)| *key == name) {
            Some((_, value)) => out.push_str(value),
            None => {
                out.push('{');
                out.push_str(name);
                out.push('}');
            }
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// The form of a `one|other` template for `n`: English needs both, a language without a plural
/// gives the same text for either.
pub fn plural(template: &str, n: usize) -> &str {
    match template.split_once('|') {
        Some((one, _)) if n == 1 => one,
        Some((_, other)) => other,
        None => template,
    }
}

/// Font files with Chinese glyphs, best first: Microsoft YaHei is on every Windows, the rest are
/// there when it is not, and the CJK fonts common on macOS and Linux.
#[cfg(windows)]
const CJK_FONTS: &[&str] = &[
    "msyh.ttc",
    "msyh.ttf",
    "msyhl.ttc",
    "simhei.ttf",
    "Deng.ttf",
    "simsun.ttc",
];

#[cfg(target_os = "macos")]
const CJK_FONTS: &[&str] = &[
    "/System/Library/Fonts/PingFang.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/Library/Fonts/Arial Unicode.ttf",
];

#[cfg(all(not(windows), not(target_os = "macos")))]
const CJK_FONTS: &[&str] = &[
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
    "/usr/share/fonts/truetype/arphic/uming.ttc",
];

/// The interface font the desktop itself uses, best first. Anything drawn with it matches the
/// window chrome around it; the bundled font stays behind it for a machine without one.
#[cfg(windows)]
const UI_FONTS: &[&str] = &["segoeui.ttf", "SegUIVar.ttf", "tahoma.ttf", "arial.ttf"];

#[cfg(target_os = "macos")]
const UI_FONTS: &[&str] = &[
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/Helvetica.ttc",
    "/Library/Fonts/Arial.ttf",
];

#[cfg(all(not(windows), not(target_os = "macos")))]
const UI_FONTS: &[&str] = &[
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
];

/// The monospaced font for sizes, dates and code, best first.
#[cfg(windows)]
const MONO_FONTS: &[&str] = &["consola.ttf", "CascadiaMono.ttf", "lucon.ttf"];

#[cfg(target_os = "macos")]
const MONO_FONTS: &[&str] = &[
    "/System/Library/Fonts/SFNSMono.ttf",
    "/System/Library/Fonts/Menlo.ttc",
    "/System/Library/Fonts/Monaco.ttf",
];

#[cfg(all(not(windows), not(target_os = "macos")))]
const MONO_FONTS: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
];

/// Installs the fonts the interface is drawn with: the desktop's own UI and monospaced faces, and
/// a font with CJK glyphs. Returns whether Chinese text has its glyphs; `false` means no such font
/// was found, and Settings says so.
///
/// The CJK font is loaded whatever the interface language is: the results are the *user's* file
/// names, and a Chinese name in an English window has to draw like any other.
pub fn install_fonts(ctx: &egui::Context, lang: Lang) -> bool {
    let mut fonts = egui::FontDefinitions::default();
    // `every_face`: a `.ttc` holds several faces, and the second one is usually the UI cut of the
    // family (Microsoft YaHei UI, which is drawn for small sizes, next to Microsoft YaHei). Both
    // are registered so the UI cut is used where the file has it and the plain one fills in
    // everywhere else.
    let mut load = |family: egui::FontFamily, candidates: &[String], every_face: bool, front: bool| -> Option<String> {
        let (path, bytes) = candidates.iter().find_map(|path| std::fs::read(path).ok().map(|b| (path.clone(), b)))?;
        let faces: Vec<u32> = match every_face && path.to_ascii_lowercase().ends_with(".ttc") {
            true => vec![1, 0],
            false => vec![0],
        };
        let mut first = None;
        for index in faces {
            let name = format!("{path}#{index}");
            let data = egui::FontData::from_blob(std::sync::Arc::new(bytes.clone()), index);
            fonts.font_data.insert(name.clone(), std::sync::Arc::new(data));
            let order = fonts.families.entry(family.clone()).or_default();
            if front {
                order.insert(0, name.clone());
            } else {
                order.push(name.clone());
            }
            first.get_or_insert(name);
        }
        first
    };
    load(egui::FontFamily::Proportional, &font_paths(UI_FONTS), true, true);
    load(egui::FontFamily::Monospace, &font_paths(MONO_FONTS), true, true);
    // Behind the built-in fonts, so Latin text keeps its shape and Chinese finds a glyph here.
    let cjk = load(egui::FontFamily::Proportional, &font_paths(CJK_FONTS), true, false);
    if cjk.is_some() {
        load(egui::FontFamily::Monospace, &font_paths(CJK_FONTS), true, false);
    }
    ctx.set_fonts(fonts);
    cjk.is_some() || !lang.needs_cjk()
}

/// The font files of `names` that this machine could have: the system font directory holds the
/// bare file names, and the others are absolute paths.
fn font_paths(names: &[&str]) -> Vec<String> {
    let dir = font_dir();
    names
        .iter()
        .map(|name| {
            if name.contains('/') {
                name.to_string()
            } else {
                format!("{dir}/{name}")
            }
        })
        .collect()
}

#[cfg(windows)]
fn font_dir() -> String {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:/Windows".into());
    format!("{}/Fonts", windir.replace('\\', "/"))
}

#[cfg(not(windows))]
fn font_dir() -> String {
    "/usr/share/fonts".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A language with a field the others do not fill in does not compile; a `{placeholder}` one
    /// of them spells differently would show `{error}` to the user. A language without plural
    /// forms may write one form where English writes two, and its form then has to fit both.
    #[test]
    fn every_placeholder_is_in_every_language() {
        for (field, en, zh) in ALL_TEXT {
            let en_halves: Vec<&str> = en.split('|').collect();
            let zh_halves: Vec<&str> = zh.split('|').collect();
            assert!(
                zh_halves.len() == en_halves.len() || zh_halves.len() == 1,
                "{field}: a language has plural forms the other cannot fill in"
            );
            for (i, a) in en_halves.iter().enumerate() {
                let b = zh_halves.get(i).or_else(|| zh_halves.last()).expect("every text has a half");
                assert_eq!(placeholders(a), placeholders(b), "{field}: placeholders differ between the languages");
            }
        }
    }

    #[test]
    fn no_text_is_empty() {
        for (field, en, zh) in ALL_TEXT {
            for text in [en, zh] {
                for half in text.split('|') {
                    assert!(!half.trim().is_empty(), "{field} has no text");
                }
            }
        }
    }

    #[test]
    fn a_language_complains_only_about_its_own_numbers() {
        assert_eq!(plural("{count} object|{count} objects", 1), "{count} object");
        assert_eq!(plural("{count} object|{count} objects", 0), "{count} objects");
        assert_eq!(plural("{count} object|{count} objects", 2), "{count} objects");
        // A language without a plural form still has text.
        assert_eq!(plural("{count} 项", 1), "{count} 项");
    }

    #[test]
    fn fill_puts_in_what_it_is_given() {
        assert_eq!(fill("Saved {name}", &[("name", "notes.txt")]), "Saved notes.txt");
        assert_eq!(fill("{count} of {total} objects", &[("count", "3"), ("total", "9")]), "3 of 9 objects");
        assert_eq!(fill("no placeholders", &[]), "no placeholders");
        // Unknown names stay visible instead of vanishing silently.
        assert_eq!(fill("Saved {name}", &[]), "Saved {name}");
        assert_eq!(fill("a {b", &[]), "a {b");
    }

    #[test]
    fn tags_and_names_come_back_from_what_they_are_written_as() {
        assert_eq!(Lang::ALL.map(|lang| Lang::parse(lang.tag())), Lang::ALL.map(Some));
        assert_eq!(Lang::parse("zh-CN"), Some(Lang::ZhHans));
        assert_eq!(Lang::parse("zh-Hans-CN"), Some(Lang::ZhHans));
        assert_eq!(Lang::parse("zh_TW"), Some(Lang::ZhHans));
        assert_eq!(Lang::parse("en-US"), Some(Lang::En));
        assert_eq!(Lang::parse(" LANG=de_DE.UTF-8 "), None);
        assert_eq!(Lang::parse(""), None);
        // Every language is listed once, in the order Settings shows them.
        assert_eq!(Lang::ALL.len(), 2);
        assert_ne!(Lang::En.endonym(), Lang::ZhHans.endonym());
    }

    #[test]
    fn chinese_is_the_language_that_needs_extra_glyphs() {
        assert!(Lang::ZhHans.needs_cjk());
        assert!(!Lang::En.needs_cjk());
        // The tables are the ones the languages name, not one table for both.
        assert_ne!(Lang::En.strings().menu_file, Lang::ZhHans.strings().menu_file);
    }

    /// The placeholders of one template, sorted, so that `{a}{b}` and `{b}{a}` compare equal.
    fn placeholders(text: &str) -> Vec<String> {
        let mut names: Vec<String> = text
            .match_indices('{')
            .filter_map(|(at, _)| text[at + 1..].find('}').map(|end| text[at + 1..at + 1 + end].to_owned()))
            .collect();
        names.sort();
        names
    }
}