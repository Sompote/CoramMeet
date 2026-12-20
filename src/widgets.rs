//! Widgets in the Tellus design language (Tellus3D app/src/chrome.rs and icons.rs, and
//! docs/design-language.md), plus the meeting's own: call-toolbar buttons and video tiles.

use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, FontId, Margin, Pos2, Rect, Sense, Stroke, Vec2};

use crate::theme::{medium_font, Tokens, RADIUS_SM};

pub fn tokens(ui: &egui::Ui) -> Tokens {
    Tokens::get(ui.ctx())
}

// ---------------------------------------------------------------------------------------
// icons (Lucide, ISC licence: assets/icons/LICENSE-lucide.txt)

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Mic,
    MicOff,
    Video,
    VideoOff,
    Share,
    Users,
    Chat,
    Copy,
    Leave,
    Send,
    Sun,
    Moon,
    Bot,
}

const SVGS: &[(&str, &[u8])] = &[
    ("mic", include_bytes!("../assets/icons/mic.svg")),
    ("mic-off", include_bytes!("../assets/icons/mic-off.svg")),
    ("video", include_bytes!("../assets/icons/video.svg")),
    ("video-off", include_bytes!("../assets/icons/video-off.svg")),
    ("monitor-up", include_bytes!("../assets/icons/monitor-up.svg")),
    ("users", include_bytes!("../assets/icons/users.svg")),
    ("message-square", include_bytes!("../assets/icons/message-square.svg")),
    ("copy", include_bytes!("../assets/icons/copy.svg")),
    ("phone-off", include_bytes!("../assets/icons/phone-off.svg")),
    ("send", include_bytes!("../assets/icons/send.svg")),
    ("sun", include_bytes!("../assets/icons/sun.svg")),
    ("moon", include_bytes!("../assets/icons/moon.svg")),
    ("bot", include_bytes!("../assets/icons/bot.svg")),
];

impl Icon {
    fn svg(self) -> &'static str {
        match self {
            Icon::Mic => "mic",
            Icon::MicOff => "mic-off",
            Icon::Video => "video",
            Icon::VideoOff => "video-off",
            Icon::Share => "monitor-up",
            Icon::Users => "users",
            Icon::Chat => "message-square",
            Icon::Copy => "copy",
            Icon::Leave => "phone-off",
            Icon::Send => "send",
            Icon::Sun => "sun",
            Icon::Moon => "moon",
            Icon::Bot => "bot",
        }
    }
}

/// Registers the SVG loader and the icons (white strokes, tinted when painted), as Tellus does.
pub fn install_icons(ctx: &egui::Context) {
    egui_extras::install_image_loaders(ctx);
    for (name, bytes) in SVGS {
        let svg = String::from_utf8_lossy(bytes).replace("currentColor", "#ffffff").replace("stroke-width=\"2\"", "stroke-width=\"1.75\"");
        ctx.include_bytes(format!("bytes://icons/{name}.svg"), svg.into_bytes());
    }
}

pub fn paint_icon(ui: &egui::Ui, icon: Icon, rect: Rect, tint: Color32) {
    egui::Image::new(format!("bytes://icons/{}.svg", icon.svg())).fit_to_exact_size(rect.size()).tint(tint).paint_at(ui, rect);
}

/// Square toolbar button (Tellus `icons::button`): transparent, hover wash, accent when selected.
pub fn icon_button(ui: &mut egui::Ui, icon: Icon, tip: &str, selected: bool) -> egui::Response {
    let t = tokens(ui);
    let size = 30.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let (fill, stroke, tint) = if selected {
        (t.accent_soft, Stroke::new(1.0_f32, t.accent), t.accent_text)
    } else if resp.hovered() {
        (t.hover, Stroke::NONE, t.text)
    } else {
        (Color32::TRANSPARENT, Stroke::NONE, t.text_dim)
    };
    ui.painter().rect(rect, 6.0, fill, stroke, egui::StrokeKind::Inside);
    paint_icon(ui, icon, Rect::from_center_size(rect.center(), Vec2::splat(17.0)), tint);
    resp.on_hover_text(tip).on_hover_cursor(egui::CursorIcon::PointingHand)
}

// ---------------------------------------------------------------------------------------
// frames and small widgets (Tellus chrome.rs)

/// The menu / top bar.
pub fn dock_frame(ctx: &egui::Context) -> egui::Frame {
    let t = Tokens::get(ctx);
    egui::Frame::NONE.fill(t.dock).inner_margin(Margin::symmetric(12, 8)).stroke(Stroke::new(1.0_f32, t.separator))
}

pub fn panel_frame(ctx: &egui::Context, margin: i8) -> egui::Frame {
    egui::Frame::NONE.fill(Tokens::get(ctx).chrome).inner_margin(margin).stroke(Stroke::new(1.0_f32, Tokens::get(ctx).separator))
}

/// The card of a toolbar floating on a view.
pub fn float_frame(ctx: &egui::Context) -> egui::Frame {
    let t = Tokens::get(ctx);
    egui::Frame::NONE
        .fill(t.card)
        .stroke(Stroke::new(1.0_f32, t.field_border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(10, 6))
        .shadow(egui::Shadow { offset: [0, 6], blur: 20, spread: 0, color: Color32::from_black_alpha(if t.dark { 90 } else { 30 }) })
}

pub fn segmented_frame(ctx: &egui::Context) -> egui::Frame {
    let t = Tokens::get(ctx);
    egui::Frame::NONE.fill(t.field).stroke(Stroke::new(1.0_f32, t.separator)).corner_radius(CornerRadius::same(9)).inner_margin(3)
}

/// Tabs inside a panel as a segmented control (Tellus `segmented`, equal cells).
pub fn segmented(ui: &mut egui::Ui, labels: &[&str], current: &mut usize) {
    let t = tokens(ui);
    segmented_frame(ui.ctx()).show(ui, |ui| {
        let n = labels.len().max(1) as f32;
        let gap = 2.0;
        let w = (ui.available_width() - gap * (n - 1.0)).max(n) / n;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (i, l) in labels.iter().enumerate() {
                let (r, resp) = ui.allocate_exact_size(Vec2::new(w, 30.0), Sense::click());
                let on = *current == i;
                let fill = if on { t.accent_soft } else if resp.hovered() { t.hover } else { Color32::TRANSPARENT };
                ui.painter().rect_filled(r, CornerRadius::same(6), fill);
                ui.painter().text(r.center(), Align2::CENTER_CENTER, *l, if on { medium_font(13.0) } else { FontId::proportional(13.0) }, if on { t.text } else { t.text_dim });
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    *current = i;
                }
            }
        });
    });
}

/// A small rounded label in a colour, on a tint of itself.
pub fn chip(ui: &mut egui::Ui, text: &str, colour: Color32) -> egui::Response {
    let t = tokens(ui);
    let font = FontId::proportional(11.0);
    let w = ui.fonts(|f| f.layout_no_wrap(text.to_string(), font.clone(), colour).size().x) + 14.0;
    let (r, resp) = ui.allocate_exact_size(Vec2::new(w, 20.0), Sense::click());
    ui.painter().rect_filled(r, CornerRadius::same(10), colour.gamma_multiply(if t.dark { 0.18 } else { 0.14 }));
    ui.painter().text(r.center(), Align2::CENTER_CENTER, text, font, colour);
    resp
}

/// The primary action of a screen: white text on the accent.
pub fn primary_button(text: &str, fill: Color32) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(text.to_string()).color(Color32::WHITE).font(medium_font(13.0))).fill(fill).corner_radius(CornerRadius::same(7)).min_size(Vec2::new(0.0, 36.0))
}

/// A secondary (outlined) button.
pub fn secondary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(text.to_string()).font(medium_font(13.0))).corner_radius(CornerRadius::same(7)).min_size(Vec2::new(0.0, 36.0))
}

pub fn status_dot(ui: &mut egui::Ui, colour: Color32, text: impl Into<String>) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
        ui.painter().circle_filled(r.center(), 3.5, colour);
        ui.label(egui::RichText::new(text.into()).size(12.0));
    });
}

/// A monospace value on the field colour (status bar cells, the join code).
pub fn status_cell(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let t = tokens(ui);
    egui::Frame::NONE
        .fill(t.field)
        .stroke(Stroke::new(1.0_f32, t.separator))
        .corner_radius(RADIUS_SM)
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text.into()).font(FontId::monospace(11.5)).color(t.text_dim));
        })
        .response
}

/// Section label with a `?` that explains it (hover to read, click to pin).
pub fn section_help(ui: &mut egui::Ui, title: &str, help: &str) {
    let t = tokens(ui);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(egui::RichText::new(title).font(medium_font(13.0)).color(t.text));
        help_button(ui, title, help);
    });
}

pub fn help_button(ui: &mut egui::Ui, title: &str, help: &str) -> egui::Response {
    let t = tokens(ui);
    let id = ui.make_persistent_id(("help", title));
    let open = ui.memory(|m| m.is_popup_open(id));
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::click());
    let c = rect.center();
    let p = ui.painter();
    if open {
        p.circle_filled(c, 8.0, t.accent);
    } else {
        p.circle_stroke(c, 7.5, Stroke::new(1.0_f32, if resp.hovered() { t.text_dim } else { t.field_border }));
    }
    p.text(c, Align2::CENTER_CENTER, "?", medium_font(10.5), if open { Color32::WHITE } else { t.text_dim });
    let resp = if open {
        resp
    } else {
        resp.on_hover_ui(|ui| {
            ui.set_max_width(312.0);
            ui.label(help);
        })
    };
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(id));
    }
    egui::popup::popup_below_widget(ui, id, &resp, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
        ui.set_width(312.0);
        ui.label(egui::RichText::new(title).font(medium_font(13.0)));
        ui.add_space(2.0);
        ui.label(help);
    });
    resp.on_hover_cursor(egui::CursorIcon::Help)
}

pub fn hairline(ui: &mut egui::Ui) {
    let t = tokens(ui);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, t.separator);
}

/// A thin vertical divider between groups of a strip.
pub fn strip_divider(ui: &mut egui::Ui, height: f32) {
    let t = tokens(ui);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(17.0, height), Sense::hover());
    ui.painter().vline(rect.center().x, rect.shrink2(vec2(0.0, 8.0)).y_range(), Stroke::new(1.0_f32, t.field_border));
}

/// The amber problem box of the design language (banner colours of the warn token).
pub fn warn_box(ui: &mut egui::Ui, text: &str) {
    let t = tokens(ui);
    let (fill, edge, ink) = if t.dark {
        (Color32::from_rgb(0x2E, 0x28, 0x19), Color32::from_rgb(0x5C, 0x4A, 0x22), Color32::from_rgb(0xF0, 0xD4, 0x9A))
    } else {
        (Color32::from_rgb(0xFF, 0xF4, 0xDC), Color32::from_rgb(0xE8, 0xC9, 0x80), Color32::from_rgb(0x6B, 0x4E, 0x0E))
    };
    egui::Frame::NONE.fill(fill).stroke(Stroke::new(1.0_f32, edge)).corner_radius(8).inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(egui::RichText::new(text).color(ink));
    });
}

// ---------------------------------------------------------------------------------------
// meeting widgets

/// A call-toolbar button: icon over its label, 72 × 54. `alert` paints the icon in the danger
/// colour (mic muted, camera off), as Zoom marks a muted mic.
pub fn call_button(ui: &mut egui::Ui, icon: Icon, label: &str, alert: bool, active: bool, badge: usize) -> egui::Response {
    let t = tokens(ui);
    let (r, resp) = ui.allocate_exact_size(vec2(76.0, 54.0), Sense::click());
    let p = ui.painter();
    let fill = if active { t.accent_soft } else if resp.hovered() { t.hover } else { Color32::TRANSPARENT };
    p.rect_filled(r, 9.0, fill);
    let tint = if alert { t.error } else if active { t.accent_text } else { t.text };
    let ic = Rect::from_center_size(pos2(r.center().x, r.top() + 19.0), Vec2::splat(21.0));
    paint_icon(ui, icon, ic, tint);
    if badge > 0 {
        let c = pos2(ic.right() + 3.0, ic.top() + 1.0);
        ui.painter().circle_filled(c, 7.5, t.error);
        ui.painter().text(c, Align2::CENTER_CENTER, badge.min(99).to_string(), FontId::proportional(9.5), Color32::WHITE);
    }
    ui.painter().text(pos2(r.center().x, r.bottom() - 11.0), Align2::CENTER_CENTER, label, FontId::proportional(11.5), if alert { t.error } else { t.text_dim });
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// The red Leave / End button.
pub fn leave_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let t = tokens(ui);
    let font = medium_font(13.0);
    let tw = ui.fonts(|f| f.layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE).size().x);
    let (r, resp) = ui.allocate_exact_size(vec2(tw + 52.0, 40.0), Sense::click());
    let red = if t.dark { Color32::from_rgb(214, 64, 52) } else { Color32::from_rgb(194, 59, 46) };
    let p = ui.painter();
    p.rect_filled(r, 9.0, if resp.hovered() { red.gamma_multiply(1.15) } else { red });
    paint_icon(ui, Icon::Leave, Rect::from_center_size(pos2(r.left() + 22.0, r.center().y), Vec2::splat(17.0)), Color32::WHITE);
    ui.painter().text(pos2(r.left() + 38.0, r.center().y), Align2::LEFT_CENTER, label, font, Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A participant's colour (avatars, swatches), from their id.
pub fn person_colour(id: u32) -> Color32 {
    const C: [Color32; 8] = [
        Color32::from_rgb(47, 116, 208),
        Color32::from_rgb(46, 158, 75),
        Color32::from_rgb(194, 90, 53),
        Color32::from_rgb(123, 79, 214),
        Color32::from_rgb(29, 143, 181),
        Color32::from_rgb(168, 122, 30),
        Color32::from_rgb(168, 60, 160),
        Color32::from_rgb(91, 122, 166),
    ];
    C[id as usize % C.len()]
}

pub fn initials(name: &str) -> String {
    let mut it = name.split_whitespace().filter_map(|w| w.chars().next());
    let a = it.next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into());
    let b = it.next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
    format!("{a}{b}")
}

pub fn avatar(p: &egui::Painter, c: Pos2, r: f32, id: u32, name: &str) {
    p.circle_filled(c, r, person_colour(id));
    p.text(c, Align2::CENTER_CENTER, initials(name), medium_font(r * 0.8), Color32::WHITE);
}

/// UVs that crop a `img_w × img_h` picture to fill `rect` (cover), centred.
pub fn cover_uv(rect: Rect, img_w: f32, img_h: f32) -> Rect {
    let ta = rect.width() / rect.height().max(1.0);
    let ia = img_w / img_h.max(1.0);
    if ia > ta {
        let k = ta / ia;
        Rect::from_min_max(pos2((1.0 - k) / 2.0, 0.0), pos2((1.0 + k) / 2.0, 1.0))
    } else {
        let k = ia / ta;
        Rect::from_min_max(pos2(0.0, (1.0 - k) / 2.0), pos2(1.0, (1.0 + k) / 2.0))
    }
}

/// The largest rect of aspect `img_w/img_h` inside `rect` (contain), centred.
pub fn contain(rect: Rect, img_w: f32, img_h: f32) -> Rect {
    let s = (rect.width() / img_w).min(rect.height() / img_h);
    Rect::from_center_size(rect.center(), vec2(img_w * s, img_h * s))
}

/// The app's mark: the icon (brand/final_icon.png, made with gpt-image-2), loaded once.
pub fn logo(p: &egui::Painter, r: Rect, _t: &Tokens) {
    let ctx = p.ctx();
    let id = egui::Id::new("app_icon_texture");
    let tex = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)).unwrap_or_else(|| {
        let img = image::load_from_memory(APP_ICON).expect("app icon is a valid PNG").to_rgba8();
        let t = ctx.load_texture("app_icon", egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw()), egui::TextureOptions::LINEAR);
        ctx.data_mut(|d| d.insert_temp(id, t.clone()));
        t
    });
    p.image(tex.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
}

pub const APP_ICON: &[u8] = include_bytes!("../assets/app_icon.png");
