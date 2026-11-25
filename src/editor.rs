//! A VS Code–style code editor: line numbers, current-line highlight, matching brackets,
//! no wrapping, and the familiar editing keys. Built around egui's TextEdit.

use eframe::egui::{self, text::CCursor, text::CCursorRange, Event, FontId, Key, Modifiers, Pos2, Rect, Sense, Shape};

pub const FONT_SIZE: f32 = 14.0;
const TAB: usize = 4;
const MARGIN_X: i8 = 8;
const MARGIN_Y: i8 = 6;

// ---------------------------------------------------------------- editing operations (pure)

/// Text plus cursor: `a` is where the cursor is, `b` the other end of the selection (char indices).
#[derive(Debug, Clone, PartialEq)]
pub struct Edit {
    pub text: String,
    pub a: usize,
    pub b: usize,
}

fn chars(s: &str) -> Vec<char> {
    s.chars().collect()
}

/// Start of the line holding char index `i`.
fn line_start(c: &[char], i: usize) -> usize {
    c[..i.min(c.len())].iter().rposition(|&x| x == '\n').map_or(0, |p| p + 1)
}

/// End of the line holding `i` (index of its '\n', or the text end).
fn line_end(c: &[char], i: usize) -> usize {
    c[i.min(c.len())..].iter().position(|&x| x == '\n').map_or(c.len(), |p| i + p)
}

/// The block of whole lines touched by the selection. A selection ending right at the start
/// of a line doesn't include that line (as in VS Code).
fn line_block(c: &[char], a: usize, b: usize) -> (usize, usize) {
    let (lo, mut hi) = (a.min(b), a.max(b));
    if hi > lo && hi > 0 && c.get(hi - 1) == Some(&'\n') {
        hi -= 1;
    }
    (line_start(c, lo), line_end(c, hi))
}

/// Change every line of a block. `f(line) -> (new line, column where it changed, chars added/removed)`.
/// Cursor positions after the change column move with the change.
fn map_block(e: &Edit, f: impl Fn(&[char]) -> (Vec<char>, usize, isize)) -> Edit {
    let c = chars(&e.text);
    let (start, end) = line_block(&c, e.a, e.b);
    let mut out: Vec<char> = c[..start].to_vec();
    // (old line start, new line start, change column, delta)
    let mut marks = vec![];
    let mut i = start;
    loop {
        let le = line_end(&c, i);
        let (new, col, delta) = f(&c[i..le]);
        marks.push((i, out.len(), col, delta));
        out.extend(new);
        if le >= end {
            out.extend(&c[le..]);
            break;
        }
        out.push('\n');
        i = le + 1;
    }
    let map = |p: usize| -> usize {
        if p < start {
            return p;
        }
        if p > end {
            let total: isize = marks.iter().map(|m| m.3).sum();
            return (p as isize + total).max(0) as usize;
        }
        let m = marks.iter().rev().find(|m| m.0 <= p).unwrap();
        let col = p - m.0;
        let new_col = if col >= m.2 { (col as isize + m.3).max(m.2 as isize) as usize } else { col };
        m.1 + new_col
    };
    Edit { text: out.into_iter().collect(), a: map(e.a), b: map(e.b) }
}

/// Tab: indent the selected lines, or insert spaces up to the next tab stop.
pub fn indent(e: &Edit) -> Edit {
    let c = chars(&e.text);
    let multi = e.a != e.b && c[e.a.min(e.b)..e.a.max(e.b)].contains(&'\n');
    if !multi {
        let (lo, hi) = (e.a.min(e.b), e.a.max(e.b));
        let n = TAB - (lo - line_start(&c, lo)) % TAB;
        let mut out: Vec<char> = c[..lo].to_vec();
        out.extend(std::iter::repeat_n(' ', n));
        out.extend(&c[hi..]);
        return Edit { text: out.into_iter().collect(), a: lo + n, b: lo + n };
    }
    map_block(e, |l| {
        let mut v = vec![' '; TAB];
        v.extend(l);
        (v, 0, TAB as isize)
    })
}

/// Shift+Tab: remove up to one indent level from the selected lines.
pub fn unindent(e: &Edit) -> Edit {
    map_block(e, |l| {
        let n = l.iter().take(TAB).take_while(|&&x| x == ' ').count();
        let n = if n == 0 && l.first() == Some(&'\t') { 1 } else { n };
        (l[n..].to_vec(), 0, -(n as isize))
    })
}

/// Ctrl+/: comment the lines out with "-- ", or back in if they all are.
pub fn toggle_comment(e: &Edit) -> Edit {
    let c = chars(&e.text);
    let (start, end) = line_block(&c, e.a, e.b);
    let block: String = c[start..end].iter().collect();
    let lines: Vec<&str> = block.split('\n').collect();
    let filled: Vec<&&str> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    let all_commented = !filled.is_empty() && filled.iter().all(|l| l.trim_start().starts_with("--"));
    let indent = filled.iter().map(|l| l.len() - l.trim_start().len()).min().unwrap_or(0);
    map_block(e, |l| {
        let s: String = l.iter().collect();
        if s.trim().is_empty() {
            return (l.to_vec(), 0, 0);
        }
        let lead = s.chars().take_while(|x| x.is_whitespace()).count();
        if all_commented {
            let rest: Vec<char> = l[lead..].to_vec();
            let n = if rest.starts_with(&['-', '-', ' ']) { 3 } else { 2 };
            let mut v = l[..lead].to_vec();
            v.extend(&rest[n..]);
            (v, lead, -(n as isize))
        } else {
            let mut v = l[..indent].to_vec();
            v.extend("-- ".chars());
            v.extend(&l[indent..]);
            (v, indent, 3)
        }
    })
}

/// Alt+↑ / Alt+↓: move the selected lines up or down one line.
pub fn move_lines(e: &Edit, up: bool) -> Edit {
    let c = chars(&e.text);
    let (start, end) = line_block(&c, e.a, e.b);
    if (up && start == 0) || (!up && end >= c.len()) {
        return e.clone();
    }
    let block: Vec<char> = c[start..end].to_vec();
    if up {
        let prev_start = line_start(&c, start - 1);
        let prev: Vec<char> = c[prev_start..start - 1].to_vec();
        let mut out = c[..prev_start].to_vec();
        out.extend(&block);
        out.push('\n');
        out.extend(&prev);
        out.extend(&c[end..]);
        let d = prev.len() + 1;
        Edit { text: out.into_iter().collect(), a: e.a - d, b: e.b - d }
    } else {
        let next_end = line_end(&c, end + 1);
        let next: Vec<char> = c[end + 1..next_end].to_vec();
        let mut out = c[..start].to_vec();
        out.extend(&next);
        out.push('\n');
        out.extend(&block);
        out.extend(&c[next_end..]);
        let d = next.len() + 1;
        Edit { text: out.into_iter().collect(), a: e.a + d, b: e.b + d }
    }
}

/// Shift+Alt+↓: copy the selected lines below; the cursor goes with the copy.
pub fn duplicate_lines(e: &Edit) -> Edit {
    let c = chars(&e.text);
    let (start, end) = line_block(&c, e.a, e.b);
    let block: Vec<char> = c[start..end].to_vec();
    let mut out = c[..end].to_vec();
    out.push('\n');
    out.extend(&block);
    out.extend(&c[end..]);
    let d = block.len() + 1;
    Edit { text: out.into_iter().collect(), a: e.a + d, b: e.b + d }
}

/// Enter: new line with the same indentation; one level more after "(", and "( | )" opens up.
pub fn newline(e: &Edit) -> Edit {
    let c = chars(&e.text);
    let (lo, hi) = (e.a.min(e.b), e.a.max(e.b));
    let ls = line_start(&c, lo);
    let indent: String = c[ls..lo].iter().take_while(|x| **x == ' ' || **x == '\t').collect();
    let before = c[ls..lo].iter().rev().find(|x| !x.is_whitespace()).copied();
    let after = c.get(hi).copied();
    let mut ins = format!("\n{indent}");
    let mut cursor = lo + ins.chars().count();
    if before == Some('(') {
        ins.push_str(&" ".repeat(TAB));
        cursor += TAB;
        if after == Some(')') {
            ins.push_str(&format!("\n{indent}"));
        }
    }
    let mut out = c[..lo].to_vec();
    out.extend(ins.chars());
    out.extend(&c[hi..]);
    Edit { text: out.into_iter().collect(), a: cursor, b: cursor }
}

/// Typing a bracket or quote: close it automatically, wrap a selection, or step over a closer.
/// None = type the character normally.
pub fn auto_pair(e: &Edit, ch: char) -> Option<Edit> {
    let c = chars(&e.text);
    let (lo, hi) = (e.a.min(e.b), e.a.max(e.b));
    let next = c.get(hi).copied();
    let prev = lo.checked_sub(1).and_then(|i| c.get(i)).copied();
    let close = match ch {
        '(' => ')',
        '[' => ']',
        '\'' | '"' => ch,
        ')' | ']' => {
            // Step over a closer that's already there.
            return (lo == hi && next == Some(ch)).then(|| Edit { text: e.text.clone(), a: lo + 1, b: lo + 1 });
        }
        _ => return None,
    };
    let is_quote = ch == close;
    if lo == hi && is_quote && next == Some(ch) {
        return Some(Edit { text: e.text.clone(), a: lo + 1, b: lo + 1 });
    }
    let mut out = c[..lo].to_vec();
    if lo != hi {
        // Wrap the selection, keep it selected.
        out.push(ch);
        out.extend(&c[lo..hi]);
        out.push(close);
        out.extend(&c[hi..]);
        return Some(Edit { text: out.into_iter().collect(), a: hi + 1, b: lo + 1 });
    }
    // Pair only where it helps: not after a letter (don't), not right before a word.
    let word = |x: Option<char>| x.is_some_and(|x| x.is_alphanumeric() || x == '_');
    if (is_quote && word(prev)) || word(next) {
        return None;
    }
    out.push(ch);
    out.push(close);
    out.extend(&c[hi..]);
    Some(Edit { text: out.into_iter().collect(), a: lo + 1, b: lo + 1 })
}

/// The bracket matching the one at or just before the cursor: (bracket index, partner index).
pub fn matching_bracket(c: &[char], cursor: usize) -> Option<(usize, usize)> {
    let pairs = [('(', ')'), ('[', ']')];
    for at in [cursor, cursor.wrapping_sub(1)] {
        let Some(&ch) = c.get(at) else { continue };
        for (open, close) in pairs {
            if ch == open {
                let mut depth = 0;
                for (i, &x) in c.iter().enumerate().skip(at) {
                    if x == open {
                        depth += 1;
                    } else if x == close {
                        depth -= 1;
                        if depth == 0 {
                            return Some((at, i));
                        }
                    }
                }
            } else if ch == close {
                let mut depth = 0;
                for i in (0..=at).rev() {
                    if c[i] == close {
                        depth += 1;
                    } else if c[i] == open {
                        depth -= 1;
                        if depth == 0 {
                            return Some((at, i));
                        }
                    }
                }
            }
        }
    }
    None
}

/// 1-based (line, column) of a char index.
pub fn line_col(text: &str, cursor: usize) -> (usize, usize) {
    let c = chars(text);
    let cursor = cursor.min(c.len());
    let line = c[..cursor].iter().filter(|&&x| x == '\n').count() + 1;
    (line, cursor - line_start(&c, cursor) + 1)
}

// ---------------------------------------------------------------- font

/// Use VS Code's Windows font (Consolas) for code when it's installed; egui's own monospace font otherwise.
pub fn load_code_font(ctx: &egui::Context) {
    use egui::epaint::text::{FontData, FontFamily, FontInsert, FontPriority, FontProvider, InsertFontFamily};
    struct CodeFont(Vec<u8>);
    impl FontProvider for CodeFont {
        fn fonts_for_family(&self, family: &FontFamily) -> Vec<FontInsert> {
            if *family != FontFamily::Monospace {
                return vec![];
            }
            vec![FontInsert {
                name: "Consolas".into(),
                data: FontData::from_owned(self.0.clone()),
                families: vec![InsertFontFamily { family: FontFamily::Monospace, priority: FontPriority::Highest }],
            }]
        }
    }
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    if let Ok(bytes) = std::fs::read(std::path::Path::new(&windir).join("Fonts").join("consola.ttf")) {
        ctx.add_font_provider(std::sync::Arc::new(CodeFont(bytes)));
    }
}

// ---------------------------------------------------------------- the widget

pub struct Output {
    pub id: egui::Id,
    pub changed: bool,
    /// Cursor (char index) and the other end of the selection.
    pub cursor: usize,
    pub anchor: usize,
    /// Screen position just under the cursor (for pop-ups).
    pub caret: Pos2,
    pub focused: bool,
}

/// Draws the editor filling the available space. `highlight` colours the text.
pub fn show(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    text: &mut dyn egui::TextBuffer,
    highlight: &dyn Fn(&str) -> egui::text::LayoutJob,
) -> Output {
    let id = ui.make_persistent_id(id_salt);
    let ctx = ui.ctx().clone();
    let editable = text.is_mutable();
    let focused = ctx.memory(|m| m.has_focus(id));
    if editable && focused {
        handle_keys(&ctx, id, text);
    }
    let [bg, num, num_active, line_bg, bracket_bg] = crate::ux::editor();
    let font = FontId::monospace(FONT_SIZE);
    let (row_h, char_w) = ui.fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, '0')));
    let lines = text.as_str().split('\n').count();
    let gutter_w = (lines.to_string().len().max(3) as f32) * char_w + 26.0;
    let text_h = lines as f32 * row_h + 2.0 * MARGIN_Y as f32;

    let mut result = Output { id, changed: false, cursor: 0, anchor: 0, caret: Pos2::ZERO, focused };
    egui::ScrollArea::vertical().id_salt(id.with("v")).auto_shrink(false).show(ui, |ui| {
        let h = text_h.max(ui.available_height());
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
            let (gutter, gutter_resp) = ui.allocate_exact_size(egui::vec2(gutter_w, h), Sense::click_and_drag());
            // Background and highlights are drawn under the text: reserve their slot now.
            let under = ui.painter().add(Shape::Noop);
            let scroll = egui::ScrollArea::horizontal().id_salt(id.with("h")).auto_shrink([false, true]).show(ui, |ui| {
                let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, _wrap: f32| {
                    let mut job = highlight(buf.as_str());
                    job.wrap.max_width = f32::INFINITY; // no wrapping, like VS Code
                    ui.fonts_mut(|f| f.layout_job(job))
                };
                egui::TextEdit::multiline(text)
                    .id(id)
                    .code_editor()
                    .frame(egui::Frame::NONE)
                    .margin(egui::Margin::symmetric(MARGIN_X, MARGIN_Y))
                    .desired_width(ui.available_width())
                    .min_size(egui::vec2(ui.available_width(), h))
                    .lock_focus(true)
                    .hint_text("Write SQL here…  (Ctrl+Space for suggestions)")
                    .layouter(&mut layouter)
                    .show(ui)
            });
            let out = scroll.inner;
            let view = scroll.inner_rect;
            let galley_pos = out.galley_pos;
            let (cur, anchor) = out
                .cursor_range
                .map_or((0, 0), |r| (r.primary.index.0, r.secondary.index.0));
            let caret = out.galley.pos_from_cursor(CCursor::new(cur)).translate(galley_pos.to_vec2());

            // Under the text: editor background, current line, matching brackets.
            let mut shapes = vec![Shape::rect_filled(view, 0.0, bg)];
            if focused || out.response.has_focus() {
                let line = Rect::from_x_y_ranges(view.x_range(), caret.y_range());
                shapes.push(Shape::rect_filled(line, 0.0, line_bg));
                let c: Vec<char> = text.as_str().chars().collect();
                if let Some((p, q)) = matching_bracket(&c, cur) {
                    for k in [p, q] {
                        let r1 = out.galley.pos_from_cursor(CCursor::new(k)).translate(galley_pos.to_vec2());
                        let r2 = out.galley.pos_from_cursor(CCursor::new(k + 1)).translate(galley_pos.to_vec2());
                        let r = Rect::from_min_max(r1.min, egui::pos2(r2.min.x.max(r1.min.x + char_w), r1.max.y));
                        shapes.push(Shape::rect_filled(r.expand(1.0), 2.0, bracket_bg));
                    }
                }
            }
            ui.painter().with_clip_rect(view).set(under, Shape::Vec(shapes));

            // Line numbers, aligned with the text rows; the current line brighter.
            let p = ui.painter().with_clip_rect(gutter.intersect(ui.clip_rect()));
            p.rect_filled(gutter, 0.0, bg);
            let (cur_line, _) = line_col(text.as_str(), cur);
            let mut line = 1;
            for row in &out.galley.rows {
                let y = galley_pos.y + row.rect().center().y;
                if y > p.clip_rect().top() - row_h && y < p.clip_rect().bottom() + row_h {
                    let color = if line == cur_line { num_active } else { num };
                    p.text(egui::pos2(gutter.right() - 14.0, y), egui::Align2::RIGHT_CENTER, line.to_string(), font.clone(), color);
                }
                if row.ends_with_newline {
                    line += 1;
                }
            }
            // Clicking a line number puts the cursor at the start of that line.
            if gutter_resp.clicked() {
                if let Some(pos) = gutter_resp.interact_pointer_pos() {
                    let target = (((pos.y - galley_pos.y) / row_h).floor().max(0.0)) as usize;
                    let c: Vec<char> = text.as_str().chars().collect();
                    let mut idx = 0;
                    for _ in 0..target {
                        match c[idx..].iter().position(|&x| x == '\n') {
                            Some(n) => idx += n + 1,
                            None => break,
                        }
                    }
                    set_cursor(&ctx, id, idx, idx);
                    ctx.memory_mut(|m| m.request_focus(id));
                }
            }
            result = Output {
                id,
                changed: out.response.changed(),
                cursor: cur,
                anchor,
                caret: caret.left_bottom(),
                focused: ctx.memory(|m| m.has_focus(id)),
            };
        });
    });
    result
}

fn set_cursor(ctx: &egui::Context, id: egui::Id, a: usize, b: usize) {
    let mut st = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(b), CCursor::new(a))));
    st.store(ctx, id);
}

/// VS Code keys, applied before the text box sees them.
fn handle_keys(ctx: &egui::Context, id: egui::Id, text: &mut dyn egui::TextBuffer) {
    let st = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    let Some(r) = st.cursor.char_range() else { return };
    let e = Edit { text: text.as_str().to_string(), a: r.primary.index.0, b: r.secondary.index.0 };
    let k = |m: Modifiers, key: Key| ctx.input_mut(|i| i.consume_key(m, key));
    let mut done: Option<Edit> = None;
    if k(Modifiers::SHIFT | Modifiers::ALT, Key::ArrowDown) {
        done = Some(duplicate_lines(&e));
    } else if k(Modifiers::ALT, Key::ArrowUp) {
        done = Some(move_lines(&e, true));
    } else if k(Modifiers::ALT, Key::ArrowDown) {
        done = Some(move_lines(&e, false));
    } else if k(Modifiers::SHIFT, Key::Tab) {
        done = Some(unindent(&e));
    } else if k(Modifiers::NONE, Key::Tab) {
        done = Some(indent(&e));
    } else if k(Modifiers::COMMAND, Key::Slash) {
        done = Some(toggle_comment(&e));
    } else if k(Modifiers::NONE, Key::Enter) {
        done = Some(newline(&e));
    } else {
        // Brackets and quotes typed as text.
        let typed = ctx.input(|i| {
            i.events.iter().find_map(|ev| match ev {
                Event::Text(s) if s.chars().count() == 1 => s.chars().next().filter(|c| "()[]'\"".contains(*c)),
                _ => None,
            })
        });
        if let Some(ch) = typed {
            if let Some(ed) = auto_pair(&e, ch) {
                ctx.input_mut(|i| i.events.retain(|ev| !matches!(ev, Event::Text(s) if s.starts_with(ch))));
                done = Some(ed);
            }
        }
    }
    if let Some(ed) = done {
        if ed.text != e.text {
            text.replace_with(&ed.text);
        }
        set_cursor(ctx, id, ed.a, ed.b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ed(t: &str, a: usize, b: usize) -> Edit {
        Edit { text: t.into(), a, b }
    }

    #[test]
    fn indenting_and_comments() {
        // Tab without a selection: spaces to the next tab stop.
        assert_eq!(indent(&ed("ab", 2, 2)), ed("ab  ", 4, 4));
        // Tab / Shift+Tab over lines.
        let two = ed("select a\nfrom t", 0, 12);
        assert_eq!(indent(&two), ed("    select a\n    from t", 4, 20));
        assert_eq!(unindent(&indent(&two)), two);
        // Ctrl+/ comments at the shared indentation and back.
        let c = toggle_comment(&ed("  a\n    b", 0, 9));
        assert_eq!(c.text, "  -- a\n  --   b");
        assert_eq!(toggle_comment(&c).text, "  a\n    b");
    }

    #[test]
    fn lines_move_and_copy() {
        assert_eq!(move_lines(&ed("one\ntwo\nthree", 5, 5), true), ed("two\none\nthree", 1, 1));
        assert_eq!(move_lines(&ed("one\ntwo\nthree", 1, 1), false), ed("two\none\nthree", 5, 5));
        assert_eq!(move_lines(&ed("one\ntwo", 1, 1), true), ed("one\ntwo", 1, 1)); // already at the top
        assert_eq!(duplicate_lines(&ed("a\nb", 0, 0)), ed("a\na\nb", 2, 2));
    }

    #[test]
    fn typing_helpers() {
        // Enter keeps indentation and opens brackets.
        assert_eq!(newline(&ed("    select", 10, 10)), ed("    select\n    ", 15, 15));
        assert_eq!(newline(&ed("in ()", 4, 4)), ed("in (\n    \n)", 9, 9));
        // Auto-closing, stepping over, wrapping, and not pairing inside words.
        assert_eq!(auto_pair(&ed("count", 5, 5), '('), Some(ed("count()", 6, 6)));
        assert_eq!(auto_pair(&ed("()", 1, 1), ')'), Some(ed("()", 2, 2)));
        assert_eq!(auto_pair(&ed("x = ", 4, 4), '\''), Some(ed("x = ''", 5, 5)));
        assert_eq!(auto_pair(&ed("don", 3, 3), '\''), None);
        assert_eq!(auto_pair(&ed("abc", 0, 3), '\''), Some(ed("'abc'", 4, 1)));
        assert_eq!(matching_bracket(&chars("f(a(b))"), 1), Some((1, 6)));
        assert_eq!(matching_bracket(&chars("f(a(b))"), 7), Some((6, 1)));
        assert_eq!(line_col("ab\ncd", 4), (2, 2));
    }
}
