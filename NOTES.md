# Development notes (session handoff)

State and decisions so a new session can pick up without re-reading history.

## Layout

| File | What it holds |
|---|---|
| `src/db.rs` | Drivers (SQLite via rusqlite bundled, PostgreSQL via `postgres` NoTls, MySQL via `mysql` minimal-rust). Every engine returns text cells (`QueryResult`). Metadata (schemas, tables, columns, DDL), statement splitter, `leading_keyword`, `is_read_only`, `CancelHandle`. |
| `src/complete.rs` | Autocomplete logic: word at cursor, `alias.` qualifier, tables + aliases used in a query, ranking. Unit-tested. |
| `src/main.rs` | All UI (eframe/egui 0.37): App state, navigator tree, SQL editor tabs, result grid, table tabs (Properties / Data / DDL), dialogs, screenshot mode. |

## How things work

- **Background queries**: `start_sql` → `spawn_queries` takes the `Conn` out of `ConnEntry` (`busy = true`) and runs on a thread; `finish_sql` (polled every frame in `App::ui`) puts it back and fills results. Cancel = `db::CancelHandle`. While busy, `ConnEntry::connect` returns false; table tabs / navigator show a waiting note.
- **PostgreSQL big tables**: read-only SELECT/WITH/VALUES/TABLE run as `BEGIN READ ONLY; DECLARE rdb_cursor …; FETCH limit+1`, so only the shown rows leave the server. Skipped inside the user's own transaction (flag on `Conn::Postgres`). Falls back to plain `simple_query` on error.
- **Fetch next N**: re-runs a read-only statement with a bigger limit and replaces that result tab (`Grid.source`).
- **Response time**: f64 ms everywhere; `fmt_dur`, `dur_color`, `dur_badge`; shown on result tabs, results footer and status bar.
- **Environments & commit mode**: `ConnConfig.env` (Development / Test / Production, `#[serde(default)]` so old saves load) and `ConnConfig.auto_commit` (Production defaults to manual). Runtime state on `ConnEntry`: `auto_commit` (toolbar switch), `tx_open`, `tx_count`. In manual mode `spawn_queries` sends `BEGIN`/`START TRANSACTION` before the first non-read-only statement (reads never open a transaction); `note_statement` tracks typed BEGIN/COMMIT/ROLLBACK; `end_tx` commits/rolls back. Table-data saves join the open transaction behind `SAVEPOINT rdb_save`. Disconnect / Refresh / editing the connection are refused while a transaction is open. PG cursor fetch inside a transaction uses `SAVEPOINT rdb_sp`. Test/Prod show coloured tags (tree, tabs, toolbar) and a coloured editor border.
- **Production safety**: `start_sql` → `needs_confirmation` (Production + any non-read-only statement) parks statements in `SqlTab.confirm`; `sql_editor` shows a "Run on Production?" `egui::Modal` (also covers AI "Run" buttons). `App::exit_guard` cancels window close while any `tx_open` and offers Commit all / Roll back all / Cancel (skipped in screenshot mode). Note: a graceful CloseMainWindow from scripts now waits on that dialog if changes are pending.
- **AI assistant** (`src/ai.rs` + `App::ai_*`): right panel, toggled by "🤖 AI Assistant". Runs the person's local Claude Code as `claude -p --output-format json --tools "" --strict-mcp-config --safe-mode --system-prompt … [--resume <session>]`, prompt on stdin, in an empty temp working dir, no console window (CREATE_NO_WINDOW), on a background thread with Cancel (kills the child). Context checkboxes: table structure (`Conn::schema_summary`, sent once per chat per connection), editor SQL, first 50 result rows as CSV. The system prompt names the engine and environment (Production → prefer read-only). ```sql blocks in answers get Copy / Insert into editor (`Action::InsertSql`) / Run in new script.
- **Table data editing**: only tables with a primary key; changes saved as DELETE/UPDATE/INSERT in one transaction (`save_changes`, unit-tested).
- **Persistence**: eframe storage key `"state"` (connections, open scripts, fetch size). Passwords kept only if "Save password" is ticked.

## Traps

- Renderer is **glow** (`default-features = false`): the wgpu renderer randomly killed the process (exit 2173) on this machine. Keep the `system_fonts` feature or emoji icons render as boxes.
- eframe restores a saved minimized window (0×0 at -32000) even with `persist_window = false`; `App::rescue_window` fixes it. Screenshot mode uses its own `persistence_path` in the temp folder.
- `Response::has_focus()` also needs the OS window focused; autocomplete uses `memory().has_focus(id)` instead.
- If the app is open, `cargo build` can't replace the exe; close it normally first.
- Commits: author only the owner's git identity, **no co-author / attribution trailers**. Remote: `origin` → github.com/cdarmawanmersi/rustdb-studio, branch `main`.

## Not done yet

Roadmap ideas, best first: SQL formatter (Ctrl+Shift+F); value viewer panel (JSON pretty-print, long text); export results as Excel / JSON / INSERT statements and CSV import; saved query snippets / favourites; visual EXPLAIN plan; ER diagram of a schema; AI "explain this error" button and streamed answers; TLS/SSL connections, SSH tunnels, ER diagrams, data import, keeping a PG cursor open between "fetch next" pages, MySQL server-side early stop (it still streams past the limit, in the background).
