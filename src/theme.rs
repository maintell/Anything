//! The look of the interface: one palette per theme, the type scale, the spacing and the few
//! shapes worth drawing rather than typing.
//!
//! Every colour the window shows comes from here, so the light and the dark theme stay the same
//! design instead of drifting apart, and no widget writes a bare `Color32::from_rgb`.
//!
//! The palette follows Fluent (the system's own apps): a near-neutral window, surfaces layered on
//! top of it with low-alpha fills rather than boxes, hairlines at 7-14% and a single accent that
//! marks what is selected rather than colouring the window. The accent is Anything's orange.

use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Margin, Rect, Response, RichText, Shadow, Stroke, StrokeKind,
    TextStyle, Ui, Vec2,
};

/// A theme's colours. Light and dark are separate instances of the same roles, so a widget asks
/// for a role and gets the right colour in either theme.
pub struct Palette {
    /// Which of the two themes this is, for the few decisions that are not a colour.
    pub dark: bool,
    /// The window behind everything.
    pub bg: Color32,
    /// A panel or a list laid on the window (the search field, the preview text, a row).
    pub surface: Color32,
    /// Opaque surface for things that float over other windows (menus, dialogs).
    pub surface_strong: Color32,
    /// Primary text.
    pub ink: Color32,
    /// Secondary text: paths, sizes, dates.
    pub ink2: Color32,
    /// Tertiary text: hints, headers, what is not there.
    pub ink3: Color32,
    pub hover: Color32,
    pub press: Color32,
    /// A hairline.
    pub stroke: Color32,
    /// A hairline that has to be seen: the edge of the search field, a hovered control.
    pub stroke_strong: Color32,
    pub accent: Color32,
    pub on_accent: Color32,
    /// The accent at low alpha: the fill of a selected row or an active toggle.
    pub accent_soft: Color32,
    pub good: Color32,
    pub warn: Color32,
    pub bad: Color32,
}

impl Palette {
    pub fn light() -> Self {
        Self {
            dark: false,
            bg: Color32::from_rgb(0xF3, 0xF4, 0xF6),
            surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            surface_strong: Color32::from_rgb(0xFC, 0xFC, 0xFD),
            ink: Color32::from_rgb(0x1B, 0x1C, 0x22),
            ink2: Color32::from_rgb(0x5B, 0x5F, 0x6D),
            ink3: Color32::from_rgb(0x8A, 0x8E, 0x9C),
            hover: Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x08),
            press: Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x12),
            stroke: Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x14),
            stroke_strong: Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x26),
            accent: Color32::from_rgb(0xC2, 0x41, 0x0C),
            on_accent: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            accent_soft: Color32::from_rgba_unmultiplied(0xC2, 0x41, 0x0C, 0x1E),
            good: Color32::from_rgb(0x1F, 0x8A, 0x4C),
            warn: Color32::from_rgb(0xA1, 0x5C, 0x00),
            bad: Color32::from_rgb(0xC4, 0x2B, 0x1C),
        }
    }

    pub fn dark() -> Self {
        Self {
            dark: true,
            bg: Color32::from_rgb(0x1B, 0x1C, 0x1F),
            surface: Color32::from_rgb(0x23, 0x24, 0x28),
            surface_strong: Color32::from_rgb(0x28, 0x29, 0x2E),
            ink: Color32::from_rgb(0xF1, 0xF2, 0xF6),
            ink2: Color32::from_rgb(0xA9, 0xAD, 0xBB),
            ink3: Color32::from_rgb(0x74, 0x78, 0x87),
            hover: Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 0x0C),
            press: Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 0x18),
            stroke: Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 0x12),
            stroke_strong: Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 0x26),
            accent: Color32::from_rgb(0xFF, 0x8A, 0x4C),
            on_accent: Color32::from_rgb(0x2A, 0x14, 0x05),
            accent_soft: Color32::from_rgba_unmultiplied(0xFF, 0x8A, 0x4C, 0x26),
            good: Color32::from_rgb(0x4F, 0xD1, 0x8B),
            warn: Color32::from_rgb(0xF4, 0xB4, 0x46),
            bad: Color32::from_rgb(0xFF, 0x6A, 0x5C),
        }
    }

    pub fn of(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }

    /// The palette the widget `ui` is drawn with.
    pub fn of_ui(ui: &Ui) -> Self {
        Self::of(ui.visuals().dark_mode)
    }
}

/// Body text, and the sizes derived from it. At 1x, a 15 px stem is two pixels wide with one of
/// anti-aliasing either side, where 14 px gives an uneven one-or-two: the extra pixel is what makes
/// the text stop looking chipped.
pub const BODY: f32 = 15.0;
pub const SMALL: f32 = 13.0;
pub const HEADING: f32 = 17.0;
pub const MONO: f32 = 13.0;
/// A table row: the text plus the padding a pointer needs, and no more — a file list is read in
/// columns of many rows, so every spare pixel per row costs one row of results.
pub const ROW_HEIGHT: f32 = 26.0;
/// The height of the header above the results.
pub const HEADER_HEIGHT: f32 = 28.0;
/// The search field, the one place the window asks for input.
pub const SEARCH_HEIGHT: f32 = 40.0;

/// The height of one control in the status bar: the drive pills and the text beside them. Sharing
/// it is what keeps the row on one line instead of the pills sitting a pixel proud of the text.
pub const CHIP_HEIGHT: f32 = 22.0;

/// Installs the palette, the type scale and the spacing for both themes. Editing the system's
/// light or dark mode takes effect on the next frame, since both are set here.
pub fn apply(ctx: &egui::Context) {
    // The window is light on a light Windows and dark on a dark one, and switches with it. Said
    // here rather than left to the default: a preference saved by an older run would otherwise
    // pin the window to one theme.
    ctx.set_theme(egui::ThemePreference::System);
    for (theme, dark) in [(egui::Theme::Light, false), (egui::Theme::Dark, true)] {
        ctx.set_visuals_of(theme, visuals(dark));
    }
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.spacing.button_padding = Vec2::new(9.0, 4.0);
        style.spacing.menu_margin = Margin::symmetric(6, 6);
        style.spacing.menu_spacing = 6.0;
        style.spacing.window_margin = Margin::same(16);
        style.spacing.indent = 16.0;
        style.spacing.interact_size.y = 26.0;
        style.spacing.tooltip_width = 420.0;
        // Only what changes state is animated, and briefly: rows must not lag behind the pointer.
        style.animation_time = 0.12;
        style.text_styles = [
            (TextStyle::Heading, FontId::new(HEADING, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(BODY, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(BODY, FontFamily::Proportional)),
            (TextStyle::Small, FontId::new(SMALL, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(MONO, FontFamily::Monospace)),
        ]
        .into();
    });
}

/// One theme's visuals: the palette and the shapes every widget shares.
pub fn visuals(dark: bool) -> egui::Visuals {
    let palette = Palette::of(dark);
    let mut visuals = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    dress(&mut visuals, &palette);
    visuals
}

/// Gives `visuals` the palette and the shapes the whole window shares.
fn dress(v: &mut egui::Visuals, p: &Palette) {
    v.panel_fill = p.bg;
    v.window_fill = p.surface_strong;
    v.extreme_bg_color = p.surface;
    v.text_edit_bg_color = Some(p.surface);
    v.code_bg_color = p.surface;
    // Rows are told apart by the pointer, not by zebra stripes.
    v.faint_bg_color = Color32::TRANSPARENT;
    v.striped = false;

    v.window_stroke = Stroke::new(1.0, p.stroke_strong);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_shadow = Shadow {
        offset: [0, 14],
        blur: 36,
        spread: 0,
        color: Color32::from_black_alpha(if v.dark_mode { 120 } else { 48 }),
    };
    v.popup_shadow = Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_black_alpha(if v.dark_mode { 110 } else { 36 }),
    };

    v.selection = egui::style::Selection { bg_fill: p.accent_soft, stroke: Stroke::new(1.0, p.accent) };
    // Each glyph lands on a whole pixel: sub-pixel bins smooth the spacing between letters, but at
    // 1x they blur every stem, and a file list is read glyph by glyph.
    v.text_options.subpixel_binning = false;
    v.hyperlink_color = p.accent;
    v.warn_fg_color = p.warn;
    v.error_fg_color = p.bad;
    v.weak_text_color = Some(p.ink3);
    v.text_cursor.stroke = Stroke::new(1.6, p.accent);
    v.interact_cursor = Some(egui::CursorIcon::PointingHand);

    // A control is a hairline and a fill; the fill alone would make the window a grid of boxes.
    let widget = |bg_fill: Color32, bg_stroke: Stroke, fg: Color32, expansion: f32| egui::style::WidgetVisuals {
        bg_fill,
        weak_bg_fill: bg_fill,
        bg_stroke,
        corner_radius: CornerRadius::same(6),
        fg_stroke: Stroke::new(1.0, fg),
        expansion,
    };
    v.widgets.noninteractive = egui::style::WidgetVisuals {
        bg_fill: p.bg,
        weak_bg_fill: Color32::TRANSPARENT,
        bg_stroke: Stroke::new(1.0, p.stroke),
        corner_radius: CornerRadius::same(6),
        fg_stroke: Stroke::new(1.0, p.ink),
        expansion: 0.0,
    };
    v.widgets.inactive = widget(p.surface, Stroke::new(1.0, p.stroke), p.ink, 0.0);
    v.widgets.hovered = widget(p.surface, Stroke::new(1.0, p.stroke_strong), p.ink, 0.0);
    v.widgets.active = widget(p.surface, Stroke::new(1.0, p.accent), p.ink, 0.0);
    v.widgets.open = widget(p.surface, Stroke::new(1.0, p.stroke_strong), p.ink, 0.0);
    v.widgets.hovered.bg_stroke.color = p.stroke_strong;
}

// ── Shapes drawn rather than typed ──
//
// The table used to lead every row with 🗀 and 🗋. A font glyph at 14 px is a guess at what the
// system will have, and the monochrome emoji font made them fuzzy at best and boxes at worst —
// so a file and a folder are drawn here, in the palette's colours, at whatever size is asked for.

/// A folder: a tab behind a body, tinted with the accent so that folders read at a glance.
pub fn folder_icon(painter: &egui::Painter, rect: Rect, p: &Palette) {
    let u = rect.width() / 16.0;
    let tint = blend(p.accent, p.surface, if p.dark { 0.30 } else { 0.18 });
    let tab = Rect::from_min_max(
        rect.min + Vec2::new(1.5 * u, 2.6 * u),
        rect.min + Vec2::new(8.5 * u, 6.0 * u),
    );
    let body = Rect::from_min_max(rect.min + Vec2::new(1.2 * u, 5.0 * u), rect.max - Vec2::new(0.6 * u, 1.2 * u));
    painter.rect_filled(tab, CornerRadius::same(1), tint);
    painter.rect_filled(body, CornerRadius::same(2), tint);
    painter.rect_stroke(body, CornerRadius::same(2), Stroke::new(1.2, p.accent), StrokeKind::Inside);
}

/// A file: a page whose top-right corner is folded.
pub fn file_icon(painter: &egui::Painter, rect: Rect, p: &Palette) {
    let u = rect.width() / 16.0;
    let page = Rect::from_min_max(rect.min + Vec2::new(2.8 * u, 1.2 * u), rect.max - Vec2::new(2.8 * u, 1.2 * u));
    let fold = 4.5 * u;
    let outline = vec![
        page.left_bottom(),
        page.left_top(),
        page.right_top() - Vec2::new(fold, 0.0),
        page.right_top() + Vec2::new(0.0, fold),
        page.right_bottom(),
    ];
    painter.add(egui::Shape::convex_polygon(outline, p.surface, Stroke::new(1.3, p.ink2)));
    // The fold itself, so the cut corner reads as paper rather than as a rounded box.
    painter.add(egui::Shape::convex_polygon(
        vec![
            page.right_top() - Vec2::new(fold, 0.0),
            page.right_top(),
            page.right_top() + Vec2::new(0.0, fold),
        ],
        p.ink3,
        Stroke::NONE,
    ));
}

/// The icon in a table cell or in the quick search bar, sized to `size` and vertically centred in
/// `rect`. Allocates nothing: the caller has already placed `rect`.
pub fn paint_icon(painter: &egui::Painter, rect: Rect, is_dir: bool, size: f32, p: &Palette) {
    let icon = Rect::from_center_size(rect.center(), Vec2::splat(size));
    if is_dir {
        folder_icon(painter, icon, p);
    } else {
        file_icon(painter, icon, p);
    }
}

/// A magnifier, the search field's leading mark.
pub fn search_icon(painter: &egui::Painter, center: egui::Pos2, size: f32, color: Color32) {
    let radius = size * 0.32;
    let ring_center = center - Vec2::splat(size * 0.08);
    painter.circle_stroke(ring_center, radius, Stroke::new(1.4, color));
    let from = ring_center + Vec2::splat(radius * 0.72);
    painter.line_segment([from, from + Vec2::splat(size * 0.3)], Stroke::new(1.4, color));
}

/// `over` laid on `under` at `amount` (0 = under, 1 = over), as an opaque colour: used for the
/// tints that have to be solid because they sit on a surface of their own.
pub fn blend(over: Color32, under: Color32, amount: f32) -> Color32 {
    let mix = |a: u8, b: u8| (a as f32 * amount + b as f32 * (1.0 - amount)).round() as u8;
    Color32::from_rgb(
        mix(over.r(), under.r()),
        mix(over.g(), under.g()),
        mix(over.b(), under.b()),
    )
}

// ── Small pieces the panels share ──

/// A text button that carries the window's one accent colour: what the user most likely wants
/// next in the place it appears.
pub fn primary_button(ui: &mut Ui, text: &str) -> Response {
    let p = Palette::of_ui(ui);
    let rich = RichText::new(text).color(p.on_accent).strong();
    let button = egui::Button::new(rich)
        .fill(p.accent)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(0.0, 26.0));
    let response = ui.add(button);
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// A text run in the status bar, centred in a [`CHIP_HEIGHT`] row so that it lines up with the
/// pills beside it whatever its own size.
pub fn line(ui: &mut Ui, text: RichText) -> Response {
    let galley = egui::WidgetText::RichText(std::sync::Arc::new(text)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Body,
    );
    let (rect, response) = ui.allocate_exact_size(Vec2::new(galley.size().x, CHIP_HEIGHT), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let color = ui.visuals().text_color();
        let pos = egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
        ui.painter().galley(pos, galley, color);
    }
    response
}

/// A quiet pill in the status bar: `text`, optionally led by a dot of `dot`, with a hairline
/// instead of a box.
pub fn chip(ui: &mut Ui, text: &str, dot: Option<Color32>) -> Response {
    let p = Palette::of_ui(ui);
    let font = FontId::new(SMALL, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, p.ink2);
    let dot_width = if dot.is_some() { 10.0 } else { 0.0 };
    let padding = 7.0;
    let width = galley.size().x + dot_width + padding * 2.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, CHIP_HEIGHT), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let fill = if response.hovered() { p.hover } else { Color32::TRANSPARENT };
        ui.painter().rect(
            rect,
            CornerRadius::same(CHIP_HEIGHT as u8 / 2),
            fill,
            Stroke::new(1.0, p.stroke),
            StrokeKind::Inside,
        );
        if let Some(color) = dot {
            let center = egui::pos2(rect.left() + padding + 2.5, rect.center().y);
            ui.painter().circle_filled(center, 3.0, color);
        }
        let text_pos = egui::pos2(rect.left() + padding + dot_width, rect.center().y - galley.size().y / 2.0);
        ui.painter().galley(text_pos, galley, p.ink2);
    }
    response
}

/// A vertical rule between two groups in a bar.
pub fn divider(ui: &mut Ui) {
    let p = Palette::of_ui(ui);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(1.0, 12.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect_filled(rect, CornerRadius::ZERO, p.stroke);
    }
}

/// The sort arrow: small, in the accent colour, and only where there is a sort.
pub fn sort_arrow(sort: bool, descending: bool) -> &'static str {
    match (sort, descending) {
        (true, false) => "↑",
        (true, true) => "↓",
        _ => "",
    }
}

/// Lays `add_contents` out inside `rect` without allocating anything else, so a widget can own a
/// rectangle that was painted for it.
pub fn inside<R>(ui: &mut Ui, rect: Rect, layout: egui::Layout, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
    add_contents(&mut child)
}