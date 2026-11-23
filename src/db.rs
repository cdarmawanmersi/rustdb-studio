//! Database drivers: every engine answers a query with text cells, so the UI stays generic.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Kind {
    Sqlite,
    Postgres,
    MySql,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Sqlite, Kind::Postgres, Kind::MySql];
    pub fn label(self) -> &'static str {
        match self {
            Kind::Sqlite => "SQLite",
            Kind::Postgres => "PostgreSQL",
            Kind::MySql => "MySQL / MariaDB",
        }
    }
    pub fn default_port(self) -> u16 {
        match self {
            Kind::Sqlite => 0,
            Kind::Postgres => 5432,
            Kind::MySql => 3306,
        }
    }
    /// Quote an identifier (table / column / schema name).
    pub fn ident(self, name: &str) -> String {
        match self {
            Kind::MySql => format!("`{}`", name.replace('`', "``")),
            _ => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }
    /// Quote a value as a SQL literal; the engine converts it to the column's type.
    pub fn literal(self, v: &Option<String>) -> String {
        match v {
            None => "NULL".into(),
            Some(s) => {
                let s = s.replace('\'', "''");
                let s = if self == Kind::MySql { s.replace('\\', "\\\\") } else { s };
                format!("'{s}'")
            }
        }
    }
    /// `schema.table`, or just `table` for SQLite's main schema.
    pub fn qualified(self, schema: &str, table: &str) -> String {
        if self == Kind::Sqlite && schema == "main" {
            self.ident(table)
        } else {
            format!("{}.{}", self.ident(schema), self.ident(table))
        }
    }
}

/// What kind of server this is; Production gets manual commit and red warnings.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Env {
    #[default]
    Development,
    Test,
    Production,
}

impl Env {
    pub const ALL: [Env; 3] = [Env::Development, Env::Test, Env::Production];
    pub fn label(self) -> &'static str {
        match self {
            Env::Development => "Development",
            Env::Test => "Test",
            Env::Production => "Production",
        }
    }
    pub fn tag(self) -> &'static str {
        match self {
            Env::Development => "DEV",
            Env::Test => "TEST",
            Env::Production => "PROD",
        }
    }
}

// Old saved connections lack the newer fields; `default` fills them in.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnConfig {
    pub name: String,
    pub kind: Kind,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: String,
    pub save_password: bool,
    /// SQLite file path.
    pub path: String,
    pub env: Env,
    /// Start in auto-commit mode. Production connections default to manual commit.
    pub auto_commit: bool,
}

impl Default for ConnConfig {
    fn default() -> Self {
        Self {
            name: "New connection".into(),
            kind: Kind::Postgres,
            host: "localhost".into(),
            port: 5432,
            database: "postgres".into(),
            user: "postgres".into(),
            password: String::new(),
            save_password: true,
            path: String::new(),
            env: Env::Development,
            auto_commit: true,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// Rows changed, for statements that don't return rows.
    pub affected: Option<u64>,
    /// More rows existed than the fetch limit allowed.
    pub truncated: bool,
}

pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub primary_key: bool,
}

pub enum Conn {
    Sqlite(rusqlite::Connection),
    /// The flag is true while the person has their own transaction open (BEGIN … COMMIT).
    Postgres(Box<postgres::Client>, bool),
    MySql(mysql::Conn),
}

pub enum CancelHandle {
    Sqlite(rusqlite::InterruptHandle),
    Postgres(postgres::CancelToken),
    MySql(u32, ConnConfig),
}

impl CancelHandle {
    pub fn cancel(&self) {
        match self {
            CancelHandle::Sqlite(h) => h.interrupt(),
            CancelHandle::Postgres(t) => {
                let _ = t.cancel_query(postgres::NoTls);
            }
            CancelHandle::MySql(id, cfg) => {
                if let Ok(mut c) = Conn::open(cfg) {
                    let _ = c.query(&format!("KILL QUERY {id}"), 0);
                }
            }
        }
    }
}

fn collect_pg(msgs: Vec<postgres::SimpleQueryMessage>, limit: usize, out: &mut QueryResult) {
    use postgres::SimpleQueryMessage as M;
    for msg in msgs {
        match msg {
            M::RowDescription(cols) => {
                out.columns = cols.iter().map(|c| c.name().to_string()).collect();
                out.rows.clear();
                out.affected = None;
            }
            M::Row(r) => {
                if out.columns.is_empty() {
                    out.columns = r.columns().iter().map(|c| c.name().to_string()).collect();
                }
                if out.rows.len() >= limit {
                    out.truncated = true;
                    continue;
                }
                out.rows.push((0..r.len()).map(|i| r.get(i).map(str::to_string)).collect());
            }
            M::CommandComplete(n) => {
                if out.columns.is_empty() {
                    out.affected = Some(n);
                }
            }
            _ => {}
        }
    }
}

/// True for statements that only read, so running them again is harmless.
pub fn is_read_only(sql: &str) -> bool {
    let words = || {
        sql.to_ascii_uppercase()
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    match leading_keyword(sql).as_str() {
        // EXPLAIN ANALYZE really runs the statement it explains.
        "EXPLAIN" if words().iter().any(|w| w == "ANALYZE" || w == "ANALYSE") => words().iter().all(|w| {
            !matches!(w.as_str(), "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "INTO" | "CREATE" | "DROP" | "ALTER" | "TRUNCATE")
        }),
        "SELECT" | "VALUES" | "TABLE" | "SHOW" | "EXPLAIN" | "PRAGMA" | "DESCRIBE" | "DESC" => {
            !sql.to_ascii_uppercase().contains(" INTO ")
        }
        // A WITH can hide an INSERT/UPDATE/DELETE inside.
        "WITH" => !sql
            .to_ascii_uppercase()
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|w| matches!(w, "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "INTO")),
        _ => false,
    }
}

/// First SQL word, skipping whitespace, comments and opening brackets. Uppercased.
pub fn leading_keyword(sql: &str) -> String {
    let mut s = sql.trim_start();
    loop {
        if let Some(r) = s.strip_prefix("--") {
            s = r.split_once('\n').map_or("", |x| x.1).trim_start();
        } else if let Some(r) = s.strip_prefix("/*") {
            s = r.split_once("*/").map_or("", |x| x.1).trim_start();
        } else if let Some(r) = s.strip_prefix('(') {
            s = r.trim_start();
        } else {
            break;
        }
    }
    s.split(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or("").to_ascii_uppercase()
}

pub type Res<T> = Result<T, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

impl Conn {
    pub fn open(c: &ConnConfig) -> Res<Conn> {
        match c.kind {
            Kind::Sqlite => {
                if c.path.trim().is_empty() {
                    return Err("Choose a database file first.".into());
                }
                rusqlite::Connection::open(c.path.trim()).map(Conn::Sqlite).map_err(err)
            }
            Kind::Postgres => {
                let mut cfg = postgres::Config::new();
                cfg.host(&c.host)
                    .port(c.port)
                    .dbname(&c.database)
                    .user(&c.user)
                    .password(&c.password)
                    .application_name("RustDB Studio")
                    .connect_timeout(std::time::Duration::from_secs(10));
                // ponytail: no TLS; add postgres-native-tls when a server requires SSL.
                cfg.connect(postgres::NoTls).map(|c| Conn::Postgres(Box::new(c), false)).map_err(err)
            }
            Kind::MySql => {
                let opts = mysql::OptsBuilder::new()
                    .ip_or_hostname(Some(c.host.clone()))
                    .tcp_port(c.port)
                    .user(Some(c.user.clone()))
                    .pass(Some(c.password.clone()))
                    .db_name((!c.database.is_empty()).then(|| c.database.clone()));
                mysql::Conn::new(opts).map(Conn::MySql).map_err(err)
            }
        }
    }

    /// Run one statement. Row-returning statements keep at most `limit` rows.
    pub fn query(&mut self, sql: &str, limit: usize) -> Res<QueryResult> {
        let mut out = QueryResult::default();
        match self {
            Conn::Sqlite(db) => {
                let mut st = db.prepare(sql).map_err(err)?;
                let n = st.column_count();
                if n == 0 {
                    out.affected = Some(st.raw_execute().map_err(err)? as u64);
                    return Ok(out);
                }
                out.columns = st.column_names().map(|s| s.to_string()).collect();
                let mut rows = st.raw_query();
                while let Some(r) = rows.next().map_err(err)? {
                    if out.rows.len() >= limit {
                        out.truncated = true;
                        break;
                    }
                    out.rows.push((0..n).map(|i| sqlite_text(r.get_ref(i).ok())).collect());
                }
            }
            Conn::Postgres(db, in_tx) => {
                let head = leading_keyword(sql);
                // A plain SELECT runs through a cursor so only `limit + 1` rows ever leave the server
                // (simple_query alone downloads the whole table before we can cut it).
                // Inside an open transaction (manual commit) a savepoint keeps the person's pending changes safe.
                let cursorable = matches!(head.as_str(), "SELECT" | "WITH" | "VALUES" | "TABLE")
                    && limit != usize::MAX
                    && !sql.to_ascii_uppercase().contains(" INTO ");
                if cursorable {
                    let body = sql.trim().trim_end_matches(';');
                    let (open, close, undo) = if *in_tx {
                        ("SAVEPOINT rdb_sp", "CLOSE rdb_cursor; RELEASE SAVEPOINT rdb_sp", "ROLLBACK TO SAVEPOINT rdb_sp")
                    } else {
                        ("BEGIN READ ONLY", "CLOSE rdb_cursor; COMMIT", "ROLLBACK")
                    };
                    let script = format!(
                        "{open}; DECLARE rdb_cursor NO SCROLL CURSOR FOR {body}\n; FETCH FORWARD {} FROM rdb_cursor",
                        limit.saturating_add(1)
                    );
                    match db.simple_query(&script) {
                        Ok(msgs) => {
                            let _ = db.simple_query(close);
                            collect_pg(msgs, limit, &mut out);
                            out.affected = None;
                            return Ok(out);
                        }
                        // Not cursor-friendly (e.g. a data-changing WITH): undo and run it plainly below.
                        Err(_) => {
                            let _ = db.simple_query(undo);
                        }
                    }
                }
                collect_pg(db.simple_query(sql).map_err(err)?, limit, &mut out);
                match head.as_str() {
                    "BEGIN" | "START" => *in_tx = true,
                    "COMMIT" | "END" | "ABORT" => *in_tx = false,
                    "ROLLBACK" if !sql.to_ascii_uppercase().contains(" TO ") => *in_tx = false,
                    _ => {}
                }
            }
            Conn::MySql(db) => {
                use mysql::prelude::Queryable;
                let mut res = db.query_iter(sql).map_err(err)?;
                if let Some(set) = res.iter() {
                    let cols = set.columns();
                    out.columns = cols.as_ref().iter().map(|c| c.name_str().to_string()).collect();
                    let affected = set.affected_rows();
                    // ponytail: MySQL still streams the remaining rows past `limit` (the protocol needs it);
                    // this runs in the background and can be cancelled, so the window stays responsive.
                    for row in set {
                        let row = row.map_err(err)?;
                        if out.rows.len() >= limit {
                            out.truncated = true;
                            continue;
                        }
                        out.rows.push(row.unwrap().into_iter().map(mysql_text).collect());
                    }
                    if out.columns.is_empty() {
                        out.affected = Some(affected);
                    }
                };
            }
        }
        Ok(out)
    }

    pub fn kind(&self) -> Kind {
        match self {
            Conn::Sqlite(_) => Kind::Sqlite,
            Conn::Postgres(..) => Kind::Postgres,
            Conn::MySql(_) => Kind::MySql,
        }
    }

    /// Foreign keys in a schema: (table, column, referenced table, referenced column).
    pub fn foreign_keys(&mut self, schema: &str) -> Res<Vec<(String, String, String, String)>> {
        let k = self.kind();
        let s = k.literal(&Some(schema.into()));
        let rows = match k {
            Kind::Sqlite => {
                let mut out = vec![];
                for (t, view) in self.tables("main")? {
                    if view {
                        continue;
                    }
                    // Rows: id, seq, table, from, to, …
                    let r = self.query(&format!("PRAGMA foreign_key_list({})", k.ident(&t)), usize::MAX)?;
                    for row in r.rows {
                        let g = |i: usize| row.get(i).cloned().flatten().unwrap_or_default();
                        out.push(vec![t.clone(), g(3), g(2), g(4)]);
                    }
                }
                out
            }
            Kind::Postgres => self.strings(&format!(
                "SELECT kcu.table_name, kcu.column_name, ccu.table_name, ccu.column_name \
                 FROM information_schema.table_constraints tc \
                 JOIN information_schema.key_column_usage kcu \
                   ON kcu.constraint_name = tc.constraint_name AND kcu.table_schema = tc.table_schema \
                 JOIN information_schema.constraint_column_usage ccu \
                   ON ccu.constraint_name = tc.constraint_name AND ccu.constraint_schema = tc.table_schema \
                 WHERE tc.constraint_type = 'FOREIGN KEY' AND tc.table_schema = {s}"
            ))?,
            Kind::MySql => self.strings(&format!(
                "SELECT table_name, column_name, referenced_table_name, referenced_column_name \
                 FROM information_schema.key_column_usage \
                 WHERE referenced_table_name IS NOT NULL AND table_schema = {s}"
            ))?,
        };
        Ok(rows.into_iter().filter(|r| r.len() >= 4).map(|r| (r[0].clone(), r[1].clone(), r[2].clone(), r[3].clone())).collect())
    }

    /// Compact "schema.table(column type, …)" list for the AI assistant, cut at `max_chars`.
    pub fn schema_summary(&mut self, max_chars: usize) -> Res<String> {
        let rows: Vec<Vec<String>> = match self.kind() {
            Kind::Sqlite => {
                let mut out = vec![];
                for (t, _) in self.tables("main")? {
                    for c in self.columns("main", &t)? {
                        out.push(vec!["main".into(), t.clone(), c.name, c.data_type]);
                    }
                }
                out
            }
            Kind::Postgres => self.strings(
                "SELECT table_schema, table_name, column_name, data_type FROM information_schema.columns \
                 WHERE table_schema NOT IN ('pg_catalog','information_schema') AND table_schema NOT LIKE 'pg_toast%' \
                 ORDER BY table_schema, table_name, ordinal_position LIMIT 5000",
            )?,
            Kind::MySql => self.strings(
                "SELECT table_schema, table_name, column_name, column_type FROM information_schema.columns \
                 WHERE table_schema NOT IN ('mysql','information_schema','performance_schema','sys') \
                 ORDER BY table_schema, table_name, ordinal_position LIMIT 5000",
            )?,
        };
        let mut out = String::new();
        let mut i = 0;
        while i < rows.len() {
            let (s, t) = (&rows[i][0], &rows[i][1]);
            let mut cols = vec![];
            while i < rows.len() && &rows[i][0] == s && &rows[i][1] == t {
                cols.push(format!("{} {}", rows[i][2], rows[i][3]));
                i += 1;
            }
            let line = format!("{s}.{t}({})\n", cols.join(", "));
            if out.len() + line.len() > max_chars {
                out += "… (more tables not listed)\n";
                break;
            }
            out += &line;
        }
        Ok(out)
    }

    /// Statement that opens a transaction on this engine.
    pub fn begin_sql(&self) -> &'static str {
        match self {
            Conn::MySql(_) => "START TRANSACTION",
            _ => "BEGIN",
        }
    }

    /// Something that can stop a running query from another thread.
    pub fn cancel_handle(&self, cfg: &ConnConfig) -> CancelHandle {
        match self {
            Conn::Sqlite(db) => CancelHandle::Sqlite(db.get_interrupt_handle()),
            Conn::Postgres(db, _) => CancelHandle::Postgres(db.cancel_token()),
            Conn::MySql(db) => CancelHandle::MySql(db.connection_id(), cfg.clone()),
        }
    }

    fn strings(&mut self, sql: &str) -> Res<Vec<Vec<String>>> {
        Ok(self
            .query(sql, usize::MAX)?
            .rows
            .into_iter()
            .map(|r| r.into_iter().map(Option::unwrap_or_default).collect())
            .collect())
    }

    pub fn schemas(&mut self) -> Res<Vec<String>> {
        let sql = match self.kind() {
            Kind::Sqlite => return Ok(vec!["main".into()]),
            Kind::Postgres => "SELECT schema_name FROM information_schema.schemata \
                WHERE schema_name NOT IN ('pg_catalog','information_schema') \
                AND schema_name NOT LIKE 'pg_toast%' AND schema_name NOT LIKE 'pg_temp%' ORDER BY 1",
            Kind::MySql => "SELECT schema_name FROM information_schema.schemata \
                WHERE schema_name NOT IN ('mysql','information_schema','performance_schema','sys') ORDER BY 1",
        };
        Ok(self.strings(sql)?.into_iter().map(|mut r| r.remove(0)).collect())
    }

    /// (name, is_view) for every table and view in a schema.
    pub fn tables(&mut self, schema: &str) -> Res<Vec<(String, bool)>> {
        let k = self.kind();
        let sql = match k {
            Kind::Sqlite => "SELECT name, type FROM sqlite_master WHERE type IN ('table','view') \
                AND name NOT LIKE 'sqlite_%' ORDER BY name"
                .to_string(),
            _ => format!(
                "SELECT table_name, table_type FROM information_schema.tables \
                 WHERE table_schema = {} ORDER BY 1",
                k.literal(&Some(schema.into()))
            ),
        };
        Ok(self
            .strings(&sql)?
            .into_iter()
            .map(|r| (r[0].clone(), r[1].to_uppercase().contains("VIEW")))
            .collect())
    }

    pub fn columns(&mut self, schema: &str, table: &str) -> Res<Vec<ColumnInfo>> {
        let k = self.kind();
        let (s, t) = (k.literal(&Some(schema.into())), k.literal(&Some(table.into())));
        let rows = match k {
            Kind::Sqlite => {
                let r = self.query(&format!("PRAGMA table_info({})", k.ident(table)), usize::MAX)?;
                return Ok(r
                    .rows
                    .into_iter()
                    .map(|r| ColumnInfo {
                        name: r[1].clone().unwrap_or_default(),
                        data_type: r[2].clone().unwrap_or_default(),
                        nullable: r[3].as_deref() == Some("0"),
                        default: r[4].clone(),
                        primary_key: r[5].as_deref().is_some_and(|p| p != "0"),
                    })
                    .collect());
            }
            Kind::Postgres => self.query(
                &format!(
                    "SELECT c.column_name, \
                       CASE WHEN c.character_maximum_length IS NOT NULL \
                         THEN c.data_type || '(' || c.character_maximum_length || ')' ELSE c.data_type END, \
                       c.is_nullable, c.column_default, \
                       EXISTS (SELECT 1 FROM information_schema.table_constraints tc \
                         JOIN information_schema.key_column_usage k \
                           ON k.constraint_name = tc.constraint_name AND k.table_schema = tc.table_schema \
                         WHERE tc.constraint_type = 'PRIMARY KEY' AND tc.table_schema = c.table_schema \
                           AND tc.table_name = c.table_name AND k.column_name = c.column_name)::text \
                     FROM information_schema.columns c \
                     WHERE c.table_schema = {s} AND c.table_name = {t} ORDER BY c.ordinal_position"
                ),
                usize::MAX,
            )?,
            Kind::MySql => self.query(
                &format!(
                    "SELECT column_name, column_type, is_nullable, column_default, \
                       IF(column_key = 'PRI', 'true', 'false') \
                     FROM information_schema.columns \
                     WHERE table_schema = {s} AND table_name = {t} ORDER BY ordinal_position"
                ),
                usize::MAX,
            )?,
        };
        Ok(rows
            .rows
            .into_iter()
            .map(|r| ColumnInfo {
                name: r[0].clone().unwrap_or_default(),
                data_type: r[1].clone().unwrap_or_default(),
                nullable: r[2].as_deref() == Some("YES"),
                default: r[3].clone(),
                primary_key: r[4].as_deref() == Some("true"),
            })
            .collect())
    }

    /// CREATE statement for a table or view.
    pub fn ddl(&mut self, schema: &str, table: &str) -> Res<String> {
        let k = self.kind();
        match k {
            Kind::Sqlite => {
                let r = self.strings(&format!(
                    "SELECT sql FROM sqlite_master WHERE name = {} \
                     UNION ALL SELECT sql FROM sqlite_master WHERE tbl_name = {0} AND type = 'index' AND sql IS NOT NULL",
                    k.literal(&Some(table.into()))
                ))?;
                Ok(r.into_iter().map(|r| format!("{};", r[0])).collect::<Vec<_>>().join("\n\n"))
            }
            Kind::MySql => {
                let r = self.query(&format!("SHOW CREATE TABLE {}", k.qualified(schema, table)), 1)?;
                Ok(r.rows.first().and_then(|r| r.get(1).cloned().flatten()).unwrap_or_default() + ";")
            }
            Kind::Postgres => {
                // ponytail: rebuilt from information_schema (columns + PK only); pg_dump has the full truth.
                let cols = self.columns(schema, table)?;
                let mut lines: Vec<String> = cols
                    .iter()
                    .map(|c| {
                        let mut l = format!("    {} {}", k.ident(&c.name), c.data_type);
                        if !c.nullable {
                            l += " NOT NULL";
                        }
                        if let Some(d) = &c.default {
                            l += &format!(" DEFAULT {d}");
                        }
                        l
                    })
                    .collect();
                let pk: Vec<_> = cols.iter().filter(|c| c.primary_key).map(|c| k.ident(&c.name)).collect();
                if !pk.is_empty() {
                    lines.push(format!("    PRIMARY KEY ({})", pk.join(", ")));
                }
                Ok(format!("CREATE TABLE {} (\n{}\n);", k.qualified(schema, table), lines.join(",\n")))
            }
        }
    }
}

fn sqlite_text(v: Option<rusqlite::types::ValueRef>) -> Option<String> {
    use rusqlite::types::ValueRef as V;
    match v? {
        V::Null => None,
        V::Integer(i) => Some(i.to_string()),
        V::Real(f) => Some(f.to_string()),
        V::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        V::Blob(b) => Some(format!("[BLOB {} bytes]", b.len())),
    }
}

fn mysql_text(v: mysql::Value) -> Option<String> {
    use mysql::Value as V;
    match v {
        V::NULL => None,
        V::Bytes(b) => Some(String::from_utf8_lossy(&b).into_owned()),
        V::Int(i) => Some(i.to_string()),
        V::UInt(u) => Some(u.to_string()),
        V::Float(f) => Some(f.to_string()),
        V::Double(f) => Some(f.to_string()),
        V::Date(y, mo, d, h, mi, s, us) => Some(if (h, mi, s, us) == (0, 0, 0, 0) {
            format!("{y:04}-{mo:02}-{d:02}")
        } else {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
        }),
        V::Time(neg, d, h, m, s, _) => {
            Some(format!("{}{:02}:{m:02}:{s:02}", if neg { "-" } else { "" }, d * 24 + h as u32))
        }
    }
}

/// Split a script into statements on `;`, ignoring semicolons inside quotes and comments.
/// Returns (start, end) byte ranges of each non-empty statement.
pub fn split_statements(sql: &str) -> Vec<(usize, usize)> {
    let b = sql.as_bytes();
    let (mut out, mut start, mut i) = (Vec::new(), 0, 0);
    let push = |s: usize, e: usize, out: &mut Vec<(usize, usize)>| {
        if !strip_comments(&sql[s..e]).trim().is_empty() {
            out.push((s, e));
        }
    };
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b';' => {
                push(start, i, &mut out);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    push(start, b.len().max(start), &mut out);
    out
}

fn strip_comments(s: &str) -> String {
    s.lines().map(|l| l.split("--").next().unwrap_or("")).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn splits_and_queries() {
        let s = "select 1; select ';' -- x;\n; /* ; */ select 2";
        let parts: Vec<_> = split_statements(s).iter().map(|&(a, b)| s[a..b].trim().to_string()).collect();
        assert_eq!(parts, ["select 1", "select ';' -- x;", "/* ; */ select 2"]);
        assert_eq!(leading_keyword("-- hi\n /* x */ (select 1)"), "SELECT");
        assert_eq!(leading_keyword("  with t as (select 1) select * from t"), "WITH");
        assert!(is_read_only("select * from t") && is_read_only("with a as (select 1) select * from a"));
        assert!(!is_read_only("with a as (delete from t returning *) select * from a"));
        assert!(!is_read_only("update t set a = 1") && !is_read_only("select 1 into x"));
        assert!(is_read_only("explain analyze select * from t") && is_read_only("explain delete from t"));
        assert!(!is_read_only("EXPLAIN (ANALYZE) DELETE FROM t"));
        assert_eq!(Kind::MySql.literal(&Some("a'\\".into())), "'a''\\\\'");

        let mut c = Conn::Sqlite(rusqlite::Connection::open_in_memory().unwrap());
        c.query("create table t (id integer primary key, n text)", 10).unwrap();
        assert_eq!(c.query("insert into t (n) values ('a'),(null)", 10).unwrap().affected, Some(2));
        let r = c.query("select * from t", 1).unwrap();
        assert_eq!((r.rows.len(), r.truncated, r.rows[0][1].as_deref()), (1, true, Some("a")));
        assert!(c.columns("main", "t").unwrap()[0].primary_key);
    }
}
