#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ai;
mod complete;
mod db;
mod editor;
mod er;
mod export;
mod plan;
mod update;
mod ux;
mod format;

use db::{ColumnInfo, Conn, ConnConfig, Kind, QueryResult};
use eframe::egui::{self, Color32, Key, Modifiers, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const APP_NAME: &str = "RustDB Studio";

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    let shot = args
        .iter()
        .position(|a| a == "--screenshot")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    // A database file to open (double-clicked in Explorer, or "Open with").
    let open_file = sqlite_arg(&args);

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_NAME)
        .with_inner_size([1360.0, 840.0])
        .with_min_inner_size([800.0, 500.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")) {
        viewport = viewport.with_icon(icon);
    }
    if shot.is_some() {
        viewport = viewport.with_active(false);
        #[cfg(windows)]
        {
            viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom);
        }
    }
    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions { viewport, persist_window: shot.is_none(), ..Default::default() };
    if shot.is_some() {
        // Test pictures use their own settings folder, never the person's saved window and layout.
        options.persistence_path = Some(std::env::temp_dir().join("rustdb-studio-screenshot-state"));
    }
    #[cfg(target_os = "macos")]
    if shot.is_some() {
        options.event_loop_builder = Some(Box::new(|b| {
            use winit::platform::macos::EventLoopBuilderExtMacOS;
            b.with_activate_ignoring_other_apps(false);
        }));
    }
    // ponytail: OpenGL renderer; the wgpu one randomly killed the process (exit 2173) on this machine.
    eframe::run_native(APP_NAME, options, Box::new(move |cc| Ok(Box::new(App::new(cc, shot, open_file)))))
}

/// Whether the sidebar ends up collapsed after a frame. `before` = collapsed at the start,
/// `after_buttons` = after the ◀ / ▶ buttons inside ran, `panel_expanded` = what the panel itself reports
/// (dragging its edge or double-clicking it). A button click must win over the panel's stale state.
fn sidebar_collapsed(before: bool, after_buttons: bool, panel_expanded: bool) -> bool {
    if after_buttons != before {
        after_buttons
    } else {
        !panel_expanded
    }
}

/// The SQLite file given on the command line, if any (not the `--screenshot` picture path).
fn sqlite_arg(args: &[String]) -> Option<PathBuf> {
    let mut skip_next = false;
    for a in args.iter().skip(1) {
        if std::mem::take(&mut skip_next) {
            continue;
        }
        if a == "--screenshot" {
            skip_next = true;
            continue;
        }
        let lower = a.to_lowercase();
        if !a.starts_with("--") && [".sqlite", ".sqlite3", ".db3", ".db"].iter().any(|e| lower.ends_with(e)) {
            return Some(PathBuf::from(a));
        }
    }
    None
}

// ---------------------------------------------------------------- state

#[derive(Serialize, Deserialize)]
struct Saved {
    conns: Vec<(u64, ConnConfig)>,
    scripts: Vec<(String, Option<u64>, String)>,
    max_rows: usize,
    next_id: u64,
    /// Saved query snippets: (name, SQL).
    #[serde(default)]
    snippets: Vec<(String, String)>,
    #[serde(default = "yes")]
    dark: bool,
    /// AI assistant conversations.
    #[serde(default)]
    ai_chats: Vec<Conversation>,
    /// Left sidebar collapsed to the slim strip.
    #[serde(default)]
    nav_collapsed: bool,
    /// "Skip this version" in the update offer.
    #[serde(default)]
    skipped_version: String,
}

fn yes() -> bool {
    true
}

struct ConnEntry {
    id: u64,
    cfg: ConnConfig,
    live: Option<Conn>,
    error: Option<String>,
    schemas: Option<Vec<String>>,
    tables: HashMap<String, Vec<(String, bool)>>,
    columns: HashMap<(String, String), Vec<ColumnInfo>>,
    /// A background query holds the connection right now.
    busy: bool,
    /// Current commit mode (starts from the connection's setting; the toolbar can switch it).
    auto_commit: bool,
    /// Manual commit: a transaction is open with `tx_count` changing statements waiting.
    tx_open: bool,
    tx_count: usize,
}

impl ConnEntry {
    fn new(id: u64, cfg: ConnConfig) -> Self {
        let auto_commit = cfg.auto_commit;
        Self {
            id,
            cfg,
            live: None,
            error: None,
            schemas: None,
            tables: HashMap::new(),
            columns: HashMap::new(),
            busy: false,
            auto_commit,
            tx_open: false,
            tx_count: 0,
        }
    }
    /// Track transaction state from a statement that just ran.
    fn note_statement(&mut self, sql: &str) {
        let head = db::leading_keyword(sql);
        match head.as_str() {
            "BEGIN" | "START" => self.tx_open = true,
            "COMMIT" | "END" | "ABORT" => (self.tx_open, self.tx_count) = (false, 0),
            "ROLLBACK" if !sql.to_ascii_uppercase().contains(" TO ") => (self.tx_open, self.tx_count) = (false, 0),
            _ if self.tx_open && !db::is_read_only(sql) => self.tx_count += 1,
            _ => {}
        }
    }
    /// Commit or roll back the open transaction.
    fn end_tx(&mut self, commit: bool) -> Result<(), String> {
        let Some(live) = self.live.as_mut() else { return Err("Not connected.".into()) };
        let r = live.query(if commit { "COMMIT" } else { "ROLLBACK" }, 0);
        // Even a failed COMMIT ends the transaction on the server (it rolls back).
        self.tx_open = false;
        self.tx_count = 0;
        r.map(|_| ())
    }
    fn connect(&mut self) -> bool {
        if self.live.is_some() {
            return true;
        }
        if self.busy {
            return false;
        }
        // ponytail: connects on the UI thread; a slow server freezes the window up to the 10 s timeout.
        match Conn::open(&self.cfg).and_then(|mut c| c.schemas().map(|s| (c, s))) {
            Ok((c, s)) => {
                self.live = Some(c);
                self.schemas = Some(s);
                self.error = None;
                true
            }
            Err(e) => {
                self.error = Some(e);
                false
            }
        }
    }
    fn disconnect(&mut self) {
        self.live = None;
        self.schemas = None;
        self.tables.clear();
        self.columns.clear();
        // Closing the connection rolls back anything not committed.
        self.tx_open = false;
        self.tx_count = 0;
    }
}

struct Grid {
    res: QueryResult,
    sel: Option<(usize, usize)>,
    editing: Option<(usize, usize, String)>,
    changed: HashMap<(usize, usize), Option<String>>,
    inserted: HashSet<usize>,
    deleted: HashSet<usize>,
    /// Sorted column and direction (arrow in the header).
    sort: Option<(usize, bool)>,
    /// Sort rows here; false when the server already sorted them.
    client_sort: bool,
    /// The statement and row limit that produced this result (for "fetch more").
    source: Option<(String, usize)>,
    /// How long the query took.
    elapsed_ms: Option<f64>,
    /// Asked to show the selected cell in the value viewer.
    view_req: bool,
}

impl Grid {
    fn new(res: QueryResult) -> Self {
        Self {
            res,
            sel: None,
            editing: None,
            changed: HashMap::new(),
            inserted: HashSet::new(),
            deleted: HashSet::new(),
            sort: None,
            client_sort: true,
            source: None,
            elapsed_ms: None,
            view_req: false,
        }
    }
    fn value(&self, r: usize, c: usize) -> &Option<String> {
        self.changed.get(&(r, c)).unwrap_or(&self.res.rows[r][c])
    }
    fn dirty(&self) -> bool {
        !self.changed.is_empty() || !self.inserted.is_empty() || !self.deleted.is_empty()
    }
    fn order(&self) -> Vec<usize> {
        let mut o: Vec<usize> = (0..self.res.rows.len()).collect();
        if let (Some((c, asc)), true) = (self.sort, self.client_sort) {
            o.sort_by(|&a, &b| {
                let (x, y) = (&self.res.rows[a][c], &self.res.rows[b][c]);
                let ord = match (x.as_deref().map(str::parse::<f64>), y.as_deref().map(str::parse::<f64>)) {
                    (Some(Ok(p)), Some(Ok(q))) => p.partial_cmp(&q).unwrap_or(std::cmp::Ordering::Equal),
                    _ => x.cmp(y),
                };
                if asc { ord } else { ord.reverse() }
            });
        }
        o
    }
    fn to_csv(&self) -> String {
        self.csv(usize::MAX)
    }
    /// The first `max_rows` rows as CSV.
    fn csv(&self, max_rows: usize) -> String {
        let esc = |s: &str| {
            if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
        };
        let mut out = self.res.columns.iter().map(|c| esc(c)).collect::<Vec<_>>().join(",") + "\n";
        for r in self.order().into_iter().take(max_rows) {
            let line: Vec<String> =
                (0..self.res.columns.len()).map(|c| esc(self.value(r, c).as_deref().unwrap_or(""))).collect();
            out += &(line.join(",") + "\n");
        }
        out
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Sub {
    Properties,
    Data,
    Ddl,
}

struct TableTab {
    conn: u64,
    schema: String,
    table: String,
    view: bool,
    sub: Sub,
    cols: Option<Vec<ColumnInfo>>,
    ddl: Option<String>,
    grid: Option<Grid>,
    filter: String,
    order: Option<(String, bool)>,
    page: usize,
    error: Option<String>,
    msg: String,
    reload: bool,
}

struct SqlTab {
    title: String,
    conn: Option<u64>,
    text: String,
    cursor: usize,
    /// Other end of the selection (char index).
    anchor: usize,
    results: Vec<(String, Grid)>,
    active: usize,
    log: Vec<(bool, String)>,
    show_log: bool,
    /// Open autocomplete list.
    ac: Option<Ac>,
    edit_id: Option<egui::Id>,
    running: Option<Running>,
    /// Total response time of the last run.
    last_ms: Option<f64>,
    /// Statements waiting for "Run on Production?" confirmation.
    confirm: Option<Vec<String>>,
    /// Last EXPLAIN, drawn as a tree in the results area.
    plan: Option<PlanView>,
    show_plan: bool,
    explain_analyze: bool,
}

struct PlanView {
    root: plan::PlanNode,
    analyze: bool,
    sql: String,
}

type QueryOutcome = (String, Result<QueryResult, String>, f64);

struct Running {
    rx: std::sync::mpsc::Receiver<(Conn, Vec<QueryOutcome>)>,
    started: Instant,
    cancel: db::CancelHandle,
    conn_id: u64,
    cancelled: bool,
    /// Row limit the statements ran with.
    limit: usize,
    /// Fetching more rows for this result tab (instead of a fresh run).
    replace: Option<usize>,
    /// This run is an EXPLAIN: show its result as a plan (engine, ANALYZE, original SQL).
    explain: Option<(Kind, bool, String)>,
}

struct Ac {
    /// Byte where the replaced word starts.
    start: usize,
    /// Cursor (char index) when the list was made; moving away closes it.
    at: usize,
    items: Vec<(String, &'static str)>,
    sel: usize,
    pos: egui::Pos2,
    hovered: bool,
}

enum Tab {
    Sql(SqlTab),
    Table(TableTab),
    Er(er::ErDiagram),
}

impl Tab {
    fn title(&self, conns: &[ConnEntry]) -> String {
        match self {
            Tab::Sql(t) => {
                let c = t.conn.and_then(|id| conns.iter().find(|c| c.id == id)).map(|c| c.cfg.name.as_str());
                format!("📝 {}{}", t.title, c.map(|c| format!(" [{c}]")).unwrap_or_default())
            }
            Tab::Table(t) => {
                let dirty = t.grid.as_ref().is_some_and(Grid::dirty);
                format!("{} {}{}", if t.view { "👁" } else { "▦" }, t.table, if dirty { " *" } else { "" })
            }
            Tab::Er(d) => format!("🗺 ER: {}", d.schema),
        }
    }
    fn conn(&self) -> Option<u64> {
        match self {
            Tab::Sql(t) => t.conn,
            Tab::Table(t) => Some(t.conn),
            Tab::Er(d) => Some(d.conn),
        }
    }
}

struct HistoryItem {
    conn: String,
    sql: String,
    ms: f64,
    ok: bool,
}

struct ConnDialog {
    id: Option<u64>,
    cfg: ConnConfig,
    test: Option<Result<String, String>>,
}

struct Shot {
    path: PathBuf,
    frame: u32,
    requested: bool,
    image: Arc<Mutex<Option<Arc<egui::ColorImage>>>>,
}

enum Action {
    OpenTable(u64, String, String, bool),
    NewSql(Option<u64>, String, bool),
    Connect(u64),
    Disconnect(u64),
    Refresh(u64),
    EditConn(u64),
    DeleteConn(u64),
    NewConn,
    CloseTab(usize),
    /// Put SQL from the assistant into the open SQL editor (or a new one).
    InsertSql(String),
    /// Open the "Save snippet" dialog for this SQL.
    SaveSnippet(String),
    /// Open an ER diagram of (connection, schema).
    OpenEr(u64, String),
    /// Commit (true) or roll back (false) the open transaction.
    EndTx(u64, bool),
    SetAutoCommit(u64, bool),
}

struct App {
    conns: Vec<ConnEntry>,
    next_id: u64,
    tabs: Vec<Tab>,
    active: usize,
    dialog: Option<ConnDialog>,
    confirm_delete: Option<u64>,
    nav_filter: String,
    history: Vec<HistoryItem>,
    show_history: bool,
    show_about: bool,
    max_rows: usize,
    status: String,
    shot: Option<Shot>,
    sql_counter: usize,
    ctx: egui::Context,
    last_ms: Option<f64>,
    /// Frames spent checking the restored window size (see `rescue_window`).
    window_checked: u8,
    ai: AiChat,
    /// Closing was asked for while transactions are open: show the "uncommitted changes" dialog.
    exit_prompt: bool,
    /// The person chose what to do with open transactions; let the window close.
    allow_close: bool,
    snippets: Vec<(String, String)>,
    /// Left panel shows snippets instead of the database tree.
    show_snippets: bool,
    /// "Save snippet" dialog: (name, SQL).
    snippet_dialog: Option<(String, String)>,
    show_viewer: bool,
    viewer_pretty: bool,
    viewer_wrap: bool,
    dark: bool,
    show_shortcuts: bool,
    /// Command palette (Ctrl+K): open, typed text, highlighted entry.
    palette: Option<(String, usize)>,
    /// Last status text, to turn new status messages into pop-ups.
    last_status: String,
    /// Queries whose tab was closed while running; their connections come back here.
    orphans: Vec<Running>,
    /// Left sidebar collapsed to the slim strip.
    nav_collapsed: bool,
    /// "Expand all" (true) / "Collapse all" (false) for the tree, applied on the next frame.
    nav_force: Option<bool>,
    upd: Updates,
}

/// Update offer state (see `update.rs`).
#[derive(Default)]
struct Updates {
    /// A check is running; `manual` = started from the Help menu (then always report the outcome).
    checking: Option<(std::sync::mpsc::Receiver<update::Check>, bool)>,
    /// A newer release to offer.
    offer: Option<update::Release>,
    /// The banner was dismissed for this session ("Later").
    later: bool,
    skipped: String,
    show_notes: bool,
    download: Option<(update::Progress, std::sync::mpsc::Receiver<Result<PathBuf, String>>)>,
    error: Option<String>,
}

use ai::{ChatMsg, Conversation, Role};

struct AiChat {
    open: bool,
    msgs: Vec<ChatMsg>,
    /// Which saved conversation this chat is (None until the first question).
    conv_id: Option<u64>,
    /// Saved conversations, newest first.
    history: Vec<Conversation>,
    /// Showing the list of saved chats instead of the current one.
    show_history: bool,
    history_filter: String,
    input: String,
    input_id: Option<egui::Id>,
    /// Claude Code session, so follow-up questions keep the conversation.
    session: Option<String>,
    /// The schema of this connection was already sent in this conversation.
    schema_sent_for: Option<u64>,
    /// Set while waiting: (pending question, schema it carried).
    pending: Option<(ai::Pending, Option<u64>)>,
    send_schema: bool,
    send_rows: bool,
    send_sql: bool,
}

impl AiChat {
    fn new() -> Self {
        Self {
            open: false,
            msgs: vec![],
            conv_id: None,
            history: vec![],
            show_history: false,
            history_filter: String::new(),
            input: String::new(),
            input_id: None,
            session: None,
            schema_sent_for: None,
            pending: None,
            send_schema: true,
            send_rows: false,
            send_sql: true,
        }
    }
}

// ---------------------------------------------------------------- setup

fn sample_db_path() -> PathBuf {
    let dir = eframe::storage_dir(APP_NAME).unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&dir);
    dir.join("sample.db")
}

/// A small shop database so the app has something to show on first start.
fn create_sample(path: &PathBuf) {
    let Ok(db) = rusqlite::Connection::open(path) else { return };
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT, city TEXT, joined DATE);
         CREATE TABLE IF NOT EXISTS products (id INTEGER PRIMARY KEY, name TEXT NOT NULL, category TEXT, price REAL NOT NULL, stock INTEGER DEFAULT 0);
         CREATE TABLE IF NOT EXISTS orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id),
             product_id INTEGER REFERENCES products(id), quantity INTEGER NOT NULL, ordered_at DATE, status TEXT);
         CREATE INDEX IF NOT EXISTS idx_orders_customer ON orders(customer_id);
         CREATE VIEW IF NOT EXISTS order_totals AS
             SELECT o.id, c.name AS customer, p.name AS product, o.quantity, ROUND(o.quantity * p.price, 2) AS total, o.status
             FROM orders o JOIN customers c ON c.id = o.customer_id JOIN products p ON p.id = o.product_id;",
    );
    let empty: bool = db.query_row("SELECT COUNT(*) = 0 FROM customers", [], |r| r.get(0)).unwrap_or(false);
    if !empty {
        return;
    }
    let names = [
        "Ada Lane", "Ben Ortiz", "Chloe Park", "Dev Patel", "Eva Novak", "Finn Walsh", "Gia Romano", "Hugo Berg",
        "Iris Chen", "Jon Silva", "Kai Moreno", "Lena Fischer",
    ];
    let cities = ["Lisbon", "Austin", "Seoul", "Pune", "Prague", "Dublin", "Milan", "Oslo", "Taipei", "Recife"];
    for (i, n) in names.iter().enumerate() {
        let email = (i % 5 != 3).then(|| format!("{}@example.com", n.split(' ').next().unwrap().to_lowercase()));
        let _ = db.execute(
            "INSERT INTO customers (name, email, city, joined) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![n, email, cities[i % cities.len()], format!("2025-{:02}-{:02}", i % 12 + 1, i * 2 % 27 + 1)],
        );
    }
    let products = [
        ("Desk lamp", "Home", 34.5),
        ("Notebook A5", "Office", 4.99),
        ("USB-C cable", "Tech", 9.9),
        ("Mechanical keyboard", "Tech", 89.0),
        ("Coffee beans 1kg", "Food", 18.25),
        ("Water bottle", "Sport", 14.0),
        ("Headphones", "Tech", 129.0),
        ("Plant pot", "Home", 11.5),
    ];
    for (i, (n, c, p)) in products.iter().enumerate() {
        let _ = db.execute(
            "INSERT INTO products (name, category, price, stock) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![n, c, p, ((i * 37) % 120) as i64],
        );
    }
    let statuses = ["shipped", "pending", "delivered", "delivered", "cancelled"];
    for i in 0..60usize {
        let i64_ = |v: usize| v as i64;
        let _ = db.execute(
            "INSERT INTO orders (customer_id, product_id, quantity, ordered_at, status) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                i64_(i % 7 + i % 5 + 1),
                i64_(i * 5 % 8 + 1),
                i64_(i % 4 + 1),
                format!("2026-{:02}-{:02}", i % 11 + 1, i % 28 + 1),
                statuses[i % 5]
            ],
        );
    }
}

const SAMPLE_SQL: &str = "-- Ctrl+Enter runs the statement under the cursor, Alt+X runs the whole script\n\
SELECT c.name, c.city, COUNT(o.id) AS orders, ROUND(SUM(o.quantity * p.price), 2) AS revenue\n\
FROM customers c\n\
JOIN orders o ON o.customer_id = c.id\n\
JOIN products p ON p.id = o.product_id\n\
GROUP BY c.id\n\
ORDER BY revenue DESC;\n";

impl App {
    fn new(cc: &eframe::CreationContext, shot: Option<PathBuf>, open_file: Option<PathBuf>) -> Self {
        let saved: Option<Saved> =
            if shot.is_none() { cc.storage.and_then(|s| eframe::get_value(s, "state")) } else { None };
        let dark = saved.as_ref().is_none_or(|s| s.dark);
        ux::apply(&cc.egui_ctx, dark);
        editor::load_code_font(&cc.egui_ctx);
        let mut app = App {
            conns: vec![],
            next_id: 1,
            tabs: vec![],
            active: 0,
            dialog: None,
            confirm_delete: None,
            nav_filter: String::new(),
            history: vec![],
            show_history: false,
            show_about: false,
            max_rows: 200,
            status: "Ready".into(),
            shot: shot.map(|path| Shot { path, frame: 0, requested: false, image: Default::default() }),
            sql_counter: 0,
            ctx: cc.egui_ctx.clone(),
            last_ms: None,
            window_checked: 0,
            ai: AiChat::new(),
            exit_prompt: false,
            allow_close: false,
            snippets: vec![],
            show_snippets: false,
            snippet_dialog: None,
            show_viewer: false,
            viewer_pretty: true,
            viewer_wrap: true,
            dark,
            show_shortcuts: false,
            palette: None,
            last_status: "Ready".into(),
            orphans: vec![],
            nav_collapsed: false,
            nav_force: None,
            upd: Updates::default(),
        };
        match saved {
            Some(s) if !s.conns.is_empty() || !s.scripts.is_empty() => {
                app.next_id = s.next_id;
                app.snippets = s.snippets;
                app.ai.history = s.ai_chats;
                app.nav_collapsed = s.nav_collapsed;
                app.upd.skipped = s.skipped_version;
                app.max_rows = s.max_rows.max(1);
                app.conns = s.conns.into_iter().map(|(id, c)| ConnEntry::new(id, c)).collect();
                for (title, conn, text) in s.scripts {
                    app.sql_counter += 1;
                    app.tabs.push(Tab::Sql(new_sql_tab(title, conn, text)));
                }
            }
            // First start by opening a database file: no sample needed.
            _ if open_file.is_some() => {}
            _ => {
                // First start: a ready-to-explore sample database.
                let path = if app.shot.is_some() {
                    // A fresh copy each run so test pictures are always the same.
                    let p = std::env::temp_dir().join("rustdb-studio-screenshot.db");
                    let _ = std::fs::remove_file(&p);
                    p
                } else {
                    sample_db_path()
                };
                create_sample(&path);
                let cfg = ConnConfig {
                    name: "Sample shop (SQLite)".into(),
                    kind: Kind::Sqlite,
                    path: path.to_string_lossy().into(),
                    ..Default::default()
                };
                let id = app.add_conn(cfg);
                app.apply(Action::Connect(id));
                app.apply(Action::NewSql(Some(id), SAMPLE_SQL.into(), true));
            }
        }
        if let Some(file) = open_file {
            app.open_sqlite_file(&file);
        }
        // Look for a newer version once at start-up (quietly; never in test pictures).
        if app.shot.is_none() {
            app.start_update_check(&cc.egui_ctx, false);
        }
        app
    }

    /// Open a SQLite file: reuse a saved connection to it, or add one, then connect and start a script.
    fn open_sqlite_file(&mut self, file: &std::path::Path) {
        let full = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        // Windows paths: compare without the \\?\ prefix and case-insensitively.
        let norm = |p: &std::path::Path| p.to_string_lossy().trim_start_matches(r"\\?\").to_lowercase();
        let want = norm(&full);
        let existing = self.conns.iter().find(|c| {
            c.cfg.kind == Kind::Sqlite
                && norm(&std::fs::canonicalize(&c.cfg.path).unwrap_or_else(|_| PathBuf::from(&c.cfg.path))) == want
        });
        let id = match existing {
            Some(c) => c.id,
            None => {
                let name = file.file_name().map_or_else(|| "Database".into(), |n| n.to_string_lossy().to_string());
                let path = full.to_string_lossy().trim_start_matches(r"\\?\").to_string();
                self.add_conn(ConnConfig { name, kind: Kind::Sqlite, path, ..Default::default() })
            }
        };
        self.apply(Action::Connect(id));
        self.apply(Action::NewSql(Some(id), String::new(), false));
    }

    fn add_conn(&mut self, cfg: ConnConfig) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.conns.push(ConnEntry::new(id, cfg));
        id
    }

    fn conn_mut(&mut self, id: u64) -> Option<&mut ConnEntry> {
        self.conns.iter_mut().find(|c| c.id == id)
    }

    fn apply(&mut self, a: Action) {
        match a {
            Action::OpenTable(conn, schema, table, view) => {
                let found = self.tabs.iter().position(|t| {
                    matches!(t, Tab::Table(t) if t.conn == conn && t.schema == schema && t.table == table)
                });
                self.active = found.unwrap_or_else(|| {
                    self.tabs.push(Tab::Table(TableTab {
                        conn,
                        schema,
                        table,
                        view,
                        sub: Sub::Data,
                        cols: None,
                        ddl: None,
                        grid: None,
                        filter: String::new(),
                        order: None,
                        page: 0,
                        error: None,
                        msg: String::new(),
                        reload: true,
                    }));
                    self.tabs.len() - 1
                });
            }
            Action::NewSql(conn, text, run) => {
                self.sql_counter += 1;
                let mut t = new_sql_tab(format!("Script-{}", self.sql_counter), conn, text);
                if run {
                    if let Some(c) = conn.and_then(|id| self.conns.iter_mut().find(|c| c.id == id)) {
                        start_sql(&self.ctx, &mut t, c, self.max_rows, false);
                    }
                }
                self.tabs.push(Tab::Sql(t));
                self.active = self.tabs.len() - 1;
            }
            Action::Connect(id) => {
                if let Some(c) = self.conn_mut(id) {
                    c.error = None;
                    let ok = c.connect();
                    let name = c.cfg.name.clone();
                    self.status = if ok { format!("Connected to {name}") } else { format!("Could not connect to {name}") };
                }
            }
            Action::Disconnect(id) | Action::Refresh(id) if self.conns.iter().any(|c| c.id == id && c.busy) => {
                self.status = "A query is still running on this connection — wait for it or press Cancel.".into();
            }
            Action::Disconnect(id) | Action::Refresh(id) if self.conns.iter().any(|c| c.id == id && c.tx_open) => {
                self.status = "Uncommitted changes are open on this connection — press Commit or Rollback first.".into();
            }
            Action::EndTx(id, commit) => {
                if let Some(c) = self.conn_mut(id) {
                    let n = c.tx_count;
                    let name = c.cfg.name.clone();
                    self.status = match (c.end_tx(commit), commit) {
                        (Ok(()), true) => format!("Committed {n} change(s) on {name}"),
                        (Ok(()), false) => format!("Rolled back {n} change(s) on {name}"),
                        (Err(e), _) => format!("{} failed on {name}: {e}", if commit { "Commit" } else { "Rollback" }),
                    };
                }
                // Data tabs re-read so they show what the database really holds now.
                for t in &mut self.tabs {
                    if let Tab::Table(t) = t {
                        if t.conn == id {
                            t.reload = true;
                        }
                    }
                }
            }
            Action::SetAutoCommit(id, on) => {
                if let Some(c) = self.conn_mut(id) {
                    if c.tx_open {
                        self.status = "Commit or roll back the open transaction before switching mode.".into();
                    } else {
                        c.auto_commit = on;
                        self.status = format!(
                            "{}: {}",
                            c.cfg.name,
                            if on { "auto-commit (every statement is saved at once)" } else { "manual commit (press Commit to save)" }
                        );
                    }
                }
            }
            Action::Disconnect(id) => {
                if let Some(c) = self.conn_mut(id) {
                    c.disconnect();
                    c.error = Some("Disconnected.".into());
                    self.status = format!("Disconnected from {}", c.cfg.name);
                }
            }
            Action::Refresh(id) => {
                if let Some(c) = self.conn_mut(id) {
                    c.disconnect();
                    c.error = None;
                    c.connect();
                }
                for t in &mut self.tabs {
                    if let Tab::Table(t) = t {
                        if t.conn == id {
                            t.cols = None;
                            t.ddl = None;
                            t.reload = true;
                        }
                    }
                }
            }
            Action::EditConn(id) => {
                if let Some(c) = self.conns.iter().find(|c| c.id == id) {
                    self.dialog = Some(ConnDialog { id: Some(id), cfg: c.cfg.clone(), test: None });
                }
            }
            Action::DeleteConn(id) => self.confirm_delete = Some(id),
            Action::NewConn => self.dialog = Some(ConnDialog { id: None, cfg: ConnConfig::default(), test: None }),
            Action::SaveSnippet(sql) => {
                // Default name: the first meaningful words of the statement.
                let name: String = sql
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with("--"))
                    .unwrap_or("Snippet")
                    .chars()
                    .take(40)
                    .collect();
                self.snippet_dialog = Some((name, sql));
            }
            Action::OpenEr(conn, schema) => {
                let found = self.tabs.iter().position(|t| matches!(t, Tab::Er(d) if d.conn == conn && d.schema == schema));
                if let Some(i) = found {
                    self.active = i;
                    return;
                }
                let Some(c) = self.conn_mut(conn) else { return };
                if c.busy {
                    self.status = "A query is running on this connection — try the diagram again when it finishes.".into();
                    return;
                }
                if !c.connect() {
                    self.status = c.error.clone().unwrap_or_default();
                    return;
                }
                match er::ErDiagram::load(c.live.as_mut().unwrap(), conn, &schema) {
                    Ok(d) => {
                        self.status = format!("ER diagram of {schema}: {} tables, {} relations", d.tables.len(), d.fks.len());
                        self.tabs.push(Tab::Er(d));
                        self.active = self.tabs.len() - 1;
                    }
                    Err(e) => self.status = format!("Couldn't build the ER diagram: {e}"),
                }
            }
            Action::InsertSql(sql) => match self.tabs.get_mut(self.active) {
                Some(Tab::Sql(t)) => {
                    if !t.text.trim().is_empty() && !t.text.ends_with('\n') {
                        t.text.push('\n');
                    }
                    t.text.push_str(&sql);
                    t.text.push('\n');
                    self.status = "Inserted the assistant's SQL at the end of the editor.".into();
                }
                _ => {
                    let conn = self.current_conn();
                    self.apply(Action::NewSql(conn, sql + "\n", false));
                }
            },
            Action::CloseTab(i) => {
                if i < self.tabs.len() {
                    // A query still running in this tab: stop it, and collect its connection when it ends.
                    if let Tab::Sql(t) = self.tabs.remove(i) {
                        if let Some(r) = t.running {
                            r.cancel.cancel();
                            self.orphans.push(r);
                        }
                    }
                    if self.active >= self.tabs.len() {
                        self.active = self.tabs.len().saturating_sub(1);
                    }
                }
            }
        }
    }
}

fn new_sql_tab(title: String, conn: Option<u64>, text: String) -> SqlTab {
    SqlTab {
        title,
        conn,
        text,
        cursor: 0,
        anchor: 0,
        results: vec![],
        active: 0,
        log: vec![],
        show_log: false,
        ac: None,
        edit_id: None,
        running: None,
        last_ms: None,
        confirm: None,
        plan: None,
        show_plan: false,
        explain_analyze: false,
    }
}

/// The statement under the cursor (or the last one before it).
fn current_statement(t: &SqlTab) -> Option<String> {
    let ranges = db::split_statements(&t.text);
    let cursor_byte = t.text.char_indices().nth(t.cursor).map(|(b, _)| b).unwrap_or(t.text.len());
    ranges
        .iter()
        .find(|&&(s, e)| cursor_byte >= s && cursor_byte <= e + 1)
        .or_else(|| ranges.iter().rev().find(|&&(s, _)| s <= cursor_byte))
        .or(ranges.first())
        .map(|&(s, e)| t.text[s..e].trim().to_string())
}

/// Run EXPLAIN for a statement in the background; the result shows as a plan tree.
fn start_explain(ctx: &egui::Context, t: &mut SqlTab, c: &mut ConnEntry, stmt: String) {
    // ANALYZE really executes the statement, so it's only used for ones that just read.
    let analyze = t.explain_analyze && db::is_read_only(&stmt);
    if t.explain_analyze && !analyze {
        t.log.push((true, "Analyze skipped: this statement changes data, so only the estimated plan is shown.".into()));
    }
    let kind = c.cfg.kind;
    let sql = plan::explain_sql(kind, &stmt, analyze);
    spawn_queries(ctx, t, c, vec![sql], usize::MAX, None);
    if let Some(r) = t.running.as_mut() {
        r.explain = Some((kind, analyze, stmt));
    }
}

/// Start the statement under the cursor (or the whole script) on a background thread,
/// so the window keeps responding while the database works.
fn start_sql(ctx: &egui::Context, t: &mut SqlTab, c: &mut ConnEntry, max_rows: usize, script: bool) {
    let ranges = db::split_statements(&t.text);
    let cursor_byte = t.text.char_indices().nth(t.cursor).map(|(b, _)| b).unwrap_or(t.text.len());
    let chosen: Vec<(usize, usize)> = if script {
        ranges
    } else {
        // The statement containing the cursor, else the last one that starts before it.
        ranges
            .iter()
            .find(|&&(s, e)| cursor_byte >= s && cursor_byte <= e + 1)
            .or_else(|| ranges.iter().rev().find(|&&(s, _)| s <= cursor_byte))
            .or(ranges.first())
            .copied()
            .into_iter()
            .collect()
    };
    let stmts: Vec<String> = chosen.iter().map(|&(s, e)| t.text[s..e].trim().to_string()).collect();
    // On Production, anything that may change data or schema waits for a confirmation first.
    if needs_confirmation(c.cfg.env, &stmts) {
        t.confirm = Some(stmts);
        return;
    }
    spawn_queries(ctx, t, c, stmts, max_rows, None);
}

/// True when running these statements on this kind of server should be confirmed first.
fn needs_confirmation(env: db::Env, stmts: &[String]) -> bool {
    env == db::Env::Production && stmts.iter().any(|s| !db::is_read_only(s))
}

/// Run statements on a background thread. `replace` = re-fetch result tab N with a bigger limit.
fn spawn_queries(
    ctx: &egui::Context,
    t: &mut SqlTab,
    c: &mut ConnEntry,
    stmts: Vec<String>,
    max_rows: usize,
    replace: Option<usize>,
) {
    if stmts.is_empty() || t.running.is_some() {
        return;
    }
    if c.busy {
        t.log.push((false, "This connection is busy with another query. Wait for it or cancel it.".into()));
        t.show_log = true;
        return;
    }
    if c.error.as_deref() == Some("Disconnected.") {
        c.error = None;
    }
    if !c.connect() {
        t.log.push((false, c.error.clone().unwrap_or_default()));
        t.show_log = true;
        return;
    }
    let mut conn = c.live.take().unwrap();
    c.busy = true;
    let cancel = conn.cancel_handle(&c.cfg);
    // Manual commit: open a transaction before the first statement that changes something.
    // Reads alone never open one, so a SELECT doesn't leave a transaction hanging.
    let begin = (!c.auto_commit && !c.tx_open && stmts.iter().any(|s| !db::is_read_only(s))).then(|| conn.begin_sql());
    let (tx, rx) = std::sync::mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let mut outs = vec![];
        if let Some(b) = begin {
            if let Err(e) = conn.query(b, 0) {
                outs.push((b.to_string(), Err(e), 0.0));
                let _ = tx.send((conn, outs));
                ctx.request_repaint();
                return;
            }
            outs.push((b.to_string(), Ok(QueryResult::default()), 0.0));
        }
        for sql in stmts {
            let start = Instant::now();
            let r = conn.query(&sql, max_rows);
            let failed = r.is_err();
            outs.push((sql, r, start.elapsed().as_secs_f64() * 1000.0));
            if failed {
                break;
            }
        }
        let _ = tx.send((conn, outs));
        ctx.request_repaint();
    });
    t.running =
        Some(Running { rx, started: Instant::now(), cancel, conn_id: c.id, cancelled: false, limit: max_rows, replace, explain: None });
}

/// Pick up a finished background query: give the connection back and show the results.
fn finish_sql(t: &mut SqlTab, conns: &mut [ConnEntry], history: &mut Vec<HistoryItem>) -> Option<(String, f64)> {
    let Some(run) = t.running.as_ref() else { return None };
    let got = match run.rx.try_recv() {
        Ok(v) => Some(v),
        Err(std::sync::mpsc::TryRecvError::Empty) => return None,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
    };
    let run = t.running.take().unwrap();
    let mut c = conns.iter_mut().find(|c| c.id == run.conn_id);
    let Some((conn, outs)) = got else {
        // The worker crashed and took the connection with it; reconnect on next use.
        if let Some(c) = c {
            c.busy = false;
            c.schemas = None;
        }
        t.log.push((false, "The query stopped unexpectedly. The connection will reopen on next use.".into()));
        t.show_log = true;
        return None;
    };
    let name = c.as_ref().map(|c| c.cfg.name.clone()).unwrap_or_default();
    if let Some((kind, analyze, stmt)) = run.explain.clone() {
        // EXPLAIN: read the plan into a tree for the "Plan" view.
        let mut ms = 0.0;
        match outs.into_iter().next() {
            Some((_, Ok(r), took)) => {
                ms = took;
                match plan::parse(kind, &r) {
                    Ok(root) => {
                        t.plan = Some(PlanView { root, analyze, sql: stmt });
                        t.show_plan = true;
                        t.show_log = false;
                        t.log.push((true, format!("Plan ready in {}", fmt_dur(took))));
                    }
                    Err(e) => {
                        t.log.push((false, e));
                        t.show_log = true;
                    }
                }
            }
            Some((_, Err(e), _)) => {
                t.log.push((false, format!("EXPLAIN failed: {e}")));
                t.show_log = true;
            }
            None => {}
        }
        if let Some(c) = c {
            c.busy = false;
            if c.schemas.is_some() {
                c.live = Some(conn);
            }
        }
        return Some((name, ms));
    }
    if let (Some(i), Some((sql, r, ms))) = (run.replace, outs.first()) {
        // "Fetch more": swap in the bigger result, keep the other result tabs.
        match r {
            Ok(r) if i < t.results.len() => {
                let more = if r.truncated { "+" } else { "" };
                t.log.push((true, format!("{} row(s){more} fetched in {}", r.rows.len(), fmt_dur(*ms))));
                let mut g = Grid::new(r.clone());
                g.source = Some((sql.clone(), run.limit));
                g.elapsed_ms = Some(*ms);
                t.last_ms = Some(*ms);
                t.results[i].1 = g;
                t.active = i;
                t.show_log = false;
            }
            Ok(_) => {}
            Err(e) => {
                t.log.push((false, e.clone()));
                t.show_log = true;
            }
        }
        if let Some(c) = c {
            c.busy = false;
            if c.schemas.is_some() {
                c.live = Some(conn);
            }
        }
        return Some((name, *ms));
    }
    t.results.clear();
    t.show_log = false;
    let mut schema_changed = false;
    let total: f64 = outs.iter().map(|o| o.2).sum();
    t.last_ms = Some(total);
    for (sql, r, ms) in outs {
        let first = db::leading_keyword(&sql);
        schema_changed |= ["CREATE", "DROP", "ALTER", "RENAME", "TRUNCATE"].contains(&first.as_str());
        history.push(HistoryItem { conn: name.clone(), sql: sql.clone(), ms, ok: r.is_ok() });
        let short: String = sql.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect();
        if r.is_ok() {
            if let Some(c) = c.as_deref_mut() {
                let was_open = c.tx_open;
                c.note_statement(&sql);
                if !was_open && c.tx_open && !c.auto_commit {
                    t.log.push((true, "Transaction started (manual commit) — press Commit to save or Rollback to undo.".into()));
                    t.show_log = true;
                    continue;
                }
            }
        }
        match r {
            Ok(r) if r.columns.is_empty() => {
                t.log.push((true, format!("{short} — {} row(s) affected in {}", r.affected.unwrap_or(0), fmt_dur(ms))));
                t.show_log = true;
            }
            Ok(r) => {
                let more = if r.truncated { "+" } else { "" };
                t.log.push((true, format!("{short} — {}{more} row(s) fetched in {}", r.rows.len(), fmt_dur(ms))));
                let n = t.results.len() + 1;
                let mut g = Grid::new(r);
                g.source = Some((sql.clone(), run.limit));
                g.elapsed_ms = Some(ms);
                t.results.push((format!("Result {n}"), g));
            }
            Err(e) => {
                let e = if run.cancelled { format!("cancelled ({e})") } else { e };
                // PostgreSQL refuses everything after an error inside a transaction until it is rolled back.
                let hint = if c.as_ref().is_some_and(|c| c.tx_open && c.cfg.kind == Kind::Postgres) {
                    " — the open transaction must be rolled back before running more statements"
                } else {
                    ""
                };
                t.log.push((false, format!("{short} — {e}{hint}")));
                t.show_log = true;
            }
        }
    }
    t.active = t.results.len().saturating_sub(1);
    if let Some(c) = c {
        c.busy = false;
        // Disconnected or edited while busy: drop this connection, a fresh one opens on next use.
        if c.schemas.is_some() {
            c.live = Some(conn);
        }
        // The schema changed (CREATE/DROP…): the navigator and autocomplete reload lazily.
        if schema_changed {
            c.tables.clear();
            c.columns.clear();
        }
    }
    Some((name, total))
}

/// Human-friendly duration: "0.42 ms", "9.4 ms", "1.25 s", "2 min 05 s".
fn fmt_dur(ms: f64) -> String {
    if ms < 1.0 {
        format!("{ms:.2} ms")
    } else if ms < 100.0 {
        format!("{ms:.1} ms")
    } else if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else if ms < 60_000.0 {
        format!("{:.2} s", ms / 1000.0)
    } else {
        let s = (ms / 1000.0) as u64;
        format!("{} min {:02} s", s / 60, s % 60)
    }
}

/// Green when fast, amber when noticeable, red when slow.
fn dur_color(ms: f64) -> Color32 {
    if ms < 1000.0 {
        ux::ok()
    } else if ms < 5000.0 {
        ux::accent()
    } else {
        ux::err()
    }
}

fn env_color(env: db::Env) -> Color32 {
    match env {
        db::Env::Development => ux::ok(),
        db::Env::Test => ux::accent(),
        db::Env::Production => Color32::from_rgb(235, 80, 80),
    }
}

/// Small coloured "DEV" / "TEST" / "PROD" tag.
fn env_badge(ui: &mut egui::Ui, env: db::Env) {
    let text = RichText::new(format!(" {} ", env.tag())).strong().small().color(Color32::BLACK).background_color(env_color(env));
    ui.label(text).on_hover_text(format!("{} connection", env.label()));
}

/// "⏱ 9.4 ms" badge.
fn dur_badge(ui: &mut egui::Ui, ms: f64) {
    ui.label(RichText::new(format!("⏱ {}", fmt_dur(ms))).strong().color(dur_color(ms)))
        .on_hover_text("Response time: from sending the query until all shown rows arrived");
}


// ---------------------------------------------------------------- frame

impl eframe::App for App {
    /// Test pictures must not remember tree / panel state between runs.
    fn persist_egui_memory(&self) -> bool {
        self.shot.is_none()
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        if self.shot.is_some() {
            return;
        }
        let conns = self
            .conns
            .iter()
            .map(|c| {
                let mut cfg = c.cfg.clone();
                if !cfg.save_password {
                    cfg.password.clear();
                }
                (c.id, cfg)
            })
            .collect();
        let scripts = self
            .tabs
            .iter()
            .filter_map(|t| match t {
                Tab::Sql(t) => Some((t.title.clone(), t.conn, t.text.clone())),
                _ => None,
            })
            .collect();
        eframe::set_value(
            storage,
            "state",
            &Saved {
                conns,
                scripts,
                max_rows: self.max_rows,
                next_id: self.next_id,
                snippets: self.snippets.clone(),
                dark: self.dark,
                ai_chats: self.ai.history.clone(),
                nav_collapsed: self.nav_collapsed,
                skipped_version: self.upd.skipped.clone(),
            },
        );
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.screenshot_step(&ctx);
        self.rescue_window(&ctx);
        for tab in &mut self.tabs {
            if let Tab::Sql(t) = tab {
                if let Some((name, ms)) = finish_sql(t, &mut self.conns, &mut self.history) {
                    self.status = format!("Last query on {name}: {}", fmt_dur(ms));
                    self.last_ms = Some(ms);
                }
            }
        }
        // Give back connections of queries whose tab was closed.
        let conns = &mut self.conns;
        self.orphans.retain(|r| {
            let got = match r.rx.try_recv() {
                Ok((conn, _)) => Some(Some(conn)),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
            };
            let Some(conn) = got else { return true };
            if let Some(c) = conns.iter_mut().find(|c| c.id == r.conn_id) {
                c.busy = false;
                match conn {
                    Some(conn) if c.schemas.is_some() => c.live = Some(conn),
                    Some(_) => {}
                    None => c.schemas = None,
                }
            }
            false
        });
        if !self.orphans.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        let mut actions = vec![];
        self.global_keys(&ctx, &mut actions);

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui, &mut actions));
        self.update_banner(ui);
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                let live = self.conns.iter().filter(|c| c.live.is_some()).count();
                ui.label(RichText::new(format!("● {live} connected")).color(if live > 0 { ux::ok() } else { ux::muted() }));
                ui.separator();
                ui.add(egui::Label::new(&self.status).truncate());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("⌨ F1").on_hover_text("Keyboard shortcuts").clicked() {
                        self.show_shortcuts = true;
                    }
                    ui.label(RichText::new(format!("Fetch size: {}", self.max_rows)).weak());
                    if let Some(ms) = self.last_ms {
                        ui.separator();
                        dur_badge(ui, ms);
                        ui.label(RichText::new("Last query").weak());
                    }
                });
            });
        });
        // The sidebar slides between the full navigator and a slim strip of icons.
        let before = self.nav_collapsed;
        let mut expanded = !before;
        egui::Panel::show_switched(
            ui,
            &mut expanded,
            egui::Panel::left("nav_rail").resizable(false).exact_size(44.0),
            egui::Panel::left("navigator").resizable(true).default_size(290.0).min_size(180.0),
            |ui, open| {
                if open {
                    self.navigator(ui, &mut actions);
                } else {
                    self.nav_rail(ui, &mut actions);
                }
            },
        );
        self.nav_collapsed = sidebar_collapsed(before, self.nav_collapsed, expanded);
        self.ai_poll(&ctx);
        if self.ai.open {
            egui::Panel::right("ai").resizable(true).default_size(380.0).min_size(260.0).show(ui, |ui| {
                self.ai_panel(ui, &mut actions);
            });
        }
        egui::CentralPanel::default().show(ui, |ui| self.editor_area(ui, &mut actions));
        if let Some(g) = self.active_grid_mut() {
            if std::mem::take(&mut g.view_req) {
                self.show_viewer = true;
            }
        }
        self.value_viewer(&ctx);
        self.snippet_window(&ctx);

        self.dialogs(&ctx, &mut actions);
        self.shortcuts_window(&ctx);
        self.command_palette(&ctx, &mut actions);
        self.exit_guard(ui);
        for a in actions {
            self.apply(a);
        }
        // New status messages also pop up briefly in the corner.
        if self.status != self.last_status {
            self.last_status = self.status.clone();
            if !self.status.is_empty() && self.shot.is_none() {
                ux::notify(self.status.clone(), ux::looks_like_error(&self.status));
            }
        }
        ux::draw_toasts(&ctx);
    }
}

impl App {
    /// Closing the window with uncommitted manual-commit changes asks what to do with them
    /// (the server would silently roll them back otherwise).
    fn exit_guard(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let open: Vec<(u64, String, usize)> =
            self.conns.iter().filter(|c| c.tx_open).map(|c| (c.id, c.cfg.name.clone(), c.tx_count)).collect();
        let closing = ctx.input(|i| i.viewport().close_requested());
        if closing && !self.allow_close && !open.is_empty() && self.shot.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.exit_prompt = true;
        }
        if !self.exit_prompt {
            return;
        }
        if open.is_empty() {
            self.exit_prompt = false;
            return;
        }
        let mut choice: Option<Option<bool>> = None; // Some(Some(commit)) = finish and close, Some(None) = stay
        let modal = egui::Modal::new(ui.make_persistent_id("exit_guard")).show(&ctx, |ui| {
            ui.set_max_width(480.0);
            ui.heading("Uncommitted changes");
            ui.label("These connections have changes that are not committed yet:");
            for (_, name, n) in &open {
                ui.label(RichText::new(format!("● {name}: {n} pending change(s)")).color(ux::accent()));
            }
            ui.label("If you close without committing, the database throws them away.");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button(RichText::new("✔ Commit all and close").color(ux::ok())).clicked() {
                    choice = Some(Some(true));
                }
                if ui.button(RichText::new("↩ Roll back all and close").color(ux::err())).clicked() {
                    choice = Some(Some(false));
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(None);
                }
            });
        });
        if modal.should_close() && choice.is_none() {
            choice = Some(None);
        }
        match choice {
            Some(Some(commit)) => {
                let mut failed = vec![];
                for (id, name, _) in &open {
                    if let Some(c) = self.conn_mut(*id) {
                        if let Err(e) = c.end_tx(commit) {
                            failed.push(format!("{name}: {e}"));
                        }
                    }
                }
                self.exit_prompt = false;
                if failed.is_empty() {
                    self.allow_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    self.status = format!("Not closing — {}", failed.join("; "));
                }
            }
            Some(None) => self.exit_prompt = false,
            None => {}
        }
    }

    /// If the app was closed while minimized, the saved window is 0×0 and off-screen
    /// (Windows parks minimized windows at -32000). Put it back to a normal size and place.
    fn rescue_window(&mut self, ctx: &egui::Context) {
        if self.window_checked >= 5 {
            return;
        }
        self.window_checked += 1;
        let (inner, outer) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().outer_rect));
        let Some(inner) = inner else { return };
        let off_screen = outer.is_some_and(|o| o.min.x < -10_000.0 || o.min.y < -10_000.0);
        if inner.width() < 400.0 || inner.height() < 300.0 || off_screen {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(1360.0, 840.0)));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(80.0, 60.0)));
        }
        self.window_checked = 5;
    }

    fn screenshot_step(&mut self, ctx: &egui::Context) {
        let Some(s) = self.shot.as_mut() else { return };
        s.frame += 1;
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        ctx.request_repaint();
        if s.frame >= 120 && !s.requested {
            s.requested = true;
            let slot = s.image.clone();
            let c2 = ctx.clone();
            ctx.request_screenshot(move |img| {
                *slot.lock().unwrap() = Some(img);
                c2.request_repaint();
            });
        }
        let img = s.image.lock().unwrap().take();
        if let Some(img) = img {
            let [w, h] = img.size;
            let bytes: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_array()).collect();
            if let Some(buf) = image::RgbaImage::from_raw(w as u32, h as u32, bytes) {
                if let Some(dir) = s.path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if let Err(e) = buf.save(&s.path) {
                    eprintln!("could not save screenshot: {e}");
                }
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let cur_conn = self.current_conn();
        let item = |text: &str, keys: &str| egui::Button::new(text).shortcut_text(keys);
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.add(item("➕ New connection…", "")).clicked() {
                    actions.push(Action::NewConn);
                }
                if ui.add(item("📝 New SQL script", "Ctrl+T")).clicked() {
                    actions.push(Action::NewSql(cur_conn, String::new(), false));
                }
                if ui.add_enabled(!self.tabs.is_empty(), item("✖ Close tab", "Ctrl+W")).clicked() {
                    actions.push(Action::CloseTab(self.active));
                }
                ui.separator();
                if ui.button("Exit").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Database", |ui| {
                ui.add_enabled_ui(cur_conn.is_some(), |ui| {
                    let id = cur_conn.unwrap_or(0);
                    if ui.button("🔌 Connect").clicked() {
                        actions.push(Action::Connect(id));
                    }
                    if ui.button("⏏ Disconnect").clicked() {
                        actions.push(Action::Disconnect(id));
                    }
                    if ui.button("🔄 Refresh").clicked() {
                        actions.push(Action::Refresh(id));
                    }
                    if ui.button("✏ Edit connection…").clicked() {
                        actions.push(Action::EditConn(id));
                    }
                    ui.separator();
                    let c = self.conns.iter().find(|c| c.id == id);
                    let open = c.is_some_and(|c| c.tx_open);
                    if ui.add_enabled(open, egui::Button::new("✔ Commit")).clicked() {
                        actions.push(Action::EndTx(id, true));
                    }
                    if ui.add_enabled(open, egui::Button::new("↩ Rollback")).clicked() {
                        actions.push(Action::EndTx(id, false));
                    }
                    let mut auto = c.is_some_and(|c| c.auto_commit);
                    if ui.add_enabled(!open, egui::Checkbox::new(&mut auto, "Auto-commit")).changed() {
                        actions.push(Action::SetAutoCommit(id, auto));
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Rows per fetch");
                    ui.add(egui::DragValue::new(&mut self.max_rows).range(10..=100_000).speed(10));
                });
            });
            ui.menu_button("View", |ui| {
                let mut dark = self.dark;
                ui.horizontal(|ui| {
                    ui.label("Theme");
                    ui.selectable_value(&mut dark, true, "🌙 Dark");
                    ui.selectable_value(&mut dark, false, "☀ Light");
                });
                if dark != self.dark {
                    self.set_theme(ui.ctx(), dark);
                }
                ui.separator();
                ui.checkbox(&mut self.ai.open, "🤖 AI Assistant");
                ui.checkbox(&mut self.show_history, "🕘 Query history");
                ui.checkbox(&mut self.show_viewer, "🔍 Value viewer");
                ui.checkbox(&mut self.show_snippets, "⭐ Snippets in the left panel");
                let mut side = !self.nav_collapsed;
                if ui.checkbox(&mut side, "Sidebar   (Ctrl+B)").changed() {
                    self.nav_collapsed = !side;
                }
                ui.separator();
                let zoom = ui.ctx().zoom_factor();
                ui.horizontal(|ui| {
                    ui.label(format!("Zoom {:.0}%", zoom * 100.0));
                    if ui.small_button("−").on_hover_text("Ctrl + minus").clicked() {
                        ui.ctx().set_zoom_factor((zoom - 0.1).max(0.5));
                    }
                    if ui.small_button("+").on_hover_text("Ctrl + plus").clicked() {
                        ui.ctx().set_zoom_factor((zoom + 0.1).min(3.0));
                    }
                    if ui.small_button("100%").clicked() {
                        ui.ctx().set_zoom_factor(1.0);
                    }
                });
            });
            ui.menu_button("Help", |ui| {
                if ui.add(item("⌨ Keyboard shortcuts", "F1")).clicked() {
                    self.show_shortcuts = true;
                }
                if ui.add(item("🔎 Command palette", "Ctrl+K")).clicked() {
                    self.palette = Some((String::new(), 0));
                }
                ui.separator();
                if ui.add_enabled(self.upd.checking.is_none(), egui::Button::new("⬆ Check for updates…")).clicked() {
                    self.start_update_check(ui.ctx(), true);
                    ui.close();
                }
                if ui.add(item("About", &format!("v{}", env!("CARGO_PKG_VERSION")))).clicked() {
                    self.show_about = true;
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let icon = if self.dark { "☀" } else { "🌙" };
                if ui.button(icon).on_hover_text("Switch light / dark theme").clicked() {
                    let d = !self.dark;
                    self.set_theme(ui.ctx(), d);
                }
                let search = egui::Button::new(RichText::new("🔎  Search tables, snippets, commands…   Ctrl+K").weak())
                    .min_size(egui::vec2(300.0, 0.0));
                if ui.add(search).clicked() {
                    self.palette = Some((String::new(), 0));
                }
            });
        });
        ui.add_space(2.0);
        // Toolbar: grouped actions on the left, the open tab's connection on the right.
        ui.horizontal(|ui| {
            if ui.button("➕ Connection").on_hover_text("New database connection").clicked() {
                actions.push(Action::NewConn);
            }
            if ui.button("📝 New script").on_hover_text("Open a new SQL editor (Ctrl+T)").clicked() {
                actions.push(Action::NewSql(cur_conn, String::new(), false));
            }
            if ui.add_enabled(cur_conn.is_some(), egui::Button::new("🔄 Refresh")).on_hover_text("Reload tables and columns").clicked() {
                actions.push(Action::Refresh(cur_conn.unwrap_or(0)));
            }
            ui.separator();
            if ui
                .selectable_label(self.ai.open, "🤖 AI Assistant")
                .on_hover_text("Chat with your local Claude Code about your data and queries")
                .clicked()
            {
                self.ai.open = !self.ai.open;
            }
            if ui.selectable_label(self.show_history, "🕘 History").clicked() {
                self.show_history = !self.show_history;
            }
            if ui.selectable_label(self.show_viewer, "🔍 Value").on_hover_text("Value viewer for the selected cell").clicked() {
                self.show_viewer = !self.show_viewer;
            }
            // Transaction controls for the connection of the open tab.
            if let Some(c) = cur_conn.and_then(|id| self.conns.iter().find(|c| c.id == id)) {
              ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Right to left: Rollback, Commit, pending, modes, name, badge.
                let id = c.id;
                if c.tx_open {
                    let enabled = !c.busy;
                    if ui.add_enabled(enabled, egui::Button::new(RichText::new("↩ Rollback").color(ux::err()))).clicked() {
                        actions.push(Action::EndTx(id, false));
                    }
                    if ui.add_enabled(enabled, egui::Button::new(RichText::new("✔ Commit").color(ux::ok()))).clicked() {
                        actions.push(Action::EndTx(id, true));
                    }
                    ui.label(RichText::new(format!("● {} pending", c.tx_count)).strong().color(ux::accent()))
                        .on_hover_text("Changes made in this transaction are not saved until you commit");
                }
                let locked = c.tx_open || c.busy;
                ui.add_enabled_ui(!locked, |ui| {
                    if ui
                        .selectable_label(!c.auto_commit, "🔒 Manual")
                        .on_hover_text("Manual commit: changes stay in a transaction until you press Commit (or Rollback)")
                        .on_disabled_hover_text("Commit or roll back first")
                        .clicked()
                    {
                        actions.push(Action::SetAutoCommit(id, false));
                    }
                    if ui
                        .selectable_label(c.auto_commit, "⚡ Auto")
                        .on_hover_text("Auto-commit: every statement is saved to the database immediately")
                        .on_disabled_hover_text("Commit or roll back first")
                        .clicked()
                    {
                        actions.push(Action::SetAutoCommit(id, true));
                    }
                });
                ui.label(RichText::new(&c.cfg.name).strong());
                env_badge(ui, c.cfg.env);
              });
            }
        });
    }

    /// Shown when no tab is open: quick actions, connections and tips.
    fn welcome(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height().min(900.0) * 0.08 + 20.0);
                ui.label(RichText::new("🗄").size(46.0));
                ui.label(RichText::new(APP_NAME).size(28.0).strong());
                ui.label(RichText::new("Explore, query and edit your databases").weak());
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    // Centre the three buttons.
                    let w = 3.0 * 190.0 + 16.0;
                    ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
                    let big = |t: &str| egui::Button::new(RichText::new(t).size(15.0)).min_size(egui::vec2(190.0, 44.0));
                    if ui.add(big("➕  New connection")).clicked() {
                        actions.push(Action::NewConn);
                    }
                    if ui.add_enabled(!self.conns.is_empty(), big("📝  New SQL script")).clicked() {
                        actions.push(Action::NewSql(self.current_conn(), String::new(), false));
                    }
                    if ui.add(big("🔎  Search  (Ctrl+K)")).clicked() {
                        self.palette = Some((String::new(), 0));
                    }
                });
                ui.add_space(24.0);
                if !self.conns.is_empty() {
                    ui.label(RichText::new("Your connections").strong());
                    ui.add_space(4.0);
                    for c in &self.conns {
                        egui::Frame::group(ui.style()).inner_margin(egui::Margin::symmetric(12, 6)).show(ui, |ui| {
                            ui.set_width(520.0);
                            ui.horizontal(|ui| {
                                env_badge(ui, c.cfg.env);
                                ui.label(RichText::new(&c.cfg.name).strong());
                                ui.label(RichText::new(c.cfg.kind.label()).weak().small());
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.button("📝 New script").clicked() {
                                        actions.push(Action::NewSql(Some(c.id), String::new(), false));
                                    }
                                });
                            });
                        });
                    }
                    ui.add_space(20.0);
                }
                ui.label(RichText::new("Tips").strong());
                for (keys, what) in SHORTCUTS.iter().take(6) {
                    ui.horizontal(|ui| {
                        ui.add_space(((ui.available_width() - 420.0) / 2.0).max(0.0));
                        ui.add_sized([150.0, 18.0], egui::Label::new(RichText::new(*keys).monospace().color(ux::accent())));
                        ui.label(RichText::new(*what).weak());
                    });
                }
            });
        });
    }

    fn set_theme(&mut self, ctx: &egui::Context, dark: bool) {
        self.dark = dark;
        ux::apply(ctx, dark);
    }


    fn current_conn(&self) -> Option<u64> {
        self.tabs.get(self.active).and_then(Tab::conn).or(self.conns.first().map(|c| c.id))
    }

    fn navigator(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui.selectable_label(!self.show_snippets, RichText::new("🗄 Navigator").strong()).clicked() {
                self.show_snippets = false;
            }
            if ui.selectable_label(self.show_snippets, format!("⭐ Snippets ({})", self.snippets.len())).clicked() {
                self.show_snippets = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("◀").on_hover_text("Hide the sidebar (Ctrl+B)").clicked() {
                    self.nav_collapsed = true;
                }
            });
        });
        let hint = if self.show_snippets { "🔍 Filter snippets…" } else { "🔍 Filter tables…" };
        ui.horizontal(|ui| {
            // Buttons on the right, the filter takes the rest.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !self.show_snippets {
                    if ui.small_button("➕").on_hover_text("New connection").clicked() {
                        actions.push(Action::NewConn);
                    }
                    if ui.small_button("⬆").on_hover_text("Collapse all").clicked() {
                        self.nav_force = Some(false);
                    }
                    if ui.small_button("⬇").on_hover_text("Expand all (connected databases)").clicked() {
                        self.nav_force = Some(true);
                    }
                }
                ui.add(egui::TextEdit::singleline(&mut self.nav_filter).hint_text(hint).desired_width(f32::INFINITY));
            });
        });
        if self.show_snippets {
            ui.separator();
            self.snippets_list(ui, actions);
            return;
        }
        ui.separator();
        let filter = self.nav_filter.to_lowercase();
        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
            if self.conns.is_empty() {
                ui.label(RichText::new("No connections yet.").weak());
                if ui.button("Create a connection").clicked() {
                    actions.push(Action::NewConn);
                }
            }
            // Expand / collapse all applies for this one frame.
            let force = self.nav_force.take();
            for c in &mut self.conns {
                conn_tree(ui, c, &filter, actions, force);
            }
        });
    }

    /// The slim strip shown while the sidebar is collapsed.
    fn nav_rail(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.add_space(6.0);
        ui.vertical_centered(|ui| {
            let big = |t: &str| egui::Button::new(RichText::new(t).size(16.0)).frame(false).min_size(egui::vec2(32.0, 32.0));
            if ui.add(big("▶")).on_hover_text("Show the sidebar (Ctrl+B)").clicked() {
                self.nav_collapsed = false;
            }
            ui.separator();
            if ui.add(big("🗄")).on_hover_text("Database navigator").clicked() {
                self.nav_collapsed = false;
                self.show_snippets = false;
            }
            if ui.add(big("⭐")).on_hover_text(format!("Snippets ({})", self.snippets.len())).clicked() {
                self.nav_collapsed = false;
                self.show_snippets = true;
            }
            if ui.add(big("🔎")).on_hover_text("Search tables, snippets, commands (Ctrl+K)").clicked() {
                self.palette = Some((String::new(), 0));
            }
            if ui.add(big("➕")).on_hover_text("New connection").clicked() {
                actions.push(Action::NewConn);
            }
            // Connection lights: green = connected, red = error.
            ui.separator();
            for c in &self.conns {
                let (dot, color) = match (c.live.is_some(), c.error.is_some()) {
                    (true, _) => ("●", ux::ok()),
                    (false, true) => ("●", ux::err()),
                    _ => ("○", ux::muted()),
                };
                let r = ui.add(egui::Button::new(RichText::new(dot).color(color)).frame(false));
                if r.on_hover_text(format!("{} — {}", c.cfg.name, c.cfg.env.label())).clicked() {
                    actions.push(Action::NewSql(Some(c.id), String::new(), false));
                }
            }
        });
    }

    fn editor_area(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        if self.tabs.is_empty() {
            self.welcome(ui, actions);
            return;
        }
        egui::ScrollArea::horizontal().id_salt("tabs").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for i in 0..self.tabs.len() {
                    let title = self.tabs[i].title(&self.conns);
                    // Tabs on Test / Production connections take that connection's colour.
                    let conn = self.tabs[i].conn();
                    let env = conn.and_then(|id| self.conns.iter().find(|c| c.id == id)).map(|c| c.cfg.env);
                    let title = match env {
                        Some(e @ (db::Env::Test | db::Env::Production)) => {
                            RichText::new(format!("{title} · {}", e.tag())).color(env_color(e))
                        }
                        _ => RichText::new(title),
                    };
                    // A real tab: rounded top, accent line under the active one, quiet × to close.
                    let active = self.active == i;
                    let top = egui::CornerRadius { nw: 7, ne: 7, sw: 0, se: 0 };
                    let resp = ui.add(egui::Button::selectable(active, title).corner_radius(top).min_size(egui::vec2(0.0, 28.0)));
                    if active {
                        let r = resp.rect;
                        ui.painter().line_segment([r.left_bottom(), r.right_bottom()], egui::Stroke::new(2.5, ux::accent()));
                    }
                    if resp.clicked() {
                        self.active = i;
                    }
                    let close = ui
                        .add(egui::Button::new(RichText::new("×").size(15.0).color(ux::muted())).frame(false))
                        .on_hover_text("Close (Ctrl+W, or middle-click the tab)");
                    if resp.middle_clicked() || close.clicked() {
                        actions.push(Action::CloseTab(i));
                    }
                    ui.add_space(8.0);
                }
                if ui.add(egui::Button::new(RichText::new("➕").size(13.0)).frame(false)).on_hover_text("New SQL script (Ctrl+T)").clicked() {
                    actions.push(Action::NewSql(self.current_conn(), String::new(), false));
                }
            });
        });
        ui.separator();
        let max_rows = self.max_rows;
        let names: Vec<(u64, String)> = self.conns.iter().map(|c| (c.id, c.cfg.name.clone())).collect();
        let active = self.active;
        let Some(tab) = self.tabs.get_mut(active) else { return };
        match tab {
            Tab::Sql(t) => sql_editor(ui, t, &mut self.conns, &names, max_rows, active, actions),
            Tab::Table(t) => match self.conns.iter_mut().find(|c| c.id == t.conn) {
                Some(c) => table_editor(ui, t, c, max_rows, actions),
                None => {
                    ui.label("This connection was deleted.");
                }
            },
            Tab::Er(d) => {
                if let Some(table) = d.ui(ui) {
                    actions.push(Action::OpenTable(d.conn, d.schema.clone(), table, false));
                }
            }
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if let Some(id) = self.confirm_delete {
            let name = self.conns.iter().find(|c| c.id == id).map(|c| c.cfg.name.clone()).unwrap_or_default();
            let mut close = false;
            egui::Window::new("Delete connection").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("Delete the connection \"{name}\"? The database itself is not touched."));
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        self.conns.retain(|c| c.id != id);
                        self.tabs.retain(|t| !matches!(t, Tab::Table(t) if t.conn == id));
                        self.active = self.active.min(self.tabs.len().saturating_sub(1));
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
            if close {
                self.confirm_delete = None;
            }
        }

        if let Some(d) = self.dialog.as_mut() {
            let mut close = false;
            let mut save = false;
            let title = if d.id.is_some() { "Edit connection" } else { "New connection" };
            egui::Window::new(title).collapsible(false).resizable(false).default_width(440.0).show(ctx, |ui| {
                connection_form(ui, &mut d.cfg);
                if let Some(t) = &d.test {
                    ui.add_space(4.0);
                    match t {
                        Ok(m) => ui.colored_label(ux::ok(), m),
                        Err(e) => ui.colored_label(ux::err(), e),
                    };
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Test connection").clicked() {
                        let start = Instant::now();
                        d.test = Some(Conn::open(&d.cfg).and_then(|mut c| c.schemas()).map(|s| {
                            format!("Connected in {} ms — {} schema(s) found.", start.elapsed().as_millis(), s.len())
                        }));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.button(RichText::new("Save").strong()).clicked() {
                            save = true;
                        }
                    });
                });
            });
            let pending = self.dialog.as_ref().and_then(|d| d.id).is_some_and(|id| {
                self.conns.iter().any(|c| c.id == id && (c.tx_open || c.busy))
            });
            if save && pending {
                // Saving reconnects, which would throw away uncommitted changes.
                if let Some(d) = self.dialog.as_mut() {
                    d.test = Some(Err("Commit or roll back the open transaction (or wait for the running query) before changing this connection.".into()));
                }
            } else if save {
                let d = self.dialog.take().unwrap();
                match d.id {
                    Some(id) => {
                        if let Some(c) = self.conn_mut(id) {
                            c.auto_commit = d.cfg.auto_commit;
                            c.cfg = d.cfg;
                            c.disconnect();
                            c.error = None;
                        }
                    }
                    None => {
                        let id = self.add_conn(d.cfg);
                        actions.push(Action::Connect(id));
                    }
                }
            } else if close {
                self.dialog = None;
            }
        }

        if self.show_history {
            let mut open = true;
            egui::Window::new("Query history").open(&mut open).default_size([560.0, 360.0]).show(ctx, |ui| {
                if self.history.is_empty() {
                    ui.label(RichText::new("Nothing run yet.").weak());
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for h in self.history.iter().rev() {
                        ui.horizontal(|ui| {
                            ui.colored_label(if h.ok { ux::ok() } else { ux::err() }, if h.ok { "✔" } else { "✖" });
                            ui.label(RichText::new(fmt_dur(h.ms)).weak());
                            ui.label(RichText::new(&h.conn).color(ux::accent()));
                            let one_line: String = h.sql.split_whitespace().collect::<Vec<_>>().join(" ");
                            if ui.link(RichText::new(one_line).monospace()).on_hover_text("Open in a new SQL editor").clicked() {
                                let id = self.conns.iter().find(|c| c.cfg.name == h.conn).map(|c| c.id);
                                actions.push(Action::NewSql(id, h.sql.clone() + ";\n", false));
                            }
                        });
                    }
                });
            });
            self.show_history = open;
        }

        if self.show_about {
            egui::Window::new("About").collapsible(false).open(&mut self.show_about).show(ctx, |ui| {
                ui.heading(APP_NAME);
                ui.label(RichText::new(format!("Version {}", env!("CARGO_PKG_VERSION"))).strong().color(ux::accent()));
                ui.label("A database manager written in Rust.");
                ui.label("SQLite, PostgreSQL and MySQL / MariaDB.");
            });
        }
    }
}

fn connection_form(ui: &mut egui::Ui, cfg: &mut ConnConfig) {
    egui::Grid::new("conn_form").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
        ui.label("Database type");
        let before = cfg.kind;
        egui::ComboBox::from_id_salt("kind").selected_text(cfg.kind.label()).show_ui(ui, |ui| {
            for k in Kind::ALL {
                ui.selectable_value(&mut cfg.kind, k, k.label());
            }
        });
        if before != cfg.kind {
            cfg.port = cfg.kind.default_port();
            cfg.user = match cfg.kind {
                Kind::MySql => "root".into(),
                Kind::Postgres => "postgres".into(),
                Kind::Sqlite => String::new(),
            };
            cfg.database = if cfg.kind == Kind::Postgres { "postgres".into() } else { String::new() };
        }
        ui.end_row();
        ui.label("Connection name");
        ui.text_edit_singleline(&mut cfg.name);
        ui.end_row();
        ui.label("Environment");
        ui.horizontal(|ui| {
            let before = cfg.env;
            for e in db::Env::ALL {
                let text = RichText::new(e.label()).color(env_color(e));
                ui.selectable_value(&mut cfg.env, e, text);
            }
            // Production defaults to manual commit; Development and Test to auto-commit.
            if before != cfg.env {
                cfg.auto_commit = cfg.env != db::Env::Production;
            }
        });
        ui.end_row();
        ui.label("Commit mode");
        ui.horizontal(|ui| {
            ui.radio_value(&mut cfg.auto_commit, true, "Auto-commit");
            ui.radio_value(&mut cfg.auto_commit, false, "Manual commit");
        });
        ui.end_row();
        if cfg.env == db::Env::Production && cfg.auto_commit {
            ui.label("");
            ui.colored_label(ux::accent(), "⚠ Production with auto-commit: every change is saved immediately.");
            ui.end_row();
        }
        if cfg.kind == Kind::Sqlite {
            ui.label("Database file");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut cfg.path).desired_width(220.0));
                if ui.button("Open…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("SQLite", &["db", "sqlite", "sqlite3", "db3"])
                        .add_filter("All files", &["*"])
                        .pick_file()
                    {
                        cfg.path = p.to_string_lossy().into();
                    }
                }
                if ui.button("New…").on_hover_text("Create a new empty database file").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("SQLite", &["db"]).save_file() {
                        cfg.path = p.to_string_lossy().into();
                    }
                }
            });
            ui.end_row();
        } else {
            ui.label("Host");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut cfg.host).desired_width(200.0));
                ui.label("Port");
                ui.add(egui::DragValue::new(&mut cfg.port).range(1..=65535));
            });
            ui.end_row();
            ui.label("Database");
            ui.text_edit_singleline(&mut cfg.database);
            ui.end_row();
            ui.label("Username");
            ui.text_edit_singleline(&mut cfg.user);
            ui.end_row();
            ui.label("Password");
            ui.add(egui::TextEdit::singleline(&mut cfg.password).password(true));
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut cfg.save_password, "Save password");
            ui.end_row();
        }
    });
}

// ---------------------------------------------------------------- navigator tree

fn conn_tree(ui: &mut egui::Ui, c: &mut ConnEntry, filter: &str, actions: &mut Vec<Action>, force: Option<bool>) {
    let id = c.id;
    let dot = if c.live.is_some() { "🟢" } else if c.error.is_some() { "🔴" } else { "⚪" };
    let icon = match c.cfg.kind {
        Kind::Sqlite => "🗄",
        Kind::Postgres => "🐘",
        Kind::MySql => "🐬",
    };
    let pending = if c.tx_open { format!("  ● {} pending", c.tx_count) } else { String::new() };
    let label = match c.cfg.env {
        db::Env::Development => RichText::new(format!("{dot} {icon} {}{pending}", c.cfg.name)),
        e => RichText::new(format!("{dot} {icon} {}  [{}]{pending}", c.cfg.name, e.tag())).color(env_color(e)),
    };
    let header = egui::CollapsingHeader::new(label)
        .id_salt(("conn", id))
        .default_open(c.live.is_some())
        // "Expand all" only opens connected databases, so it never starts slow connection attempts.
        .open(force.filter(|open| !open || c.live.is_some()))
        .show(ui, |ui| {
            if c.busy {
                ui.label(RichText::new("⏳ running a query…").weak().small());
            } else if c.live.is_none() && c.error.is_none() {
                c.connect();
            }
            if let Some(e) = &c.error {
                ui.colored_label(ux::err(), e);
                ui.horizontal(|ui| {
                    if ui.small_button("Connect").clicked() {
                        c.error = None;
                    }
                    if ui.small_button("Edit…").clicked() {
                        actions.push(Action::EditConn(id));
                    }
                });
                return;
            }
            let schemas = c.schemas.clone().unwrap_or_default();
            for s in schemas {
                if c.cfg.kind == Kind::Sqlite {
                    schema_body(ui, c, &s, filter, actions, force);
                    continue;
                }
                let resp = egui::CollapsingHeader::new(format!("📁 {s}"))
                    .id_salt(("schema", id, &s))
                    .default_open(false)
                    .open(force)
                    .show(ui, |ui| schema_body(ui, c, &s, filter, actions, force));
                resp.header_response.context_menu(|ui| {
                    if ui.button("📝 New SQL script").clicked() {
                        actions.push(Action::NewSql(Some(id), String::new(), false));
                        ui.close();
                    }
                    if ui.button("🗺 ER diagram").clicked() {
                        actions.push(Action::OpenEr(id, s.clone()));
                        ui.close();
                    }
                    if ui.button("Copy name").clicked() {
                        ui.ctx().copy_text(s.clone());
                        ui.close();
                    }
                });
            }
        });
    header.header_response.context_menu(|ui| {
        if c.live.is_some() {
            if ui.button("⏏ Disconnect").clicked() {
                actions.push(Action::Disconnect(id));
                ui.close();
            }
        } else if ui.button("🔌 Connect").clicked() {
            actions.push(Action::Connect(id));
            ui.close();
        }
        if ui.button("🔄 Refresh").clicked() {
            actions.push(Action::Refresh(id));
            ui.close();
        }
        if ui.button("📝 New SQL script").clicked() {
            actions.push(Action::NewSql(Some(id), String::new(), false));
            ui.close();
        }
        // Main schema: SQLite's only one, else "public" / the database's own, else the first.
        let main_schema = c.schemas.as_ref().and_then(|s| {
            s.iter().find(|x| *x == "main" || *x == "public" || **x == c.cfg.database).or(s.first()).cloned()
        });
        if let Some(s) = main_schema {
            if ui.button(format!("🗺 ER diagram ({s})")).clicked() {
                actions.push(Action::OpenEr(id, s));
                ui.close();
            }
        }
        ui.separator();
        if ui.button("✏ Edit connection…").clicked() {
            actions.push(Action::EditConn(id));
            ui.close();
        }
        if ui.button("🗑 Delete connection").clicked() {
            actions.push(Action::DeleteConn(id));
            ui.close();
        }
    });
    header.header_response.on_hover_text(match c.cfg.kind {
        Kind::Sqlite => c.cfg.path.clone(),
        _ => format!("{} — {}@{}:{}/{}", c.cfg.kind.label(), c.cfg.user, c.cfg.host, c.cfg.port, c.cfg.database),
    });
}

fn schema_body(ui: &mut egui::Ui, c: &mut ConnEntry, schema: &str, filter: &str, actions: &mut Vec<Action>, force: Option<bool>) {
    if !c.tables.contains_key(schema) {
        let Some(live) = c.live.as_mut() else { return };
        match live.tables(schema) {
            Ok(t) => {
                c.tables.insert(schema.to_string(), t);
            }
            Err(e) => {
                ui.colored_label(ux::err(), e);
                return;
            }
        }
    }
    let all = c.tables[schema].clone();
    let (views, tables): (Vec<_>, Vec<_>) =
        all.into_iter().filter(|(n, _)| n.to_lowercase().contains(filter)).partition(|t| t.1);
    for (label, list, is_view) in [("Tables", tables, false), ("Views", views, true)] {
        if list.is_empty() && is_view {
            continue;
        }
        egui::CollapsingHeader::new(format!("{label} ({})", list.len()))
            .id_salt((c.id, schema, label))
            .default_open(true)
            .open(force)
            .show(ui, |ui| {
                for (t, _) in list {
                    table_node(ui, c, schema, &t, is_view, actions, force);
                }
            });
    }
}

fn table_node(
    ui: &mut egui::Ui,
    c: &mut ConnEntry,
    schema: &str,
    table: &str,
    view: bool,
    actions: &mut Vec<Action>,
    force: Option<bool>,
) {
    let id = c.id;
    let resp = egui::CollapsingHeader::new(format!("{} {table}", if view { "👁" } else { "▦" }))
        .id_salt(("table", id, schema, table))
        .default_open(false)
        .open(force.filter(|open| !open))
        .show(ui, |ui| {
            let key = (schema.to_string(), table.to_string());
            if !c.columns.contains_key(&key) {
                if let Some(Ok(cols)) = c.live.as_mut().map(|l| l.columns(schema, table)) {
                    c.columns.insert(key.clone(), cols);
                }
            }
            for col in c.columns.get(&key).map(|v| v.as_slice()).unwrap_or(&[]) {
                ui.horizontal(|ui| {
                    ui.label(if col.primary_key { "🔑" } else { "•" });
                    ui.label(&col.name);
                    ui.label(RichText::new(&col.data_type).weak().small());
                });
            }
        });
    let h = resp.header_response;
    if h.double_clicked() {
        actions.push(Action::OpenTable(id, schema.into(), table.into(), view));
    }
    let qualified = c.cfg.kind.qualified(schema, table);
    h.on_hover_text("Double-click to open").context_menu(|ui| {
        if ui.button("▦ Open data").clicked() {
            actions.push(Action::OpenTable(id, schema.into(), table.into(), view));
            ui.close();
        }
        if ui.button("📝 SELECT in new script").clicked() {
            actions.push(Action::NewSql(Some(id), format!("SELECT * FROM {qualified};\n"), true));
            ui.close();
        }
        if ui.button("Count rows").clicked() {
            actions.push(Action::NewSql(Some(id), format!("SELECT COUNT(*) FROM {qualified};\n"), true));
            ui.close();
        }
        if ui.button("Copy name").clicked() {
            ui.ctx().copy_text(qualified.clone());
            ui.close();
        }
    });
}

// ---------------------------------------------------------------- SQL editor

use format::KEYWORDS;

fn sql_layout(text: &str) -> egui::text::LayoutJob {
    use egui::text::{LayoutJob, TextFormat};
    let font = egui::FontId::monospace(editor::FONT_SIZE);
    let mut job = LayoutJob::default();
    let syn = ux::syntax();
    const FUNCTIONS: &[&str] = &["COUNT", "SUM", "AVG", "MIN", "MAX", "ROUND", "COALESCE", "CAST"];
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let color = match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                syn[4]
            }
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                i = (i + 1).min(b.len());
                if q == b'\'' { syn[1] } else { syn[2] }
            }
            ch if ch.is_ascii_digit() => {
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                    i += 1;
                }
                syn[3]
            }
            ch if ch.is_ascii_alphabetic() || ch == b'_' => {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                let w = text[start..i].to_ascii_uppercase();
                // A word right before "(" is a function call (VS Code colours those yellow).
                let call = b.get(i) == Some(&b'(');
                if call && (FUNCTIONS.contains(&w.as_str()) || !KEYWORDS.contains(&w.as_str())) {
                    syn[6]
                } else if KEYWORDS.contains(&w.as_str()) {
                    syn[0]
                } else {
                    syn[5]
                }
            }
            _ => {
                // Advance one whole UTF-8 character.
                i += text[i..].chars().next().map_or(1, char::len_utf8);
                syn[5]
            }
        };
        job.append(&text[start..i], 0.0, TextFormat { font_id: font.clone(), color, ..Default::default() });
    }
    job
}

fn sql_editor(
    ui: &mut egui::Ui,
    t: &mut SqlTab,
    conns: &mut [ConnEntry],
    names: &[(u64, String)],
    max_rows: usize,
    tab_index: usize,
    actions: &mut Vec<Action>,
) {
    let mut run: Option<bool> = None;
    let mut explain = false;
    if ui.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::Enter)) {
        run = Some(false);
    }
    if ui.input_mut(|i| i.consume_key(Modifiers::ALT, Key::X)) {
        run = Some(true);
    }
    let mut format = ui.input_mut(|i| i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::F));
    ui.horizontal_wrapped(|ui| {
        if let Some(r) = t.running.as_mut() {
            // Keep the timer ticking while the database works in the background.
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            let label = if r.cancelled { "Cancelling…" } else { "⏹ Cancel" };
            if ui.add_enabled(!r.cancelled, egui::Button::new(label)).on_hover_text("Stop the running query").clicked() {
                r.cancel.cancel();
                r.cancelled = true;
            }
            ui.spinner();
            ui.label(format!("Running… {:.1} s", r.started.elapsed().as_secs_f32()));
        } else {
            if ui.button("▶ Execute").on_hover_text("Run the statement under the cursor (Ctrl+Enter)").clicked() {
                run = Some(false);
            }
            if ui.button("⏩ Run script").on_hover_text("Run every statement (Alt+X)").clicked() {
                run = Some(true);
            }
            if ui.button("📊 Explain").on_hover_text("Show how the database will run the statement under the cursor").clicked() {
                explain = true;
            }
            ui.checkbox(&mut t.explain_analyze, "Analyze")
                .on_hover_text("Really run the query to measure it (only for queries that just read data)");
        }
        ui.separator();
        if ui.button("✨ Format").on_hover_text("Tidy up the SQL (Ctrl+Shift+F)").clicked() {
            format = true;
        }
        if ui.button("⭐ Save snippet").on_hover_text("Save the statement under the cursor for later").clicked() {
            if let Some(s) = current_statement(t) {
                actions.push(Action::SaveSnippet(s));
            }
        }
        ui.separator();
        ui.label("Connection:");
        let cur = t.conn.and_then(|id| names.iter().find(|n| n.0 == id)).map(|n| n.1.clone());
        egui::ComboBox::from_id_salt(("sqlconn", tab_index))
            .selected_text(cur.unwrap_or_else(|| "<none>".into()))
            .show_ui(ui, |ui| {
                for (id, n) in names {
                    ui.selectable_value(&mut t.conn, Some(*id), n);
                }
            });
        if let Some(c) = t.conn.and_then(|id| conns.iter().find(|c| c.id == id)) {
            env_badge(ui, c.cfg.env);
            ui.label(RichText::new(if c.auto_commit { "auto-commit" } else { "manual commit" }).weak().small());
        }
        ui.separator();
        if ui.button("🗑 Clear").clicked() {
            t.text.clear();
        }
    });

    if let Some(script) = run {
        match t.conn.and_then(|id| conns.iter_mut().find(|c| c.id == id)) {
            Some(c) => start_sql(&ui.ctx().clone(), t, c, max_rows, script),
            None => {
                t.log.push((false, "Pick a connection for this script first.".into()));
                t.show_log = true;
            }
        }
    }
    if format && !t.text.trim().is_empty() {
        t.text = format::format_sql(&t.text);
        t.cursor = t.cursor.min(t.text.chars().count());
    }
    if explain {
        match (t.conn.and_then(|id| conns.iter_mut().find(|c| c.id == id)), current_statement(t)) {
            (Some(c), Some(stmt)) => start_explain(&ui.ctx().clone(), t, c, stmt),
            _ => {
                t.log.push((false, "Pick a connection and put the cursor on a statement to explain.".into()));
                t.show_log = true;
            }
        }
    }

    // "Run on Production?" — shown until the person decides.
    if let Some(stmts) = t.confirm.clone() {
        let c = t.conn.and_then(|id| conns.iter().find(|c| c.id == id));
        let name = c.map(|c| c.cfg.name.clone()).unwrap_or_default();
        let manual = c.is_some_and(|c| !c.auto_commit);
        let mut choice = None;
        let modal = egui::Modal::new(ui.make_persistent_id(("confirm_prod", tab_index))).show(ui.ctx(), |ui| {
            ui.set_max_width(560.0);
            ui.horizontal(|ui| {
                env_badge(ui, db::Env::Production);
                ui.heading("Run on Production?");
            });
            ui.label(format!("These statements may change data or structure on \"{name}\":"));
            egui::Frame::new().fill(ux::code_bg()).inner_margin(6.0).corner_radius(4.0).show(ui, |ui| {
                egui::ScrollArea::vertical().max_height(200.0).show(ui, |ui| {
                    for s in stmts.iter().filter(|s| !db::is_read_only(s)).take(10) {
                        let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
                        ui.add(egui::Label::new(sql_layout(&one)).wrap());
                    }
                });
            });
            ui.label(
                RichText::new(if manual {
                    "Manual commit is on: nothing is permanent until you press Commit."
                } else {
                    "Auto-commit is on: changes are saved immediately and can't be rolled back."
                })
                .color(if manual { ux::ok() } else { ux::accent() }),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let run = egui::Button::new(RichText::new("Run on Production").strong().color(Color32::WHITE))
                    .fill(env_color(db::Env::Production));
                if ui.add(run).clicked() {
                    choice = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(false);
                }
            });
        });
        if modal.should_close() && choice.is_none() {
            choice = Some(false); // Escape or a click outside cancels.
        }
        match choice {
            Some(true) => {
                t.confirm = None;
                if let Some(c) = t.conn.and_then(|id| conns.iter_mut().find(|c| c.id == id)) {
                    spawn_queries(&ui.ctx().clone(), t, c, stmts, max_rows, None);
                }
            }
            Some(false) => {
                t.confirm = None;
                t.log.push((true, "Cancelled: nothing was run on Production.".into()));
                t.show_log = true;
            }
            None => {}
        }
    }

    let kind = t.conn.and_then(|id| conns.iter().find(|c| c.id == id)).map_or(Kind::Postgres, |c| c.cfg.kind);
    if !t.results.is_empty() || !t.log.is_empty() || t.plan.is_some() {
        let h = ui.available_height();
        let fetch_more = egui::Panel::bottom(("results", tab_index))
            .resizable(true)
            .default_size(h * 0.58)
            .min_size(120.0)
            .show(ui, |ui| results_panel(ui, t, tab_index, max_rows, kind))
            .inner;
        if let Some((i, sql, limit)) = fetch_more {
            if let Some(c) = t.conn.and_then(|id| conns.iter_mut().find(|c| c.id == id)) {
                spawn_queries(&ui.ctx().clone(), t, c, vec![sql], limit, Some(i));
            }
        }
    }
    // Autocomplete keys, taken before the text box sees them.
    let ctx = ui.ctx().clone();
    let focused = t.edit_id.is_some_and(|id| ctx.memory(|m| m.has_focus(id)));
    let force = focused && ui.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::Space));
    if let (Some(ac), true) = (t.ac.as_mut(), focused) {
        let n = ac.items.len();
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            ac.sel = (ac.sel + 1) % n;
        }
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
            ac.sel = (ac.sel + n - 1) % n;
        }
        let sel = ac.sel;
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::Tab)) {
            apply_completion(&ctx, t, sel);
        } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            t.ac = None;
        }
    }

    let env = t.conn.and_then(|id| conns.iter().find(|c| c.id == id)).map(|c| c.cfg.env);
    // Status line under the editor, like VS Code's: position, selection, indentation, language.
    egui::Panel::bottom(("editor_status", tab_index)).show(ui, |ui| {
        ui.horizontal(|ui| {
            let (line, col) = editor::line_col(&t.text, t.cursor);
            ui.label(RichText::new(format!("Ln {line}, Col {col}")).small());
            let selected = t.cursor.abs_diff(t.anchor);
            if selected > 0 {
                ui.label(RichText::new(format!("({selected} selected)")).small().weak());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new("SQL").small().weak());
                ui.separator();
                ui.label(RichText::new("Spaces: 4").small().weak());
                ui.separator();
                ui.label(RichText::new(format!("{} lines", t.text.split('\n').count())).small().weak());
            });
        });
    });
    let area = ui.available_rect_before_wrap();
    let out = editor::show(ui, ("sqltext", tab_index), &mut t.text, &sql_layout);
    // A coloured frame reminds which kind of server this script talks to.
    if let Some(e @ (db::Env::Test | db::Env::Production)) = env {
        ui.painter().rect_stroke(area, 2.0, egui::Stroke::new(2.0, env_color(e)), egui::StrokeKind::Inside);
    }
    t.cursor = out.cursor;
    t.anchor = out.anchor;
    t.edit_id = Some(out.id);
    let (changed, caret, has_focus) = (out.changed, out.caret, out.focused);

    if changed || force {
        // Only suggest while typing a word (or after `alias.`), or when asked with Ctrl+Space.
        let typing = t.text[..t.text.char_indices().nth(t.cursor).map_or(t.text.len(), |(b, _)| b)]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.');
        t.ac = match t.conn.and_then(|id| conns.iter_mut().find(|c| c.id == id)) {
            Some(c) if typing || force => build_completions(&t.text, t.cursor, c, force).map(|(start, items)| Ac {
                start,
                at: t.cursor,
                items,
                sel: 0,
                pos: caret,
                hovered: false,
            }),
            _ => None,
        };
    } else if t.ac.as_ref().is_some_and(|a| a.at != t.cursor || (!has_focus && !a.hovered)) {
        t.ac = None;
    }

    if let (Some(ac), Some(id)) = (t.ac.as_ref(), t.edit_id) {
        let mut clicked = None;
        let area = egui::Area::new(id.with("autocomplete")).order(egui::Order::Foreground).fixed_pos(ac.pos + egui::vec2(0.0, 2.0)).show(
            &ctx,
            |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(240.0);
                    for (i, (word, kind)) in ac.items.iter().enumerate() {
                        let color = match *kind {
                            "table" | "view" => ux::accent(),
                            "column" => ux::info(),
                            "schema" => ux::ok(),
                            _ => ux::syntax()[0],
                        };
                        let resp = ui
                            .horizontal(|ui| {
                                let r = ui.selectable_label(i == ac.sel, RichText::new(word).monospace());
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.label(RichText::new(*kind).small().color(color));
                                });
                                r
                            })
                            .inner;
                        if resp.clicked() {
                            clicked = Some(i);
                        }
                    }
                    ui.label(RichText::new("↑↓ choose · Enter/Tab insert · Esc close").small().weak());
                });
            },
        );
        // Clicking the list takes focus from the editor on mouse-down; keep the list until the click lands.
        let hovered = area.response.contains_pointer();
        if let Some(ac) = t.ac.as_mut() {
            ac.hovered = hovered;
        }
        if let Some(i) = clicked {
            apply_completion(&ctx, t, i);
        }
    }
}

/// Replace the word at the cursor with the chosen suggestion.
fn apply_completion(ctx: &egui::Context, t: &mut SqlTab, idx: usize) {
    let Some(ac) = t.ac.take() else { return };
    let Some((word, _)) = ac.items.get(idx) else { return };
    let end = t.text.char_indices().nth(t.cursor).map_or(t.text.len(), |(b, _)| b);
    if ac.start > end || !t.text.is_char_boundary(ac.start) {
        return;
    }
    t.text.replace_range(ac.start..end, word);
    t.cursor = t.text[..ac.start].chars().count() + word.chars().count();
    if let Some(id) = t.edit_id {
        let mut st = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
        st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(t.cursor))));
        st.store(ctx, id);
        ctx.memory_mut(|m| m.request_focus(id));
    }
}

/// Column names of a table, loaded once and cached.
fn cached_columns(c: &mut ConnEntry, schema: &str, table: &str) -> Vec<String> {
    let key = (schema.to_string(), table.to_string());
    if !c.columns.contains_key(&key) {
        if let Some(Ok(cols)) = c.live.as_mut().map(|l| l.columns(schema, table)) {
            c.columns.insert(key.clone(), cols);
        }
    }
    c.columns.get(&key).map(|v| v.iter().map(|c| c.name.clone()).collect()).unwrap_or_default()
}

/// Suggestions for the word at `cursor` (a char index): (byte where the word starts, [(text, kind)]).
fn build_completions(
    text: &str,
    cursor: usize,
    c: &mut ConnEntry,
    force: bool,
) -> Option<(usize, Vec<(String, &'static str)>)> {
    let cb = text.char_indices().nth(cursor).map_or(text.len(), |(b, _)| b);
    let cx = complete::context(text, cb);
    if cx.prefix.is_empty() && cx.qualifier.is_none() && !force {
        return None;
    }
    if !c.connect() {
        return None;
    }
    // ponytail: loads table lists for every schema once; fine for typical databases, slow with thousands of schemas.
    let schemas = c.schemas.clone().unwrap_or_default();
    for s in &schemas {
        if !c.tables.contains_key(s) {
            if let Some(Ok(t)) = c.live.as_mut().map(|l| l.tables(s)) {
                c.tables.insert(s.clone(), t);
            }
        }
    }
    let all: Vec<(String, String, bool)> = c
        .tables
        .iter()
        .flat_map(|(s, ts)| ts.iter().map(move |(t, v)| (s.clone(), t.clone(), *v)))
        .collect();
    let find = |name: &str| all.iter().find(|(_, t, _)| t.eq_ignore_ascii_case(name)).cloned();
    let refs = complete::table_refs(text);
    let mut cands: Vec<(String, &'static str)> = vec![];

    if let Some(q) = &cx.qualifier {
        let table = refs
            .iter()
            .find(|(t, a)| a.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(q)) || t.eq_ignore_ascii_case(q))
            .map(|(t, _)| t.clone())
            .unwrap_or_else(|| q.clone());
        if let Some((s, t, _)) = find(&table) {
            cands.extend(cached_columns(c, &s, &t).into_iter().map(|n| (n, "column")));
        }
        if let Some(s) = schemas.iter().find(|s| s.eq_ignore_ascii_case(q)) {
            cands.extend(all.iter().filter(|x| &x.0 == s).map(|x| (x.1.clone(), if x.2 { "view" } else { "table" })));
        }
    } else {
        let tables = all.iter().map(|x| (x.1.clone(), if x.2 { "view" } else { "table" }));
        if cx.wants_table {
            cands.extend(tables);
            if c.cfg.kind != Kind::Sqlite {
                cands.extend(schemas.iter().map(|s| (s.clone(), "schema")));
            }
        } else {
            for (t, _) in &refs {
                if let Some((s, t, _)) = find(t) {
                    cands.extend(cached_columns(c, &s, &t).into_iter().map(|n| (n, "column")));
                }
            }
            cands.extend(tables);
            // Keywords follow the case the person is typing in.
            let lower = cx.prefix.chars().any(|ch| ch.is_lowercase());
            cands.extend(KEYWORDS.iter().map(|k| (if lower { k.to_lowercase() } else { k.to_string() }, "keyword")));
        }
    }
    let items = complete::rank(&cands, &cx.prefix, 12);
    (!items.is_empty()).then_some((cx.start, items))
}

/// Returns (result tab, statement, new row limit) when the person asks for more rows.
fn results_panel(
    ui: &mut egui::Ui,
    t: &mut SqlTab,
    tab_index: usize,
    page: usize,
    kind: Kind,
) -> Option<(usize, String, usize)> {
    let mut fetch_more = None;
    let on_grid = !t.show_log && !t.show_plan;
    ui.horizontal(|ui| {
        for (i, (name, g)) in t.results.iter().enumerate() {
            let time = g.elapsed_ms.map(|ms| format!(" · {}", fmt_dur(ms))).unwrap_or_default();
            let label = format!("▦ {name} ({}{}){time}", g.res.rows.len(), if g.res.truncated { "+" } else { "" });
            if ui.selectable_label(on_grid && t.active == i, label).clicked() {
                t.active = i;
                t.show_log = false;
                t.show_plan = false;
            }
        }
        if t.plan.is_some() && ui.selectable_label(t.show_plan && !t.show_log, "📊 Plan").clicked() {
            t.show_plan = true;
            t.show_log = false;
        }
        if ui.selectable_label(t.show_log || (t.results.is_empty() && !t.show_plan), "📜 Output").clicked() {
            t.show_log = true;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let (true, Some((_, g))) = (on_grid, t.results.get_mut(t.active)) {
                // INSERT statements need a table name: the first table the query reads, else a placeholder.
                let table = g
                    .source
                    .as_ref()
                    .and_then(|(sql, _)| complete::table_refs(sql).into_iter().next())
                    .map(|(name, _)| kind.ident(&name))
                    .unwrap_or_else(|| "my_table".into());
                export_menu(ui, g, kind, &table);
                if ui.button("🔍 Value").on_hover_text("Show the selected cell in full (long text, pretty JSON)").clicked() {
                    g.view_req = true;
                }
                // More rows exist: run it again with a bigger limit. The database still stops early,
                // so this stays cheap. Only for read-only statements, so nothing is written twice.
                if let (true, Some((sql, limit))) = (g.res.truncated, &g.source) {
                    if db::is_read_only(sql) {
                        let next = limit.saturating_add(page);
                        let btn = egui::Button::new(format!("⬇ Fetch next {page}"));
                        if ui.add_enabled(t.running.is_none(), btn).on_hover_text("Load more rows of this result").clicked() {
                            fetch_more = Some((t.active, sql.clone(), next));
                        }
                    }
                }
            }
        });
    });
    ui.separator();
    // Footer like a status line: response time, rows, and the statement it belongs to.
    egui::Panel::bottom(("result_footer", tab_index)).show(ui, |ui| {
        ui.horizontal(|ui| {
            if let (true, Some(p)) = (t.show_plan && !t.show_log, &t.plan) {
                ui.label(RichText::new(if p.analyze { "Measured plan (EXPLAIN ANALYZE)" } else { "Estimated plan" }).weak());
                ui.separator();
                let one: String = p.sql.split_whitespace().collect::<Vec<_>>().join(" ");
                ui.add(egui::Label::new(RichText::new(one).monospace().weak()).truncate());
                return;
            }
            let shown = if t.show_log { None } else { t.results.get(t.active) };
            match (shown, t.last_ms) {
                (Some((_, g)), _) if g.elapsed_ms.is_some() => {
                    ui.label(RichText::new("Response time").weak());
                    dur_badge(ui, g.elapsed_ms.unwrap_or_default());
                    ui.separator();
                    let more = if g.res.truncated { "+" } else { "" };
                    ui.label(format!("{}{more} row(s) fetched", g.res.rows.len()));
                    if let Some((sql, _)) = &g.source {
                        ui.separator();
                        let one: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                        ui.add(egui::Label::new(RichText::new(one).monospace().weak()).truncate());
                    }
                }
                (_, Some(ms)) => {
                    ui.label(RichText::new("Response time").weak());
                    dur_badge(ui, ms);
                }
                _ => {}
            }
        });
    });
    if let (false, true, Some(p)) = (t.show_log, t.show_plan, &t.plan) {
        plan_ui(ui, p);
    } else if t.show_log || t.results.is_empty() {
        egui::ScrollArea::vertical().auto_shrink(false).stick_to_bottom(true).show(ui, |ui| {
            for (ok, line) in &t.log {
                ui.colored_label(if *ok { ui.visuals().text_color() } else { ux::err() }, line);
            }
        });
    } else if let Some((_, g)) = t.results.get_mut(t.active) {
        if let Some(c) = grid_ui(ui, g, false, ("res", tab_index, t.active)) {
            g.sort = match g.sort {
                Some((p, true)) if p == c => Some((c, false)),
                Some((p, false)) if p == c => None,
                _ => Some((c, true)),
            };
        }
    }
    fetch_more
}

/// Rows as shown (sorted, with unsaved edits), for exporting.
fn grid_rows(g: &Grid) -> export::Rows {
    g.order().into_iter().map(|r| (0..g.res.columns.len()).map(|c| g.value(r, c).clone()).collect()).collect()
}

/// "⬇ Export" menu: CSV, Excel, JSON, SQL INSERT. `table` is used in the INSERT statements.
fn export_menu(ui: &mut egui::Ui, g: &Grid, kind: Kind, table: &str) {
    ui.menu_button("⬇ Export", |ui| {
        let save = |ext: &str, label: &str| {
            rfd::FileDialog::new().add_filter(label, &[ext]).set_file_name(format!("export.{ext}")).save_file()
        };
        let n = g.res.rows.len();
        // Tell the person how it went with a pop-up (the menu itself closes).
        let report = |r: Result<(), String>, p: &std::path::Path| match r {
            Ok(()) => ux::notify(format!("Exported {n} rows to {}", p.file_name().map_or_else(|| p.display().to_string(), |f| f.to_string_lossy().into())), false),
            Err(e) => ux::notify(format!("Export failed: {e}"), true),
        };
        let write = |p: &std::path::Path, s: String| std::fs::write(p, s).map_err(|e| e.to_string());
        if ui.button("CSV (.csv)").clicked() {
            if let Some(p) = save("csv", "CSV") {
                report(write(&p, g.to_csv()), &p);
            }
            ui.close();
        }
        if ui.button("Excel (.xlsx)").clicked() {
            if let Some(p) = save("xlsx", "Excel") {
                report(export::to_xlsx(&g.res.columns, &grid_rows(g), &p), &p);
            }
            ui.close();
        }
        if ui.button("JSON (.json)").clicked() {
            if let Some(p) = save("json", "JSON") {
                report(write(&p, export::to_json(&g.res.columns, &grid_rows(g))), &p);
            }
            ui.close();
        }
        if ui.button("SQL INSERT statements (.sql)").clicked() {
            if let Some(p) = save("sql", "SQL") {
                report(write(&p, export::to_inserts(&g.res.columns, &grid_rows(g), kind, table)), &p);
            }
            ui.close();
        }
        ui.separator();
        if ui.button("📋 Copy as INSERT statements").clicked() {
            ui.ctx().copy_text(export::to_inserts(&g.res.columns, &grid_rows(g), kind, table));
            ux::notify(format!("Copied {n} rows as INSERT statements"), false);
            ui.close();
        }
        if ui.button("📋 Copy as JSON").clicked() {
            ui.ctx().copy_text(export::to_json(&g.res.columns, &grid_rows(g)));
            ux::notify(format!("Copied {n} rows as JSON"), false);
            ui.close();
        }
        ui.label(RichText::new(format!("{} rows as shown (sort and unsaved edits included)", g.res.rows.len())).weak().small());
    });
}

/// The EXPLAIN plan as an indented tree with cost (or time) bars — red is where the work goes.
fn plan_ui(ui: &mut egui::Ui, p: &PlanView) {
    let use_time = p.analyze && p.root.max_time() > 0.0;
    let max = if use_time { p.root.max_time() } else { p.root.max_cost() };
    // SQLite plans carry no numbers: no bars then.
    let bars = max > 0.0;
    egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
        fn row(ui: &mut egui::Ui, n: &plan::PlanNode, depth: usize, max: f64, use_time: bool, bars: bool) {
            let value = if use_time { n.time_ms } else { n.cost };
            ui.horizontal(|ui| {
                ui.add_space(depth as f32 * 22.0);
                ui.label(RichText::new(if depth == 0 { "◆" } else { "└" }).weak());
                // Bar: how much of the whole this step costs.
                if bars {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(110.0, 12.0), Sense::hover());
                    ui.painter().rect_filled(rect, 3.0, ui.visuals().widgets.inactive.bg_fill);
                    if let Some(v) = value {
                        let f = (v / max).clamp(0.0, 1.0) as f32;
                        let color = if f > 0.66 { ux::err() } else if f > 0.33 { ux::accent() } else { ux::ok() };
                        let mut bar = rect;
                        bar.set_width((rect.width() * f).max(2.0));
                        ui.painter().rect_filled(bar, 3.0, color);
                    }
                }
                ui.label(RichText::new(&n.label).strong());
                // Reading every row of a table is the classic slow spot.
                let l = n.label.to_ascii_uppercase();
                let full_scan = l.starts_with("SEQ SCAN") || l.starts_with("FULL TABLE SCAN") || (l.starts_with("SCAN ") && !l.contains("INDEX"));
                if full_scan {
                    ui.label(RichText::new("⚠ reads the whole table").small().color(ux::accent()))
                        .on_hover_text("Fine for small tables; on big ones an index on the filtered columns usually helps");
                }
                let mut facts = vec![];
                if let Some(t) = n.time_ms {
                    facts.push(fmt_dur(t));
                }
                if let Some(c) = n.cost {
                    facts.push(format!("cost {c:.1}"));
                }
                if let Some(r) = n.rows {
                    facts.push(format!("{r:.0} rows"));
                }
                if !facts.is_empty() {
                    ui.label(RichText::new(facts.join(" · ")).weak());
                }
            });
            for d in &n.detail {
                ui.horizontal(|ui| {
                    ui.add_space(depth as f32 * 22.0 + if bars { 140.0 } else { 24.0 });
                    ui.label(RichText::new(d).monospace().small().color(ux::info()));
                });
            }
            for c in &n.children {
                row(ui, c, depth + 1, max, use_time, bars);
            }
        }
        ui.label(
            RichText::new(if !bars {
                "Steps the database takes, top to bottom."
            } else if use_time {
                "Bars show measured time per step (red = slowest)."
            } else {
                "Bars show the database's cost estimate per step (red = most expensive)."
            })
            .weak()
            .small(),
        );
        row(ui, &p.root, 0, max, use_time, bars);
    });
}

// ---------------------------------------------------------------- grid

/// Draw a result grid. Returns the column whose header was clicked.
fn grid_ui(ui: &mut egui::Ui, g: &mut Grid, editable: bool, id: impl std::hash::Hash + std::fmt::Debug + Copy) -> Option<usize> {
    if g.res.columns.is_empty() {
        ui.label(RichText::new("No columns.").weak());
        return None;
    }
    let order = g.order();
    let ncols = g.res.columns.len();
    let widths: Vec<f32> = (0..ncols)
        .map(|c| {
            let longest = order
                .iter()
                .take(50)
                .map(|&r| g.value(r, c).as_deref().map_or(6, |s| s.chars().count()))
                .max()
                .unwrap_or(0);
            ((longest.max(g.res.columns[c].len() + 3) as f32) * 7.5 + 16.0).clamp(60.0, 320.0)
        })
        .collect();
    let row_h = 22.0;
    let id_salt = id;
    let sel = g.sel;
    let mut clicked_header = None;
    let mut new_sel = None;
    let mut start_edit = None;
    let mut commit: Option<(usize, usize, Option<String>)> = None;
    let mut cancel_edit = false;
    let mut delete_row = None;
    let mut view_at = None;
    let mut overlays: Vec<(egui::Rect, bool)> = vec![];
    egui::ScrollArea::horizontal().id_salt((id, "h")).auto_shrink(false).show(ui, |ui| {
        let mut tb = TableBuilder::new(ui)
            .id_salt(id_salt)
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .auto_shrink(false)
            .max_scroll_height(f32::INFINITY)
            .column(Column::exact(48.0));
        for w in &widths {
            tb = tb.column(Column::initial(*w).at_least(40.0).clip(true));
        }
        tb.header(row_h + 2.0, |mut h| {
            h.col(|ui| {
                ui.label(RichText::new("#").weak());
            });
            for (c, name) in g.res.columns.iter().enumerate() {
                let arrow = match g.sort {
                    Some((p, asc)) if p == c => {
                        if asc { " ⬆" } else { " ⬇" }
                    }
                    _ => "",
                };
                let (_, resp) = h.col(|ui| {
                    ui.label(RichText::new(format!("{name}{arrow}")).strong());
                });
                if resp.on_hover_text("Click to sort").clicked() {
                    clicked_header = Some(c);
                }
            }
        })
        .body(|body| {
            body.rows(row_h, order.len(), |mut row| {
                let r = order[row.index()];
                row.set_selected(sel.is_some_and(|s| s.0 == r));
                let deleted = g.deleted.contains(&r);
                let inserted = g.inserted.contains(&r);
                row.col(|ui| {
                    let mark = if deleted { " ✖" } else if inserted { " ➕" } else { "" };
                    ui.label(RichText::new(format!("{}{mark}", r + 1)).weak().small());
                });
                for c in 0..ncols {
                    let editing_here = matches!(&g.editing, Some((er, ec, _)) if *er == r && *ec == c);
                    let changed = g.changed.contains_key(&(r, c));
                    let (rect, resp) = row.col(|ui| {
                        if editing_here {
                            if let Some((_, _, buf)) = g.editing.as_mut() {
                                let te = ui.add(egui::TextEdit::singleline(buf).desired_width(f32::INFINITY));
                                te.request_focus();
                                if ui.input(|i| i.key_pressed(Key::Escape)) {
                                    cancel_edit = true;
                                } else if te.lost_focus() {
                                    commit = Some((r, c, Some(buf.clone())));
                                }
                            }
                            return;
                        }
                        let text = match g.value(r, c) {
                            None => RichText::new("[NULL]").italics().color(ux::muted()),
                            Some(s) => RichText::new(
                                s.chars().take(300).map(|ch| if ch == '\n' { '⏎' } else { ch }).collect::<String>(),
                            ),
                        };
                        let text = if deleted { text.strikethrough().color(ux::err()) } else { text };
                        // Numbers line up on the right, like in a spreadsheet.
                        let numeric = g.value(r, c).as_deref().is_some_and(|s| !s.is_empty() && s.len() < 40 && s.parse::<f64>().is_ok());
                        if numeric {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add(egui::Label::new(text).truncate().selectable(false));
                            });
                        } else {
                            ui.add(egui::Label::new(text).truncate().selectable(false));
                        }
                    });
                    if changed || inserted {
                        overlays.push((rect, false));
                    }
                    if sel == Some((r, c)) {
                        overlays.push((rect, true));
                    }
                    if resp.clicked() {
                        new_sel = Some((r, c));
                    }
                    if resp.double_clicked() && editable && !deleted {
                        start_edit = Some((r, c));
                    } else if resp.double_clicked() {
                        view_at = Some((r, c));
                    }
                    resp.context_menu(|ui| {
                        if ui.button("🔍 View value").clicked() {
                            view_at = Some((r, c));
                            ui.close();
                        }
                        if ui.button("Copy value").clicked() {
                            ui.ctx().copy_text(g.value(r, c).clone().unwrap_or_default());
                            ui.close();
                        }
                        if editable {
                            if ui.button("✏ Edit").clicked() {
                                start_edit = Some((r, c));
                                ui.close();
                            }
                            if ui.button("Set NULL").clicked() {
                                commit = Some((r, c, None));
                                ui.close();
                            }
                            if ui.button(if deleted { "Undo delete" } else { "🗑 Delete row" }).clicked() {
                                delete_row = Some(r);
                                ui.close();
                            }
                        }
                    });
                }
            });
        });
        // Changed cells get a warm tint, the selected cell an outline.
        let painter = ui.painter().clone();
        for (rect, outline) in overlays {
            if outline {
                painter.rect_stroke(rect.shrink(1.0), 0.0, egui::Stroke::new(1.5, ux::accent()), egui::StrokeKind::Inside);
            } else {
                painter.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(222, 165, 60, 45));
            }
        }
    });

    if let Some(s) = new_sel {
        g.sel = Some(s);
    }
    if let Some(s) = view_at {
        g.sel = Some(s);
        g.view_req = true;
    }
    if cancel_edit {
        g.editing = None;
    }
    if let Some((r, c, v)) = commit {
        if v == g.res.rows[r][c] {
            g.changed.remove(&(r, c));
        } else {
            g.changed.insert((r, c), v);
        }
        g.editing = None;
    }
    if let Some((r, c)) = start_edit {
        g.editing = Some((r, c, g.value(r, c).clone().unwrap_or_default()));
        g.sel = Some((r, c));
    }
    if let Some(r) = delete_row {
        if !g.deleted.remove(&r) {
            g.deleted.insert(r);
        }
    }
    // Ctrl+C copies the selected cell when no text field has focus.
    if g.editing.is_none() && ui.ctx().memory(|m| m.focused().is_none()) {
        if let Some((r, c)) = g.sel {
            if ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy))) {
                ui.ctx().copy_text(g.value(r, c).clone().unwrap_or_default());
            }
        }
    }
    clicked_header
}

// ---------------------------------------------------------------- table editor

fn table_editor(ui: &mut egui::Ui, t: &mut TableTab, c: &mut ConnEntry, max_rows: usize, actions: &mut Vec<Action>) {
    let kind = c.cfg.kind;
    let q = kind.qualified(&t.schema, &t.table);
    if c.error.as_deref() == Some("Disconnected.") {
        c.error = None;
    }
    if c.busy {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("A query from a SQL script is running on this connection. This view continues when it finishes.");
        });
        return;
    }
    if !c.connect() {
        ui.colored_label(ux::err(), c.error.clone().unwrap_or_default());
        return;
    }
    // Manual commit (or a transaction the person opened): table edits join it instead of committing.
    let manual = (!c.auto_commit || c.tx_open).then_some(c.tx_open);
    let mut pending = None;
    let live = c.live.as_mut().unwrap();
    if t.cols.is_none() {
        match live.columns(&t.schema, &t.table) {
            Ok(cols) => t.cols = Some(cols),
            Err(e) => t.error = Some(e),
        }
    }
    let pk: Vec<String> = t.cols.iter().flatten().filter(|c| c.primary_key).map(|c| c.name.clone()).collect();
    let editable = !t.view && !pk.is_empty();

    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("{} {}", if t.view { "👁" } else { "▦" }, q)).strong().color(ux::accent()));
        ui.label(RichText::new(c.cfg.name.as_str()).weak());
        ui.separator();
        ui.selectable_value(&mut t.sub, Sub::Properties, "Properties");
        ui.selectable_value(&mut t.sub, Sub::Data, "Data");
        ui.selectable_value(&mut t.sub, Sub::Ddl, "DDL");
    });
    ui.separator();

    match t.sub {
        Sub::Properties => properties_ui(ui, t.cols.as_deref().unwrap_or(&[])),
        Sub::Ddl => {
            if t.ddl.is_none() {
                t.ddl = Some(live.ddl(&t.schema, &t.table).unwrap_or_else(|e| format!("-- {e}")));
            }
            let ddl = t.ddl.clone().unwrap_or_default();
            ui.horizontal(|ui| {
                if ui.button("📋 Copy").clicked() {
                    ui.ctx().copy_text(ddl.clone());
                }
                if ui.button("📝 Open in SQL editor").clicked() {
                    actions.push(Action::NewSql(Some(t.conn), ddl.clone(), false));
                }
            });
            // Same editor as the SQL scripts, read-only.
            editor::show(ui, ("ddl", t.conn, &t.schema, &t.table), &mut ddl.as_str(), &sql_layout);
        }
        Sub::Data => pending = data_ui(ui, t, live, kind, &q, &pk, editable, max_rows, manual),
    }
    if let Some(n) = pending {
        c.tx_open = true;
        c.tx_count += n;
    }
}

fn properties_ui(ui: &mut egui::Ui, cols: &[ColumnInfo]) {
    TableBuilder::new(ui)
        .striped(true)
        .resizable(true)
        .auto_shrink(false)
        .column(Column::exact(36.0))
        .column(Column::initial(200.0))
        .column(Column::initial(180.0))
        .column(Column::initial(80.0))
        .column(Column::initial(70.0))
        .column(Column::remainder())
        .header(24.0, |mut h| {
            for name in ["#", "Column", "Data type", "Not null", "Key", "Default"] {
                h.col(|ui| {
                    ui.strong(name);
                });
            }
        })
        .body(|mut body| {
            for (i, col) in cols.iter().enumerate() {
                body.row(22.0, |mut row| {
                    row.col(|ui| {
                        ui.label(RichText::new((i + 1).to_string()).weak());
                    });
                    row.col(|ui| {
                        ui.label(&col.name);
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(&col.data_type).color(ux::info()));
                    });
                    row.col(|ui| {
                        ui.label(if col.nullable { "" } else { "✔" });
                    });
                    row.col(|ui| {
                        ui.label(if col.primary_key { "🔑 PK" } else { "" });
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(col.default.clone().unwrap_or_default()).weak());
                    });
                });
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn data_ui(
    ui: &mut egui::Ui,
    t: &mut TableTab,
    live: &mut Conn,
    kind: Kind,
    q: &str,
    pk: &[String],
    editable: bool,
    max_rows: usize,
    manual: Option<bool>,
) -> Option<usize> {
    let mut reload = std::mem::take(&mut t.reload);
    let mut save = false;
    ui.horizontal(|ui| {
        ui.label("WHERE");
        let f = ui.add(
            egui::TextEdit::singleline(&mut t.filter)
                .hint_text("filter, e.g.  status = 'pending'")
                .desired_width(320.0)
                .font(egui::TextStyle::Monospace),
        );
        if f.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            t.page = 0;
            reload = true;
        }
        if ui.button("Apply").clicked() {
            t.page = 0;
            reload = true;
        }
        if ui.button("🔄").on_hover_text("Reload").clicked() {
            reload = true;
        }
        ui.separator();
        let dirty = t.grid.as_ref().is_some_and(Grid::dirty);
        ui.add_enabled_ui(editable, |ui| {
            if ui.button("➕ Add row").clicked() {
                if let Some(g) = t.grid.as_mut() {
                    g.res.rows.push(vec![None; g.res.columns.len()]);
                    let r = g.res.rows.len() - 1;
                    g.inserted.insert(r);
                    g.sel = Some((r, 0));
                }
            }
            if ui.button("🗑 Delete row").clicked() {
                if let Some(g) = t.grid.as_mut() {
                    if let Some((r, _)) = g.sel {
                        if g.inserted.contains(&r) && r + 1 == g.res.rows.len() {
                            g.inserted.remove(&r);
                            g.res.rows.pop();
                            g.changed.retain(|k, _| k.0 != r);
                            g.sel = None;
                        } else if !g.deleted.remove(&r) {
                            g.deleted.insert(r);
                        }
                    }
                }
            }
        });
        if ui.add_enabled(dirty, egui::Button::new(RichText::new("💾 Save").strong())).clicked() {
            save = true;
        }
        if ui.add_enabled(dirty, egui::Button::new("↩ Cancel")).clicked() {
            reload = true;
        }
        if let Some(g) = t.grid.as_mut() {
            ui.separator();
            export_menu(ui, g, kind, q);
            if ui.button("🔍 Value").on_hover_text("Show the selected cell in full (long text, pretty JSON)").clicked() {
                g.view_req = true;
            }
        }
    });
    let mut pending = None;
    if save {
        if let Some(g) = t.grid.as_ref() {
            let r = save_changes(live, kind, q, pk, g, manual);
            match (r, manual) {
                (Ok(n), None) => {
                    t.msg = format!("Saved {n} change(s).");
                    t.error = None;
                    reload = true;
                }
                (Ok(n), Some(_)) => {
                    t.msg = format!("{n} change(s) written but NOT committed — press Commit in the toolbar to keep them.");
                    t.error = None;
                    reload = true;
                    pending = Some(n);
                }
                (Err(e), None) => t.error = Some(format!("Save failed, nothing was changed: {e}")),
                (Err(e), Some(open)) => {
                    t.error = Some(format!("Save failed, this save was undone: {e}"));
                    // A transaction may have been opened for it; keep the toolbar's Commit/Rollback visible.
                    if !open {
                        pending = Some(0);
                    }
                }
            }
        }
    }
    if reload || (t.grid.is_none() && t.error.is_none()) {
        let mut sql = format!("SELECT * FROM {q}");
        if !t.filter.trim().is_empty() {
            sql += &format!(" WHERE {}", t.filter.trim());
        }
        if let Some((col, asc)) = &t.order {
            sql += &format!(" ORDER BY {} {}", kind.ident(col), if *asc { "ASC" } else { "DESC" });
        }
        sql += &format!(" LIMIT {} OFFSET {}", max_rows + 1, t.page * max_rows);
        let start = Instant::now();
        match live.query(&sql, max_rows) {
            Ok(r) => {
                if !save {
                    t.msg = format!("{} row(s) fetched in {}", r.rows.len(), fmt_dur(start.elapsed().as_secs_f64() * 1000.0));
                    t.error = None;
                }
                let mut g = Grid::new(r);
                g.client_sort = false;
                g.sort =
                    t.order.as_ref().and_then(|(n, asc)| g.res.columns.iter().position(|c| c == n).map(|i| (i, *asc)));
                t.grid = Some(g);
            }
            Err(e) => t.error = Some(e),
        }
    }
    if let Some(e) = &t.error {
        ui.colored_label(ux::err(), e);
    }
    let Some(g) = t.grid.as_mut() else { return pending };
    let truncated = g.res.truncated;
    let shown = g.res.rows.len();
    egui::Panel::bottom(("pager", t.conn, &t.schema, &t.table)).show(ui, |ui| {
        ui.horizontal(|ui| {
            if ui.add_enabled(t.page > 0, egui::Button::new("◀ Prev")).clicked() {
                t.page -= 1;
                t.reload = true;
            }
            let first = t.page * max_rows;
            ui.label(format!("Rows {}–{}", if shown == 0 { 0 } else { first + 1 }, first + shown));
            if ui.add_enabled(truncated, egui::Button::new("Next ▶")).clicked() {
                t.page += 1;
                t.reload = true;
            }
            ui.separator();
            ui.label(RichText::new(&t.msg).weak());
            ui.separator();
            ui.label(
                RichText::new(if t.view {
                    "Read-only (view)"
                } else if !editable {
                    "Read-only: table has no primary key"
                } else {
                    "Double-click a cell to edit, then Save"
                })
                .weak(),
            );
        });
    });
    if let Some(col) = grid_ui(ui, g, editable, ("data", t.conn, &t.schema, &t.table)) {
        if g.dirty() {
            t.msg = "Save or cancel your changes before sorting.".into();
        } else {
            let name = g.res.columns[col].clone();
            t.order = match &t.order {
                Some((n, true)) if *n == name => Some((name, false)),
                Some((n, false)) if *n == name => None,
                _ => Some((name, true)),
            };
            t.page = 0;
            t.reload = true;
        }
    }
    pending
}

/// Write grid edits back as DELETE / UPDATE / INSERT in one transaction.
/// `manual` = Some(transaction already open) in manual-commit mode: changes are left uncommitted.
fn save_changes(
    live: &mut Conn,
    kind: Kind,
    q: &str,
    pk: &[String],
    g: &Grid,
    manual: Option<bool>,
) -> Result<usize, String> {
    let cols = &g.res.columns;
    let key_where = |r: usize| -> String {
        pk.iter()
            .map(|k| {
                let i = cols.iter().position(|c| c == k).unwrap_or(0);
                match &g.res.rows[r][i] {
                    None => format!("{} IS NULL", kind.ident(k)),
                    v => format!("{} = {}", kind.ident(k), kind.literal(v)),
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let mut stmts = vec![];
    let mut del: Vec<usize> = g.deleted.iter().copied().filter(|r| !g.inserted.contains(r)).collect();
    del.sort();
    for r in del {
        stmts.push(format!("DELETE FROM {q} WHERE {}", key_where(r)));
    }
    let mut rows: Vec<usize> = g.changed.keys().map(|k| k.0).collect::<HashSet<_>>().into_iter().collect();
    rows.sort();
    for r in rows {
        if g.inserted.contains(&r) || g.deleted.contains(&r) {
            continue;
        }
        let sets: Vec<String> = (0..cols.len())
            .filter_map(|c| g.changed.get(&(r, c)).map(|v| format!("{} = {}", kind.ident(&cols[c]), kind.literal(v))))
            .collect();
        stmts.push(format!("UPDATE {q} SET {} WHERE {}", sets.join(", "), key_where(r)));
    }
    let mut ins: Vec<usize> = g.inserted.iter().copied().filter(|r| !g.deleted.contains(r)).collect();
    ins.sort();
    for r in ins {
        let set: Vec<usize> = (0..cols.len()).filter(|&c| g.value(r, c).is_some()).collect();
        if set.is_empty() {
            stmts.push(if kind == Kind::MySql {
                format!("INSERT INTO {q} () VALUES ()")
            } else {
                format!("INSERT INTO {q} DEFAULT VALUES")
            });
            continue;
        }
        stmts.push(format!(
            "INSERT INTO {q} ({}) VALUES ({})",
            set.iter().map(|&c| kind.ident(&cols[c])).collect::<Vec<_>>().join(", "),
            set.iter().map(|&c| kind.literal(g.value(r, c))).collect::<Vec<_>>().join(", ")
        ));
    }
    let Some(tx_open) = manual else {
        // Auto-commit: all or nothing, saved at once.
        live.query("BEGIN", 0)?;
        for s in &stmts {
            if let Err(e) = live.query(s, 0) {
                let _ = live.query("ROLLBACK", 0);
                return Err(format!("{e}\n{s}"));
            }
        }
        live.query("COMMIT", 0)?;
        return Ok(stmts.len());
    };
    // Manual commit: join (or open) the transaction and stop there; the Commit button saves it.
    // A savepoint undoes just this save if one statement fails, keeping earlier pending changes.
    if !tx_open {
        let begin = live.begin_sql();
        live.query(begin, 0)?;
    }
    live.query("SAVEPOINT rdb_save", 0)?;
    for s in &stmts {
        if let Err(e) = live.query(s, 0) {
            let _ = live.query("ROLLBACK TO SAVEPOINT rdb_save", 0);
            return Err(format!("{e}\n{s}"));
        }
    }
    let _ = live.query("RELEASE SAVEPOINT rdb_save", 0);
    Ok(stmts.len())
}

// ---------------------------------------------------------------- updates

impl App {
    /// Ask GitHub for a newer version in the background. `manual` = from the Help menu.
    fn start_update_check(&mut self, ctx: &egui::Context, manual: bool) {
        if self.upd.checking.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(update::check());
            ctx.request_repaint();
        });
        self.upd.checking = Some((rx, manual));
        if manual {
            self.upd.later = false;
        }
    }

    /// Under the toolbar: "a new version is available", download progress, or an error.
    fn update_banner(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // Results of a check.
        if let Some((rx, manual)) = &self.upd.checking {
            let manual = *manual;
            if let Ok(result) = rx.try_recv() {
                self.upd.checking = None;
                match result {
                    update::Check::Newer(r) => {
                        if manual || r.version != self.upd.skipped {
                            self.upd.offer = Some(r);
                            self.upd.later = false;
                        }
                    }
                    update::Check::UpToDate if manual => {
                        ux::notify(format!("You have the latest version (v{}).", update::CURRENT), false)
                    }
                    update::Check::Unavailable(why) if manual => ux::notify(format!("Couldn't check for updates: {why}"), true),
                    // Automatic checks stay quiet when there's nothing to say.
                    _ => {}
                }
            }
        }
        // A finished download: start the installer and close, so it can replace the app.
        if let Some((_, rx)) = &self.upd.download {
            if let Ok(done) = rx.try_recv() {
                self.upd.download = None;
                match done.and_then(|path| std::process::Command::new(&path).spawn().map_err(|e| format!("couldn't start the installer: {e}"))) {
                    Ok(_) => {
                        ux::notify("Installing the update — RustDB Studio will close now.", false);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(e) => self.upd.error = Some(e),
                }
            }
        }
        let Some(rel) = self.upd.offer.clone() else { return };
        if self.upd.later && self.upd.download.is_none() && self.upd.error.is_none() {
            return;
        }
        egui::Panel::top("update_banner").show(ui, |ui| {
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("⬆").size(16.0).color(ux::accent()));
                if let Some((p, _)) = &self.upd.download {
                    // Downloading: progress bar and cancel.
                    let (done, total) = (p.done.load(std::sync::atomic::Ordering::Relaxed), p.total.load(std::sync::atomic::Ordering::Relaxed));
                    let mb = |b: u64| b as f32 / 1_048_576.0;
                    ui.label(format!("Downloading RustDB Studio v{}…", rel.version));
                    let frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
                    ui.add(egui::ProgressBar::new(frac).desired_width(220.0).text(format!("{:.1} / {:.1} MB", mb(done), mb(total.max(done)))));
                    if ui.button("Cancel").clicked() {
                        p.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    ctx.request_repaint_after(std::time::Duration::from_millis(150));
                    return;
                }
                if let Some(e) = self.upd.error.clone() {
                    ui.colored_label(ux::err(), format!("Update failed: {e}"));
                    if ui.button("Open download page").clicked() {
                        ctx.open_url(egui::OpenUrl::new_tab(rel.page.clone()));
                    }
                    if ui.button("Close").clicked() {
                        self.upd.error = None;
                        self.upd.later = true;
                    }
                    return;
                }
                ui.label(RichText::new(format!("RustDB Studio v{} is available", rel.version)).strong());
                ui.label(RichText::new(format!("(you have v{})", update::CURRENT)).weak());
                ui.separator();
                let update_now = egui::Button::new(RichText::new("Update now").strong().color(Color32::WHITE)).fill(ux::ok().gamma_multiply(0.8));
                if ui.add(update_now).on_hover_text("Downloads the installer, closes the app and installs the update. Your connections and scripts are kept.").clicked() {
                    match rel.installer.clone() {
                        Some((url, name, size)) => {
                            let p = update::Progress::default();
                            p.total.store(size, std::sync::atomic::Ordering::Relaxed);
                            let (tx, rx) = std::sync::mpsc::channel();
                            let (p2, ctx2) = (p.clone(), ctx.clone());
                            std::thread::spawn(move || {
                                let _ = tx.send(update::download(&url, &name, &p2));
                                ctx2.request_repaint();
                            });
                            self.upd.download = Some((p, rx));
                        }
                        // No installer attached to the release: open its page instead.
                        None => ctx.open_url(egui::OpenUrl::new_tab(rel.page.clone())),
                    }
                }
                if ui.button("What's new").clicked() {
                    self.upd.show_notes = true;
                }
                if ui.button("Later").on_hover_text("Ask again next time the app starts").clicked() {
                    self.upd.later = true;
                }
                if ui.button("Skip this version").clicked() {
                    self.upd.skipped = rel.version.clone();
                    self.upd.offer = None;
                }
            });
            ui.add_space(3.0);
        });
        // Release notes window.
        let mut open = self.upd.show_notes;
        egui::Window::new(format!("What's new in v{}", rel.version)).open(&mut open).default_size([520.0, 380.0]).show(&ctx, |ui| {
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                let notes = if rel.notes.trim().is_empty() { "No release notes." } else { rel.notes.as_str() };
                ui.add(egui::Label::new(notes.replace("**", "")).wrap());
            });
            ui.separator();
            if ui.link("Open the release page on GitHub").clicked() {
                ctx.open_url(egui::OpenUrl::new_tab(rel.page.clone()));
            }
        });
        self.upd.show_notes = open;
    }
}

// ---------------------------------------------------------------- shortcuts & command palette

const SHORTCUTS: &[(&str, &str)] = &[
    ("Ctrl+K", "Command palette: find tables, snippets, tabs and commands"),
    ("Ctrl+Enter", "Run the statement under the cursor"),
    ("Alt+X", "Run the whole script"),
    ("Ctrl+Shift+F", "Format the SQL"),
    ("Ctrl+Space", "Suggestions (autocomplete)"),
    ("Ctrl+T", "New SQL script"),
    ("Ctrl+W", "Close the current tab"),
    ("Ctrl+B", "Show / hide the sidebar"),
    ("Ctrl+Tab / Ctrl+Shift+Tab", "Next / previous tab"),
    ("Ctrl+/", "Comment / uncomment lines"),
    ("Tab / Shift+Tab", "Indent / outdent lines"),
    ("Alt+↑ / Alt+↓", "Move lines up / down"),
    ("Shift+Alt+↓", "Copy line down"),
    ("Ctrl+C", "Copy the selected cell"),
    ("Ctrl + / Ctrl −", "Zoom in / out"),
    ("F1", "This list"),
];

/// What a palette entry does when chosen.
enum PaletteAct {
    Do(Action),
    Tab(usize),
    Ai,
    History,
    Shortcuts,
    Theme,
    Viewer,
    Snippets,
    Sidebar,
    ExpandTree(bool),
}

impl App {
    fn global_keys(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let k = |m: Modifiers, key: Key| ctx.input_mut(|i| i.consume_key(m, key));
        if k(Modifiers::CTRL, Key::K) {
            self.palette = if self.palette.is_some() { None } else { Some((String::new(), 0)) };
        }
        if k(Modifiers::CTRL, Key::B) {
            self.nav_collapsed = !self.nav_collapsed;
        }
        if k(Modifiers::NONE, Key::F1) {
            self.show_shortcuts = !self.show_shortcuts;
        }
        if k(Modifiers::CTRL, Key::T) {
            actions.push(Action::NewSql(self.current_conn(), String::new(), false));
        }
        if k(Modifiers::CTRL, Key::W) && !self.tabs.is_empty() {
            actions.push(Action::CloseTab(self.active));
        }
        let n = self.tabs.len();
        if n > 0 {
            if k(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab) {
                self.active = (self.active + n - 1) % n;
            } else if k(Modifiers::CTRL, Key::Tab) {
                self.active = (self.active + 1) % n;
            }
        }
    }

    fn shortcuts_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_shortcuts;
        egui::Window::new("⌨ Keyboard shortcuts").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
            egui::Grid::new("shortcuts").num_columns(2).spacing([24.0, 8.0]).striped(true).show(ui, |ui| {
                for (keys, what) in SHORTCUTS {
                    ui.label(RichText::new(*keys).monospace().strong().color(ux::accent()));
                    ui.label(*what);
                    ui.end_row();
                }
            });
        });
        self.show_shortcuts = open;
    }

    /// Everything the palette can jump to, filtered by what was typed.
    fn palette_entries(&mut self, query: &str) -> Vec<(String, &'static str, PaletteAct)> {
        let cur = self.current_conn();
        let mut all: Vec<(String, &'static str, PaletteAct)> = vec![
            ("New SQL script".into(), "Ctrl+T", PaletteAct::Do(Action::NewSql(cur, String::new(), false))),
            ("New connection".into(), "", PaletteAct::Do(Action::NewConn)),
            ("AI assistant".into(), "panel", PaletteAct::Ai),
            ("Query history".into(), "window", PaletteAct::History),
            ("Value viewer".into(), "window", PaletteAct::Viewer),
            ("Snippets".into(), "left panel", PaletteAct::Snippets),
            ("Show / hide sidebar".into(), "Ctrl+B", PaletteAct::Sidebar),
            ("Expand all in navigator".into(), "tree", PaletteAct::ExpandTree(true)),
            ("Collapse all in navigator".into(), "tree", PaletteAct::ExpandTree(false)),
            ("Switch light / dark theme".into(), "", PaletteAct::Theme),
            ("Keyboard shortcuts".into(), "F1", PaletteAct::Shortcuts),
        ];
        for (i, t) in self.tabs.iter().enumerate() {
            all.push((format!("Go to tab: {}", t.title(&self.conns)), "tab", PaletteAct::Tab(i)));
        }
        for c in &self.conns {
            all.push((format!("New script on {}", c.cfg.name), "connection", PaletteAct::Do(Action::NewSql(Some(c.id), String::new(), false))));
            if c.live.is_none() && !c.busy {
                all.push((format!("Connect to {}", c.cfg.name), "connection", PaletteAct::Do(Action::Connect(c.id))));
            }
            for s in c.schemas.iter().flatten() {
                all.push((format!("ER diagram: {s} ({})", c.cfg.name), "diagram", PaletteAct::Do(Action::OpenEr(c.id, s.clone()))));
            }
            for (schema, tables) in &c.tables {
                for (t, view) in tables {
                    let what = if *view { "view" } else { "table" };
                    let label = if c.cfg.kind == Kind::Sqlite { t.clone() } else { format!("{schema}.{t}") };
                    all.push((format!("{label}  ·  {}", c.cfg.name), what, PaletteAct::Do(Action::OpenTable(c.id, schema.clone(), t.clone(), *view))));
                }
            }
        }
        for (name, sql) in &self.snippets {
            all.push((format!("⭐ {name}"), "snippet", PaletteAct::Do(Action::InsertSql(sql.clone()))));
        }
        let mut hits: Vec<(usize, (String, &'static str, PaletteAct))> =
            all.into_iter().filter_map(|e| ux::matches(query, &e.0).map(|s| (s, e))).collect();
        if !query.trim().is_empty() {
            hits.sort_by_key(|h| h.0);
        }
        hits.into_iter().take(14).map(|h| h.1).collect()
    }

    fn command_palette(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some((query, _)) = self.palette.clone() else { return };
        // Make sure table names of open connections are known, so they can be found.
        for c in self.conns.iter_mut().filter(|c| c.live.is_some() && !c.busy) {
            for s in c.schemas.clone().unwrap_or_default() {
                if !c.tables.contains_key(&s) {
                    if let Some(Ok(t)) = c.live.as_mut().map(|l| l.tables(&s)) {
                        c.tables.insert(s, t);
                    }
                }
            }
        }
        let entries = self.palette_entries(&query);
        let Some((query, sel)) = self.palette.as_mut() else { return };
        *sel = (*sel).min(entries.len().saturating_sub(1));
        let mut chosen = None;
        let mut close = false;
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            close = true;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) && !entries.is_empty() {
            *sel = (*sel + 1) % entries.len();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) && !entries.is_empty() {
            *sel = (*sel + entries.len() - 1) % entries.len();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) && !entries.is_empty() {
            chosen = Some(*sel);
        }
        let area = egui::Area::new(egui::Id::NULL.with("command_palette"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 70.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).inner_margin(10.0).show(ui, |ui| {
                    ui.set_width(560.0);
                    let te = ui.add(
                        egui::TextEdit::singleline(query)
                            .hint_text("Type to search tables, snippets, tabs and commands…")
                            .desired_width(f32::INFINITY)
                            .font(egui::TextStyle::Heading),
                    );
                    te.request_focus();
                    ui.add_space(4.0);
                    if entries.is_empty() {
                        ui.label(RichText::new("Nothing matches.").weak());
                    }
                    for (i, (label, hint, _)) in entries.iter().enumerate() {
                        let r = ui.add(
                            egui::Button::selectable(i == *sel, label.as_str())
                                .shortcut_text(RichText::new(*hint).weak().small())
                                .min_size(egui::vec2(ui.available_width(), 26.0)),
                        );
                        if r.hovered() {
                            *sel = i;
                        }
                        if r.clicked() {
                            chosen = Some(i);
                        }
                    }
                    ui.add_space(2.0);
                    ui.label(RichText::new("↑↓ move · Enter open · Esc close").weak().small());
                });
            });
        // A click elsewhere closes it.
        if ctx.input(|i| i.pointer.any_pressed()) && !area.response.contains_pointer() && chosen.is_none() {
            close = true;
        }
        if let Some(i) = chosen {
            close = true;
            if let Some((_, _, act)) = entries.into_iter().nth(i) {
                match act {
                    PaletteAct::Do(a) => actions.push(a),
                    PaletteAct::Tab(t) => self.active = t,
                    PaletteAct::Ai => self.ai.open = !self.ai.open,
                    PaletteAct::History => self.show_history = true,
                    PaletteAct::Viewer => self.show_viewer = true,
                    PaletteAct::Snippets => {
                        self.show_snippets = true;
                        self.nav_collapsed = false;
                    }
                    PaletteAct::Sidebar => self.nav_collapsed = !self.nav_collapsed,
                    PaletteAct::ExpandTree(open) => {
                        self.nav_collapsed = false;
                        self.show_snippets = false;
                        self.nav_force = Some(open);
                    }
                    PaletteAct::Shortcuts => self.show_shortcuts = true,
                    PaletteAct::Theme => {
                        let d = !self.dark;
                        self.set_theme(ctx, d);
                    }
                }
            }
        }
        if close {
            self.palette = None;
        }
    }
}

// ---------------------------------------------------------------- snippets & value viewer

impl App {
    fn snippets_list(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let filter = self.nav_filter.to_lowercase();
        let mut delete = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            if self.snippets.is_empty() {
                ui.label(RichText::new("No snippets yet. In a SQL editor, put the cursor on a statement and press ⭐ Save snippet.").weak());
            }
            for (i, (name, sql)) in self.snippets.iter().enumerate() {
                if !filter.is_empty() && !name.to_lowercase().contains(&filter) && !sql.to_lowercase().contains(&filter) {
                    continue;
                }
                let resp = ui
                    .add(egui::Button::selectable(false, format!("⭐ {name}")).truncate())
                    .on_hover_ui(|ui| {
                        ui.add(egui::Label::new(sql_layout(sql)));
                        ui.label(RichText::new("Click to insert · right-click for more").weak().small());
                    });
                if resp.clicked() {
                    actions.push(Action::InsertSql(sql.clone()));
                }
                resp.context_menu(|ui| {
                    if ui.button("➡ Insert into editor").clicked() {
                        actions.push(Action::InsertSql(sql.clone()));
                        ui.close();
                    }
                    if ui.button("📝 Open in new script").clicked() {
                        actions.push(Action::NewSql(self.current_conn(), sql.clone() + "\n", false));
                        ui.close();
                    }
                    if ui.button("📋 Copy").clicked() {
                        ui.ctx().copy_text(sql.clone());
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("🗑 Delete snippet").clicked() {
                        delete = Some(i);
                        ui.close();
                    }
                });
            }
        });
        if let Some(i) = delete {
            let (name, _) = self.snippets.remove(i);
            self.status = format!("Deleted snippet \"{name}\"");
        }
    }

    fn snippet_window(&mut self, ctx: &egui::Context) {
        let Some((name, sql)) = self.snippet_dialog.as_mut() else { return };
        let mut done: Option<bool> = None;
        egui::Window::new("⭐ Save snippet").collapsible(false).resizable(true).default_width(460.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
            });
            ui.label("SQL");
            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                ui.add(egui::TextEdit::multiline(sql).code_editor().desired_width(f32::INFINITY).desired_rows(6));
            });
            ui.horizontal(|ui| {
                let ok = !name.trim().is_empty() && !sql.trim().is_empty();
                if ui.add_enabled(ok, egui::Button::new(RichText::new("Save").strong())).clicked() {
                    done = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    done = Some(false);
                }
            });
        });
        match done {
            Some(true) => {
                let (name, sql) = self.snippet_dialog.take().unwrap();
                let name = name.trim().to_string();
                // Same name: replace, so saving again updates the snippet.
                self.snippets.retain(|s| s.0 != name);
                self.snippets.push((name.clone(), sql.trim().to_string()));
                self.snippets.sort_by_key(|s| s.0.to_lowercase());
                self.status = format!("Saved snippet \"{name}\" — find it under ⭐ Snippets on the left.");
            }
            Some(false) => self.snippet_dialog = None,
            None => {}
        }
    }

    /// Shows the selected cell of the result on screen in full; follows the selection.
    fn value_viewer(&mut self, ctx: &egui::Context) {
        if !self.show_viewer {
            return;
        }
        let picked = self.active_grid().and_then(|g| {
            let (r, c) = g.sel?;
            Some((g.res.columns.get(c)?.clone(), g.value(r, c).clone()))
        });
        let mut open = true;
        let (pretty, wrap) = (&mut self.viewer_pretty, &mut self.viewer_wrap);
        egui::Window::new("🔍 Value viewer").open(&mut open).default_size([460.0, 360.0]).resizable(true).show(ctx, |ui| {
            let Some((col, value)) = picked else {
                ui.label(RichText::new("Click a cell in a result to see its full value here.").weak());
                return;
            };
            let json = value.as_deref().and_then(|v| {
                let t = v.trim_start();
                (t.starts_with('{') || t.starts_with('[')).then(|| serde_json::from_str::<serde_json::Value>(v).ok()).flatten()
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new(&col).strong());
                match &value {
                    None => ui.label(RichText::new("NULL").italics().color(ux::muted())),
                    Some(v) => ui.label(RichText::new(format!("{} characters", v.chars().count())).weak()),
                };
                if json.is_some() {
                    ui.label(RichText::new("JSON").small().color(Color32::BLACK).background_color(ux::accent()));
                    ui.checkbox(pretty, "Pretty");
                }
                ui.checkbox(wrap, "Wrap");
            });
            let mut text = match (&json, *pretty) {
                (Some(j), true) => serde_json::to_string_pretty(j).unwrap_or_default(),
                _ => value.clone().unwrap_or_default(),
            };
            ui.horizontal(|ui| {
                if ui.button("📋 Copy").clicked() {
                    ui.ctx().copy_text(text.clone());
                }
            });
            ui.separator();
            egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                let te = egui::TextEdit::multiline(&mut text)
                    .code_editor()
                    .interactive(true)
                    .desired_width(if *wrap { ui.available_width() } else { f32::INFINITY });
                let te = if *wrap { te } else { te.clip_text(false) };
                // Read-only view: typed changes are discarded each frame.
                ui.add(te);
            });
        });
        self.show_viewer = open;
    }
}

// ---------------------------------------------------------------- AI assistant

const AI_ROWS: usize = 50;

impl App {
    /// The result grid on screen (SQL result or table data), if any.
    fn active_grid(&self) -> Option<&Grid> {
        match self.tabs.get(self.active)? {
            Tab::Sql(t) => t.results.get(t.active).map(|r| &r.1),
            Tab::Table(t) => t.grid.as_ref(),
            Tab::Er(_) => None,
        }
    }

    fn active_grid_mut(&mut self) -> Option<&mut Grid> {
        match self.tabs.get_mut(self.active)? {
            Tab::Sql(t) if !t.show_log && !t.show_plan => t.results.get_mut(t.active).map(|r| &mut r.1),
            Tab::Sql(_) => None,
            Tab::Table(t) => t.grid.as_mut(),
            Tab::Er(_) => None,
        }
    }

    /// Send the typed question to Claude Code with the chosen context.
    fn ai_send(&mut self, ctx: &egui::Context) {
        let question = self.ai.input.trim().to_string();
        if question.is_empty() || self.ai.pending.is_some() {
            return;
        }
        let mut parts: Vec<String> = vec![];
        let mut sent: Vec<&str> = vec![];
        let mut schema_for = None;
        let conn_id = self.current_conn();
        let mut system = String::from(
            "You are the assistant inside RustDB Studio, a desktop SQL client. Help the user analyse their data \
             and write SQL. Be concise. Put every runnable SQL statement in its own ```sql code block, written \
             for the database engine named below and using only tables and columns from the schema you were given. \
             When analysing rows, use only the rows provided and say when the sample may not represent the whole \
             table. You cannot run queries yourself; the user runs them.",
        );
        if let Some(c) = conn_id.and_then(|id| self.conns.iter_mut().find(|c| c.id == id)) {
            system += &format!("\nConnection: \"{}\", engine: {}, environment: {}.", c.cfg.name, c.cfg.kind.label(), c.cfg.env.label());
            if c.cfg.env == db::Env::Production {
                system += "\nThis is a PRODUCTION database: prefer read-only queries, and clearly warn before any \
                           statement that changes data or schema.";
            }
            if self.ai.send_schema && self.ai.schema_sent_for != Some(c.id) {
                if c.busy {
                    parts.push("(The table list isn't available right now: a query is running.)".into());
                } else if c.connect() {
                    match c.live.as_mut().map(|l| l.schema_summary(30_000)) {
                        Some(Ok(s)) => {
                            parts.push(format!("Database schema (schema.table(column type, …)):\n{s}"));
                            schema_for = Some(c.id);
                            sent.push("table structure");
                        }
                        Some(Err(e)) => parts.push(format!("(Couldn't read the table list: {e})")),
                        None => {}
                    }
                }
            }
        }
        if self.ai.send_sql {
            if let Some(Tab::Sql(t)) = self.tabs.get(self.active) {
                if !t.text.trim().is_empty() {
                    parts.push(format!("SQL currently in the editor:\n```sql\n{}\n```", t.text.trim()));
                    sent.push("editor SQL");
                }
            }
        }
        if self.ai.send_rows {
            if let Some(g) = self.active_grid() {
                let n = g.res.rows.len().min(AI_ROWS);
                let more = if g.res.rows.len() > AI_ROWS || g.res.truncated { " (only a sample; the result has more rows)" } else { "" };
                parts.push(format!("Current result, first {n} rows as CSV{more}:\n{}", g.csv(AI_ROWS)));
                sent.push("result rows");
            }
        }
        // A reopened chat whose Claude session is gone: hand over the earlier messages instead.
        if self.ai.session.is_none() && !self.ai.msgs.is_empty() {
            parts.insert(0, format!("Earlier in this conversation:\n{}", ai::transcript(&self.ai.msgs, 12)));
        }
        parts.push(format!("Question: {question}"));
        let meta = if sent.is_empty() { String::new() } else { format!("sent with: {}", sent.join(", ")) };
        self.ai.msgs.push(ChatMsg { role: Role::User, text: question, meta });
        self.ai.input.clear();
        self.ai_store();
        let p = ai::ask(parts.join("\n\n"), system, self.ai.session.clone(), ctx.clone());
        self.ai.pending = Some((p, schema_for));
    }

    /// Save the current chat into the history (new entry on its first question).
    fn ai_store(&mut self) {
        if self.ai.msgs.is_empty() {
            return;
        }
        let id = *self.ai.conv_id.get_or_insert_with(|| {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
            t.max(self.ai.history.iter().map(|c| c.id + 1).max().unwrap_or(0))
        });
        // Keep the connection name it was first about.
        let conn_name = self.ai.history.iter().find(|c| c.id == id).map(|c| c.conn_name.clone()).unwrap_or_else(|| {
            self.current_conn().and_then(|cid| self.conns.iter().find(|c| c.id == cid)).map(|c| c.cfg.name.clone()).unwrap_or_default()
        });
        let c = Conversation {
            id,
            title: ai::title_of(&self.ai.msgs),
            msgs: self.ai.msgs.clone(),
            session: self.ai.session.clone(),
            schema_for: self.ai.schema_sent_for,
            conn_name,
            updated: ai::now_secs(),
        };
        ai::upsert(&mut self.ai.history, c);
    }

    /// Start an empty chat (the current one is already saved).
    fn ai_new_chat(&mut self) {
        self.ai.msgs.clear();
        self.ai.session = None;
        self.ai.schema_sent_for = None;
        self.ai.conv_id = None;
        self.ai.show_history = false;
    }

    /// Reopen a saved chat to read it or keep going.
    fn ai_open_chat(&mut self, id: u64) {
        if let Some(c) = self.ai.history.iter().find(|c| c.id == id).cloned() {
            self.ai.msgs = c.msgs;
            self.ai.session = c.session;
            self.ai.schema_sent_for = c.schema_for;
            self.ai.conv_id = Some(c.id);
            self.ai.show_history = false;
        }
    }

    /// Pick up an answer when it arrives.
    fn ai_poll(&mut self, ctx: &egui::Context) {
        let Some((p, _)) = &self.ai.pending else { return };
        let got = match p.rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("The assistant stopped unexpectedly.".into()),
        };
        let (p, schema_for) = self.ai.pending.take().unwrap();
        let secs = p.started.elapsed().as_secs_f64();
        match got {
            Ok(r) => {
                if r.session_id.is_some() {
                    self.ai.session = r.session_id;
                }
                if schema_for.is_some() {
                    self.ai.schema_sent_for = schema_for;
                }
                let cost = r.cost_usd.map(|c| format!(" · ${c:.4}")).unwrap_or_default();
                self.ai.msgs.push(ChatMsg { role: Role::Assistant, text: r.text, meta: format!("{}{cost}", fmt_dur(secs * 1000.0)) });
            }
            Err(e) => {
                // Claude no longer has that session (e.g. cleaned up): next question starts a fresh one,
                // carrying the earlier messages as context.
                let l = e.to_lowercase();
                let gone = self.ai.session.is_some()
                    && (l.contains("no conversation found") || (l.contains("session") && l.contains("not found")));
                self.ai.msgs.push(ChatMsg { role: Role::Error, text: e, meta: String::new() });
                if gone {
                    self.ai.session = None;
                    self.ai.schema_sent_for = None;
                    self.ai.msgs.push(ChatMsg {
                        role: Role::Assistant,
                        text: "Claude no longer has the earlier session. Ask again: I'll pass along the messages above so it can continue.".into(),
                        meta: "note".into(),
                    });
                }
            }
        }
        self.ai_store();
    }

    /// The list of saved chats: search, reopen, delete.
    fn ai_history_list(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.add(egui::TextEdit::singleline(&mut self.ai.history_filter).hint_text("🔍 Search chats…").desired_width(f32::INFINITY));
        ui.add_space(4.0);
        let now = ai::now_secs();
        let filter = self.ai.history_filter.to_lowercase();
        let busy = self.ai.pending.is_some();
        let mut open = None;
        let mut delete = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            if self.ai.history.is_empty() {
                ui.label(RichText::new("No chats yet. Your conversations are kept here automatically.").weak());
            }
            for c in &self.ai.history {
                // Search titles and the whole conversation text.
                if !filter.is_empty()
                    && !c.title.to_lowercase().contains(&filter)
                    && !c.msgs.iter().any(|m| m.text.to_lowercase().contains(&filter))
                {
                    continue;
                }
                let current = self.ai.conv_id == Some(c.id);
                let fill = if current { ui.visuals().selection.bg_fill.gamma_multiply(0.5) } else { ui.visuals().faint_bg_color };
                let frame = egui::Frame::new().fill(fill).corner_radius(6.0).inner_margin(egui::Margin::symmetric(10, 6));
                frame.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        // Delete on the right first, so the title can take the rest of the width.
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("🗑").on_hover_text("Delete this chat").clicked() {
                                delete = Some(c.id);
                            }
                            let title = egui::Button::new(RichText::new(&c.title).strong()).frame(false).truncate();
                            let resp = ui
                                .with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| ui.add(title))
                                .inner
                                .on_hover_text(if busy { "Wait for the current answer first" } else { "Open this chat" });
                            if resp.clicked() && !busy {
                                open = Some(c.id);
                            }
                        });
                    });
                    let asked = c.msgs.iter().filter(|m| m.role == Role::User).count();
                    let place = if c.conn_name.is_empty() { String::new() } else { format!("{} · ", c.conn_name) };
                    ui.label(RichText::new(format!("{place}{} · {asked} question(s)", ai::ago(now, c.updated))).weak().small());
                });
                ui.add_space(4.0);
            }
        });
        if let Some(id) = open {
            self.ai_open_chat(id);
        }
        if let Some(id) = delete {
            self.ai.history.retain(|c| c.id != id);
            if self.ai.conv_id == Some(id) && !busy {
                self.ai_new_chat();
                self.ai.show_history = true;
            }
            ux::notify("Chat deleted", false);
        }
    }

    fn ai_panel(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let ctx = ui.ctx().clone();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("🤖 AI Assistant").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("✖").on_hover_text("Hide").clicked() {
                    self.ai.open = false;
                }
                if ui.add_enabled(self.ai.pending.is_none(), egui::Button::new("➕ New chat").small()).clicked() {
                    self.ai_new_chat();
                }
                let label = format!("🕘 Chats ({})", self.ai.history.len());
                if ui.add(egui::Button::selectable(self.ai.show_history, label).small()).on_hover_text("Earlier conversations").clicked() {
                    self.ai.show_history = !self.ai.show_history;
                }
            });
        });
        if self.ai.show_history {
            self.ai_history_list(ui);
            return;
        }
        ui.label(RichText::new("Runs your local Claude Code. It only sees what is ticked below and can't run anything itself.").weak().small());
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.ai.send_schema, "Table structure").on_hover_text("Table and column names of the current connection (sent once per chat)");
            ui.checkbox(&mut self.ai.send_sql, "Editor SQL");
            ui.checkbox(&mut self.ai.send_rows, format!("Result rows (≤{AI_ROWS})"))
                .on_hover_text("The first rows of the result on screen, so it can analyse them");
        });
        ui.separator();

        // Input box at the bottom.
        let mut send = false;
        egui::Panel::bottom("ai_input").show(ui, |ui| {
            ui.add_space(4.0);
            if let Some((p, _)) = &self.ai.pending {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("Thinking… {:.0} s", p.started.elapsed().as_secs_f32()));
                    if ui.button("⏹ Cancel").clicked() {
                        p.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
            // Enter sends, Shift+Enter makes a new line.
            let focused = self.ai.input_id.is_some_and(|id| ctx.memory(|m| m.has_focus(id)));
            if focused && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                send = true;
            }
            let te = ui.add(
                egui::TextEdit::multiline(&mut self.ai.input)
                    .id_salt("ai_input_text")
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text("Ask about your data or for a query…  (Enter to send, Shift+Enter for a new line)"),
            );
            self.ai.input_id = Some(te.id);
            ui.horizontal(|ui| {
                let can = self.ai.pending.is_none() && !self.ai.input.trim().is_empty();
                if ui.add_enabled(can, egui::Button::new("➡ Send")).clicked() {
                    send = true;
                }
            });
            ui.add_space(2.0);
        });
        if send {
            self.ai_send(&ctx);
        }

        egui::ScrollArea::vertical().auto_shrink(false).stick_to_bottom(true).show(ui, |ui| {
            if self.ai.msgs.is_empty() {
                ui.label(RichText::new("Try: “Which customers ordered the most last month?” or “Explain this query”.").weak());
            }
            for (mi, m) in self.ai.msgs.iter().enumerate() {
                let (fill, who) = match m.role {
                    Role::User => (ux::bubble_user(), "You"),
                    Role::Assistant => (ux::bubble_ai(), "Claude"),
                    Role::Error => (ux::bubble_err(), "Error"),
                };
                egui::Frame::new().fill(fill).corner_radius(6.0).inner_margin(8.0).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(who).strong().small());
                        if !m.meta.is_empty() {
                            ui.label(RichText::new(&m.meta).weak().small());
                        }
                    });
                    if m.role != Role::Assistant {
                        ui.add(egui::Label::new(&m.text).selectable(true).wrap());
                        return;
                    }
                    for (si, (code, lang, text)) in ai::segments(&m.text).into_iter().enumerate() {
                        if !code {
                            // ponytail: plain text; Markdown bold markers are just dropped, not rendered.
                            ui.add(egui::Label::new(text.replace("**", "")).selectable(true).wrap());
                            continue;
                        }
                        egui::Frame::new().fill(ux::code_bg()).corner_radius(4.0).inner_margin(6.0).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            if lang == "sql" || lang.is_empty() {
                                ui.add(egui::Label::new(sql_layout(&text)).selectable(true).wrap());
                            } else {
                                ui.add(egui::Label::new(RichText::new(&text).monospace()).selectable(true).wrap());
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.push_id((mi, si), |ui| {
                                if ui.small_button("📋 Copy").clicked() {
                                    ui.ctx().copy_text(text.clone());
                                }
                                if lang == "sql" || lang.is_empty() {
                                    if ui.small_button("➡ Insert into editor").clicked() {
                                        actions.push(Action::InsertSql(text.clone()));
                                    }
                                    if ui.small_button("▶ Run in new script").clicked() {
                                        actions.push(Action::NewSql(self.current_conn(), text.clone() + "\n", true));
                                    }
                                }
                            });
                        });
                    }
                });
                ui.add_space(6.0);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manual_commit_keeps_changes_pending() {
        let cfg = ConnConfig { kind: Kind::Sqlite, path: ":memory:".into(), auto_commit: false, ..Default::default() };
        let mut e = ConnEntry::new(1, cfg);
        assert!(e.connect() && !e.auto_commit);
        let live = e.live.as_mut().unwrap();
        live.query("create table t (id integer primary key, n text)", 0).unwrap();
        live.query("insert into t (n) values ('a')", 0).unwrap();
        let read = |c: &mut Conn| c.query("select n from t", 10).unwrap().rows[0][0].clone().unwrap();

        // Rolled back: the edit disappears.
        let mut g = Grid::new(live.query("select * from t", 10).unwrap());
        g.changed.insert((0, 1), Some("b".into()));
        assert_eq!(save_changes(live, Kind::Sqlite, "\"t\"", &["id".into()], &g, Some(false)), Ok(1));
        assert_eq!(read(live), "b"); // visible inside the transaction
        e.tx_open = true;
        e.note_statement("update t set n = 'x'");
        assert_eq!(e.tx_count, 1);
        e.end_tx(false).unwrap();
        assert!(!e.tx_open && e.tx_count == 0);
        assert_eq!(read(e.live.as_mut().unwrap()), "a");

        // Committed: the edit stays.
        let live = e.live.as_mut().unwrap();
        assert_eq!(save_changes(live, Kind::Sqlite, "\"t\"", &["id".into()], &g, Some(false)), Ok(1));
        e.tx_open = true;
        e.end_tx(true).unwrap();
        assert_eq!(read(e.live.as_mut().unwrap()), "b");
    }

    #[test]
    fn sidebar_buttons_win() {
        // ◀ clicked while open: the panel still says "expanded" this frame, the button must win.
        assert!(sidebar_collapsed(false, true, true));
        // ▶ clicked on the strip: the panel still says "collapsed", the button must win.
        assert!(!sidebar_collapsed(true, false, false));
        // No button: follow the panel (e.g. its edge was dragged shut / open).
        assert!(sidebar_collapsed(false, false, false));
        assert!(!sidebar_collapsed(true, true, true));
        // Nothing happened: stays as it was.
        assert!(!sidebar_collapsed(false, false, true));
    }

    #[test]
    fn finds_database_file_argument() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(sqlite_arg(&a(&["app.exe", r"C:\data\Shop.SQLite"])), Some(PathBuf::from(r"C:\data\Shop.SQLite")));
        assert_eq!(sqlite_arg(&a(&["app.exe", "--screenshot", "x.db"])), None); // the picture path isn't a database
        assert_eq!(sqlite_arg(&a(&["app.exe", "--screenshot", "p.png", "my.db3"])), Some(PathBuf::from("my.db3")));
        assert_eq!(sqlite_arg(&a(&["app.exe", "notes.txt"])), None);
    }

    #[test]
    fn production_asks_before_changing_data() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(needs_confirmation(db::Env::Production, &s(&["select 1", "delete from t"])));
        assert!(needs_confirmation(db::Env::Production, &s(&["drop table t"])));
        assert!(!needs_confirmation(db::Env::Production, &s(&["select * from t", "with a as (select 1) select * from a"])));
        assert!(!needs_confirmation(db::Env::Development, &s(&["delete from t"])));
        assert!(!needs_confirmation(db::Env::Test, &s(&["update t set a = 1"])));
    }

    #[test]
    fn save_round_trip() {
        let mut c = Conn::Sqlite(rusqlite::Connection::open_in_memory().unwrap());
        c.query("create table t (id integer primary key, n text)", 0).unwrap();
        c.query("insert into t (n) values ('a'), ('b')", 0).unwrap();
        let mut g = Grid::new(c.query("select * from t", 10).unwrap());
        g.changed.insert((0, 1), Some("it's".into()));
        g.deleted.insert(1);
        g.res.rows.push(vec![None, Some("new".into())]);
        g.inserted.insert(2);
        assert_eq!(save_changes(&mut c, Kind::Sqlite, "\"t\"", &["id".into()], &g, None), Ok(3));
        let r = c.query("select n from t order by id", 10).unwrap();
        assert_eq!(r.rows, vec![vec![Some("it's".to_string())], vec![Some("new".to_string())]]);
    }
}
