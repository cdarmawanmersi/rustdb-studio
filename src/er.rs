//! ER diagram: tables as draggable boxes, foreign keys as lines, on a pan/zoom canvas.

use crate::db::Conn;
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke};
use std::collections::{HashMap, HashSet, VecDeque};

const W: f32 = 230.0;
const HEAD: f32 = 26.0;
const ROW: f32 = 18.0;
/// Bigger schemas get only their first tables, to stay readable and quick.
pub const MAX_TABLES: usize = 80;

pub struct ErTable {
    pub name: String,
    /// (name, type, primary key, foreign key)
    pub cols: Vec<(String, String, bool, bool)>,
    pub pos: Pos2,
}

impl ErTable {
    fn rect(&self) -> Rect {
        Rect::from_min_size(self.pos, egui::vec2(W, HEAD + ROW * self.cols.len() as f32 + 6.0))
    }
    fn row_y(&self, col: &str) -> f32 {
        let i = self.cols.iter().position(|c| c.0 == col);
        i.map_or(self.pos.y + HEAD / 2.0, |i| self.pos.y + HEAD + ROW * (i as f32 + 0.5) + 3.0)
    }
}

pub struct ErDiagram {
    pub conn: u64,
    pub schema: String,
    pub tables: Vec<ErTable>,
    /// (table, column, referenced table, referenced column)
    pub fks: Vec<(String, String, String, String)>,
    pub view: Rect,
    pub truncated: bool,
}

impl ErDiagram {
    pub fn load(conn: &mut Conn, conn_id: u64, schema: &str) -> Result<Self, String> {
        let all: Vec<String> = conn.tables(schema)?.into_iter().filter(|t| !t.1).map(|t| t.0).collect();
        let fks = conn.foreign_keys(schema)?;
        let truncated = all.len() > MAX_TABLES;
        let names = layout_order(&all, &fks);
        let names: Vec<String> = names.into_iter().take(MAX_TABLES).collect();
        let fk_cols: HashSet<(String, String)> = fks.iter().map(|f| (f.0.clone(), f.1.clone())).collect();
        let mut tables = vec![];
        for n in &names {
            let cols = conn
                .columns(schema, n)?
                .into_iter()
                .map(|c| {
                    let fk = fk_cols.contains(&(n.clone(), c.name.clone()));
                    (c.name, c.data_type, c.primary_key, fk)
                })
                .collect();
            tables.push(ErTable { name: n.clone(), cols, pos: Pos2::ZERO });
        }
        // Grid layout in connection order, so related tables sit near each other.
        let per_row = (tables.len() as f32).sqrt().ceil().max(1.0) as usize;
        let mut y = 0.0;
        for row in tables.chunks_mut(per_row) {
            let mut x = 0.0;
            let mut tallest: f32 = 0.0;
            for t in row {
                t.pos = egui::pos2(x, y);
                x += W + 90.0;
                tallest = tallest.max(t.rect().height());
            }
            y += tallest + 60.0;
        }
        let mut d = ErDiagram { conn: conn_id, schema: schema.into(), tables, fks, view: Rect::ZERO, truncated };
        d.fit();
        Ok(d)
    }

    /// Zoom to show every table.
    pub fn fit(&mut self) {
        let b = self.tables.iter().map(ErTable::rect).reduce(|a, b| a.union(b)).unwrap_or(Rect::from_min_size(Pos2::ZERO, egui::vec2(400.0, 300.0)));
        self.view = b.expand(40.0);
    }

    /// Draw the diagram. Returns a table the person double-clicked (to open its data).
    pub fn ui(&mut self, ui: &mut egui::Ui) -> Option<String> {
        let mut open = None;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("🗺 {}", self.schema)).strong());
            ui.label(egui::RichText::new(format!("{} tables · {} relations", self.tables.len(), self.fks.len())).weak());
            if self.truncated {
                ui.label(egui::RichText::new(format!("(first {MAX_TABLES} tables shown)")).weak());
            }
            ui.separator();
            if ui.button("Fit view").on_hover_text("Show the whole diagram").clicked() {
                self.fit();
            }
            ui.label(egui::RichText::new("Drag tables to arrange · drag the background to pan · scroll / pinch to zoom · double-click a table to open it").weak().small());
        });
        ui.separator();
        let mut view = self.view;
        let frame = egui::Frame::new().fill(Color32::from_rgb(22, 22, 26));
        frame.show(ui, |ui| {
            egui::Scene::new().zoom_range(0.1..=2.5).show(ui, &mut view, |ui| {
                let index: HashMap<&str, usize> = self.tables.iter().enumerate().map(|(i, t)| (t.name.as_str(), i)).collect();
                // Which table is under the pointer, to highlight its relations.
                let hover = ui.ctx().pointer_hover_pos().and_then(|p| {
                    let p = ui.ctx().layer_transform_from_global(ui.layer_id()).map_or(p, |t| t * p);
                    self.tables.iter().find(|t| t.rect().contains(p)).map(|t| t.name.clone())
                });
                let painter = ui.painter().clone();
                // Relations under the boxes.
                for (t, c, rt, rc) in &self.fks {
                    let (Some(&a), Some(&b)) = (index.get(t.as_str()), index.get(rt.as_str())) else { continue };
                    let (ta, tb) = (&self.tables[a], &self.tables[b]);
                    let lit = hover.as_deref().is_some_and(|h| h == t || h == rt);
                    let color = if lit { Color32::from_rgb(222, 165, 60) } else { Color32::from_rgb(110, 140, 190) };
                    let stroke = Stroke::new(if lit { 2.5 } else { 1.4 }, color);
                    let (ra, rb) = (ta.rect(), tb.rect());
                    // Side by side: right edge to left edge. Stacked: both left edges, curving outwards.
                    let stacked = (rb.center().x - ra.center().x).abs() < W * 0.6;
                    let right = !stacked && rb.center().x >= ra.center().x;
                    let p0 = egui::pos2(if right { ra.right() } else { ra.left() }, ta.row_y(c));
                    let p3 = egui::pos2(if right || stacked { rb.left() } else { rb.right() }, tb.row_y(rc));
                    let dx = if right { 60.0 } else { -60.0 };
                    let end_dx = if stacked { -60.0 } else { dx };
                    let pts = [p0, p0 + egui::vec2(dx, 0.0), p3 - egui::vec2(end_dx, 0.0), p3];
                    painter.add(egui::epaint::CubicBezierShape::from_points_stroke(pts, false, Color32::TRANSPARENT, stroke));
                    // "Many" end: a small fork; "one" end: a dot.
                    let fork = if right { 10.0 } else { -10.0 };
                    for dy in [-5.0, 0.0, 5.0] {
                        painter.line_segment([p0 + egui::vec2(fork, 0.0), p0 + egui::vec2(0.0, dy)], stroke);
                    }
                    painter.circle_filled(p3, 3.5, color);
                }
                // Tables.
                for (i, t) in self.tables.iter_mut().enumerate() {
                    let r = t.rect();
                    let resp = ui.interact(r, ui.scope_id().with(("er_table", i)), Sense::click_and_drag());
                    if resp.dragged() {
                        t.pos += resp.drag_delta();
                    }
                    if resp.double_clicked() {
                        open = Some(t.name.clone());
                    }
                    let lit = hover.as_deref() == Some(t.name.as_str());
                    painter.rect_filled(r, 6.0, Color32::from_rgb(40, 40, 46));
                    let head = Rect::from_min_size(r.min, egui::vec2(W, HEAD));
                    painter.rect_filled(head, egui::CornerRadius { nw: 6, ne: 6, sw: 0, se: 0 }, Color32::from_rgb(52, 78, 120));
                    painter.rect_stroke(
                        r,
                        6.0,
                        Stroke::new(if lit { 2.0 } else { 1.0 }, if lit { Color32::from_rgb(222, 165, 60) } else { Color32::from_rgb(70, 70, 80) }),
                        egui::StrokeKind::Inside,
                    );
                    painter.text(head.left_center() + egui::vec2(8.0, 0.0), Align2::LEFT_CENTER, &t.name, FontId::proportional(14.0), Color32::WHITE);
                    for (k, (name, ty, pk, fk)) in t.cols.iter().enumerate() {
                        let y = r.top() + HEAD + ROW * (k as f32 + 0.5) + 3.0;
                        let mark = if *pk { "🔑" } else if *fk { "🔗" } else { "" };
                        painter.text(egui::pos2(r.left() + 8.0, y), Align2::LEFT_CENTER, mark, FontId::proportional(11.0), Color32::from_rgb(222, 165, 60));
                        let color = if *pk { Color32::from_rgb(240, 220, 170) } else { Color32::from_rgb(215, 215, 220) };
                        painter.text(egui::pos2(r.left() + 26.0, y), Align2::LEFT_CENTER, name, FontId::proportional(12.5), color);
                        let short: String = ty.chars().take(18).collect();
                        painter.text(egui::pos2(r.right() - 8.0, y), Align2::RIGHT_CENTER, short, FontId::monospace(11.0), Color32::from_rgb(140, 170, 200));
                    }
                }
            });
        });
        self.view = view;
        open
    }
}

/// Most-connected table first, then its neighbours (breadth-first), then the rest alphabetically.
fn layout_order(all: &[String], fks: &[(String, String, String, String)]) -> Vec<String> {
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for (a, _, b, _) in fks {
        adj.entry(a).or_default().push(b);
        adj.entry(b).or_default().push(a);
    }
    let mut by_degree: Vec<&String> = all.iter().collect();
    by_degree.sort_by_key(|t| (std::cmp::Reverse(adj.get(t.as_str()).map_or(0, Vec::len)), (*t).clone()));
    let known: HashSet<&str> = all.iter().map(String::as_str).collect();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = vec![];
    for start in by_degree {
        if !seen.insert(start) {
            continue;
        }
        let mut q = VecDeque::from([start.as_str()]);
        while let Some(t) = q.pop_front() {
            out.push(t.to_string());
            for n in adj.get(t).into_iter().flatten() {
                if known.contains(n) && seen.insert(n) {
                    q.push_back(n);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn loads_sqlite_schema_with_relations() {
        let mut c = Conn::Sqlite(rusqlite::Connection::open_in_memory().unwrap());
        c.query("create table customers (id integer primary key, name text)", 0).unwrap();
        c.query("create table orders (id integer primary key, customer_id integer references customers(id))", 0).unwrap();
        c.query("create table notes (id integer primary key)", 0).unwrap();
        let d = ErDiagram::load(&mut c, 1, "main").unwrap();
        assert_eq!(d.fks, vec![("orders".into(), "customer_id".into(), "customers".into(), "id".into())]);
        assert_eq!(d.tables.len(), 3);
        // Related tables come first and sit next to each other.
        let names: Vec<_> = d.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(&names[2], &"notes");
        let orders = d.tables.iter().find(|t| t.name == "orders").unwrap();
        assert!(orders.cols.iter().any(|c| c.0 == "customer_id" && c.3));
        assert!(!d.tables[0].rect().intersects(d.tables[1].rect()));
    }
}
