//! Look and feel: dark / light theme with one colour palette, pop-up notifications, palette search.

use eframe::egui::{self, Color32, CornerRadius, Stroke};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static DARK: AtomicBool = AtomicBool::new(true);

pub fn dark() -> bool {
    DARK.load(Ordering::Relaxed)
}

/// Pick a colour for the current theme.
fn pick(dark: (u8, u8, u8), light: (u8, u8, u8)) -> Color32 {
    let (r, g, b) = if self::dark() { dark } else { light };
    Color32::from_rgb(r, g, b)
}

pub const ACCENT_DARK: Color32 = Color32::from_rgb(222, 165, 60);

pub fn accent() -> Color32 {
    pick((222, 165, 60), (196, 120, 20))
}
pub fn ok() -> Color32 {
    pick((110, 190, 110), (40, 140, 60))
}
pub fn err() -> Color32 {
    pick((230, 100, 100), (200, 50, 50))
}
pub fn muted() -> Color32 {
    pick((130, 130, 140), (120, 120, 130))
}
/// Background of code / SQL blocks.
pub fn code_bg() -> Color32 {
    pick((14, 14, 17), (246, 247, 250))
}
pub fn bubble_user() -> Color32 {
    pick((38, 52, 78), (222, 233, 252))
}
pub fn bubble_ai() -> Color32 {
    pick((34, 34, 40), (240, 240, 244))
}
pub fn bubble_err() -> Color32 {
    pick((70, 30, 30), (252, 226, 226))
}
/// Light blue used for data types and plan details.
pub fn info() -> Color32 {
    pick((150, 200, 230), (30, 100, 160))
}

/// SQL highlighting colours (VS Code "Dark+" / "Light+"):
/// keyword, 'string', "quoted name", number, comment, other, function.
pub fn syntax() -> [Color32; 7] {
    if dark() {
        [
            Color32::from_rgb(86, 156, 214),
            Color32::from_rgb(206, 145, 120),
            Color32::from_rgb(156, 220, 254),
            Color32::from_rgb(181, 206, 168),
            Color32::from_rgb(106, 153, 85),
            Color32::from_rgb(212, 212, 212),
            Color32::from_rgb(220, 220, 170),
        ]
    } else {
        [
            Color32::from_rgb(0, 0, 255),
            Color32::from_rgb(163, 21, 21),
            Color32::from_rgb(0, 16, 128),
            Color32::from_rgb(9, 134, 88),
            Color32::from_rgb(0, 128, 0),
            Color32::from_rgb(0, 0, 0),
            Color32::from_rgb(121, 94, 38),
        ]
    }
}

/// Code editor colours: background, line numbers, current line number, current line, matching bracket.
pub fn editor() -> [Color32; 5] {
    if dark() {
        [
            Color32::from_rgb(30, 30, 30),
            Color32::from_rgb(110, 118, 129),
            Color32::from_rgb(204, 204, 204),
            Color32::from_rgba_unmultiplied(255, 255, 255, 12),
            Color32::from_rgba_unmultiplied(120, 120, 120, 90),
        ]
    } else {
        [
            Color32::WHITE,
            Color32::from_rgb(35, 120, 147),
            Color32::from_rgb(11, 33, 111),
            Color32::from_rgba_unmultiplied(0, 0, 0, 12),
            Color32::from_rgba_unmultiplied(0, 0, 0, 40),
        ]
    }
}

/// ER diagram colours: canvas, table body, table header, border, column text, type text, line.
pub fn er() -> [Color32; 7] {
    if dark() {
        [
            Color32::from_rgb(22, 22, 26),
            Color32::from_rgb(40, 40, 46),
            Color32::from_rgb(52, 78, 120),
            Color32::from_rgb(70, 70, 80),
            Color32::from_rgb(215, 215, 220),
            Color32::from_rgb(140, 170, 200),
            Color32::from_rgb(110, 140, 190),
        ]
    } else {
        [
            Color32::from_rgb(236, 238, 243),
            Color32::WHITE,
            Color32::from_rgb(70, 110, 175),
            Color32::from_rgb(190, 195, 205),
            Color32::from_rgb(35, 35, 40),
            Color32::from_rgb(40, 100, 150),
            Color32::from_rgb(90, 120, 180),
        ]
    }
}

/// Apply the theme: rounded corners, roomier spacing, calmer colours.
pub fn apply(ctx: &egui::Context, dark: bool) {
    DARK.store(dark, Ordering::Relaxed);
    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    if dark {
        v.panel_fill = Color32::from_rgb(28, 29, 33);
        v.window_fill = Color32::from_rgb(34, 35, 40);
        v.extreme_bg_color = Color32::from_rgb(16, 16, 19);
        v.faint_bg_color = Color32::from_rgb(33, 34, 39);
        v.selection.bg_fill = Color32::from_rgb(58, 86, 140);
        v.hyperlink_color = ACCENT_DARK;
    } else {
        v.panel_fill = Color32::from_rgb(244, 245, 248);
        v.window_fill = Color32::WHITE;
        v.extreme_bg_color = Color32::WHITE;
        v.faint_bg_color = Color32::from_rgb(246, 247, 250);
        v.selection.bg_fill = Color32::from_rgb(190, 210, 245);
        v.selection.stroke = Stroke::new(1.0, Color32::from_rgb(30, 60, 120));
        v.hyperlink_color = Color32::from_rgb(196, 120, 20);
    }
    let r = CornerRadius::same(6);
    for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
        w.corner_radius = r;
    }
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.striped = true;
    ctx.set_visuals(v);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(8.0, 4.0);
        s.spacing.interact_size.y = 24.0;
        s.spacing.window_margin = egui::Margin::same(12);
    });
}

// ---------------------------------------------------------------- notifications

static TOASTS: Mutex<Vec<(String, bool, Instant)>> = Mutex::new(Vec::new());
const TOAST_LIFE: Duration = Duration::from_millis(4500);

/// Show a short pop-up message in the corner. `error` makes it red.
pub fn notify(msg: impl Into<String>, error: bool) {
    let mut t = TOASTS.lock().unwrap();
    let msg = msg.into();
    if t.last().is_some_and(|l| l.0 == msg) {
        return;
    }
    t.push((msg, error, Instant::now()));
    if t.len() > 4 {
        t.remove(0);
    }
}

/// Draw the pop-ups, newest at the bottom right; they fade away on their own.
pub fn draw_toasts(ctx: &egui::Context) {
    let mut t = TOASTS.lock().unwrap();
    t.retain(|x| x.2.elapsed() < TOAST_LIFE);
    if t.is_empty() {
        return;
    }
    ctx.request_repaint_after(Duration::from_millis(100));
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::NULL.with("toasts"))
        .order(egui::Order::Tooltip)
        .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -40.0))
        .interactable(false)
        .show(ctx, |ui| {
            ui.set_max_width((screen.width() * 0.4).clamp(240.0, 420.0));
            for (msg, error, at) in t.iter() {
                // Fade out over the last half second.
                let left = TOAST_LIFE.saturating_sub(at.elapsed()).as_secs_f32();
                let alpha = (left / 0.5).clamp(0.0, 1.0);
                let bar = if *error { err() } else { ok() };
                egui::Frame::popup(ui.style())
                    .multiply_with_opacity(alpha)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(if *error { "⚠" } else { "✔" }).color(bar.gamma_multiply(alpha)));
                            ui.add(egui::Label::new(egui::RichText::new(msg).color(ui.visuals().text_color().gamma_multiply(alpha))).wrap());
                        });
                    });
                ui.add_space(4.0);
            }
        });
}

/// Does a guess look like an error message? (for status text turned into pop-ups)
pub fn looks_like_error(s: &str) -> bool {
    let l = s.to_lowercase();
    ["fail", "couldn't", "could not", "error", "not closing", "refused"].iter().any(|w| l.contains(w))
}

// ---------------------------------------------------------------- palette search

/// Every word typed appears in the text (any order, any case). Score: lower is better.
pub fn matches(query: &str, text: &str) -> Option<usize> {
    let t = text.to_lowercase();
    let mut score = 0;
    for w in query.to_lowercase().split_whitespace() {
        let i = t.find(w)?;
        score += i;
    }
    Some(score + t.len() / 8)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn palette_matching_and_messages() {
        assert!(matches("ord tab", "Open table orders").is_some());
        assert!(matches("xyz", "Open table orders").is_none());
        // Earlier matches rank first.
        assert!(matches("ord", "orders").unwrap() < matches("ord", "Open table orders").unwrap());
        assert!(looks_like_error("Commit failed on x") && !looks_like_error("Committed 2 change(s)"));
        apply_palette_switch();
    }
    fn apply_palette_switch() {
        DARK.store(false, Ordering::Relaxed);
        assert_eq!(code_bg(), Color32::from_rgb(246, 247, 250));
        DARK.store(true, Ordering::Relaxed);
        assert_eq!(code_bg(), Color32::from_rgb(14, 14, 17));
    }
}
