# Development notes (session handoff)

State and decisions so a new session can pick up without re-reading history.

## Layout

| File | What it holds |
|---|---|
| `src/db.rs` | Drivers (SQLite via rusqlite bundled, PostgreSQL via `postgres` NoTls, MySQL via `mysql` minimal-rust). Every engine returns text cells (`QueryResult`). Metadata (schemas, tables, columns, DDL), statement splitter, `leading_keyword`, `is_read_only`, `CancelHandle`. |
| `src/complete.rs` | Autocomplete logic: word at cursor, `alias.` qualifier, tables + aliases used in a query, ranking. Unit-tested. |
| `src/format.rs` | SQL formatter (`format_sql`) and the shared `KEYWORDS` list (highlighting, autocomplete, formatting). |
| `src/export.rs` | Export writers: `to_xlsx` (rust_xlsxwriter), `to_json`, `to_inserts`. |
| `src/plan.rs` | `explain_sql` per engine and `parse` of EXPLAIN output (PG JSON, MySQL JSON / ANALYZE text, SQLite QUERY PLAN) into `PlanNode`. |
| `src/er.rs` | `ErDiagram`: loads tables + `Conn::foreign_keys`, grid layout in connection order (max 80 tables), draws on an `egui::Scene`. |
| `src/editor.rs` | VS Code–style editor widget `editor::show` (line-number gutter, current-line + bracket highlight painted under the text via a reserved `Shape::Noop` slot, no wrapping with horizontal scroll, gutter click = go to line) + pure, tested edit ops (`indent`, `unindent`, `toggle_comment`, `move_lines`, `duplicate_lines`, `newline`, `auto_pair`, `matching_bracket`, `line_col`) applied in `handle_keys` before TextEdit sees the keys. `load_code_font` adds Consolas via a `FontProvider`. Used by SQL scripts and (read-only) the DDL tab. |
| `src/ux.rs` | Theme (`apply`, dark/light palette functions used everywhere: `accent/ok/err/muted/code_bg/syntax/er/…`), pop-up notifications (`notify` from anywhere + `draw_toasts`), palette search (`matches`). |
| `src/main.rs` | All UI (eframe/egui 0.37): App state, navigator tree, SQL editor tabs, result grid, table tabs (Properties / Data / DDL), dialogs, screenshot mode. |

## How things work

- **Background queries**: `start_sql` → `spawn_queries` takes the `Conn` out of `ConnEntry` (`busy = true`) and runs on a thread; `finish_sql` (polled every frame in `App::ui`) puts it back and fills results. Cancel = `db::CancelHandle`. While busy, `ConnEntry::connect` returns false; table tabs / navigator show a waiting note.
- **PostgreSQL big tables**: read-only SELECT/WITH/VALUES/TABLE run as `BEGIN READ ONLY; DECLARE rdb_cursor …; FETCH limit+1`, so only the shown rows leave the server. Skipped inside the user's own transaction (flag on `Conn::Postgres`). Falls back to plain `simple_query` on error.
- **Fetch next N**: re-runs a read-only statement with a bigger limit and replaces that result tab (`Grid.source`).
- **Response time**: f64 ms everywhere; `fmt_dur`, `dur_color`, `dur_badge`; shown on result tabs, results footer and status bar.
- **Environments & commit mode**: `ConnConfig.env` (Development / Test / Production, `#[serde(default)]` so old saves load) and `ConnConfig.auto_commit` (Production defaults to manual). Runtime state on `ConnEntry`: `auto_commit` (toolbar switch), `tx_open`, `tx_count`. In manual mode `spawn_queries` sends `BEGIN`/`START TRANSACTION` before the first non-read-only statement (reads never open a transaction); `note_statement` tracks typed BEGIN/COMMIT/ROLLBACK; `end_tx` commits/rolls back. Table-data saves join the open transaction behind `SAVEPOINT rdb_save`. Disconnect / Refresh / editing the connection are refused while a transaction is open. PG cursor fetch inside a transaction uses `SAVEPOINT rdb_sp`. Test/Prod show coloured tags (tree, tabs, toolbar) and a coloured editor border.
- **Production safety**: `start_sql` → `needs_confirmation` (Production + any non-read-only statement) parks statements in `SqlTab.confirm`; `sql_editor` shows a "Run on Production?" `egui::Modal` (also covers AI "Run" buttons). `App::exit_guard` cancels window close while any `tx_open` and offers Commit all / Roll back all / Cancel (skipped in screenshot mode). Note: a graceful CloseMainWindow from scripts now waits on that dialog if changes are pending.
- **Sidebar**: `egui::Panel::show_switched` slides between the full navigator ("navigator") and a 44 px icon strip ("nav_rail", `App::nav_rail`). State is `App.nav_collapsed`, saved in `Saved.nav_collapsed`; toggled with ◀ / ▶, Ctrl+B, View menu and palette. Tree ⬇ expand all / ⬆ collapse all sets `nav_force` for one frame, passed as `force` to `conn_tree` → `schema_body` → `table_node` (`CollapsingHeader::open`). Expand only opens connected databases (no slow connects) and never single tables (that would load every table's columns). `sidebar_collapsed()` decides the result each frame: a ◀/▶ button click wins over the panel's own (stale) `is_expanded` (tested). To test real clicks, inject pointer events in `App::raw_input_hook` (before the frame), not via `ctx.input_mut` mid-frame (egui has already read the pointer by then). `persist_egui_memory` is false in screenshot mode, so test pictures don't inherit tree/panel state.
- **AI chat history**: `ai::{Role, ChatMsg, Conversation}` (serde) saved in `Saved.ai_chats` (newest first, max 100). `App::ai_store` upserts the current chat after each question and answer (`AiChat.conv_id`). "🕘 Chats" list (`ai_history_list`): search across titles and messages, reopen (`ai_open_chat` restores msgs, Claude session id and schema flag), delete. Reopening a chat with no session id (or one Claude no longer has) sends `ai::transcript` of the last 12 messages so it continues with context. Switching chats is blocked while an answer is pending.
- **Productivity tools**: Format (Ctrl+Shift+F) rewrites the editor text. Explain → `start_explain` runs through `spawn_queries` with `Running.explain`, and `finish_sql` builds `SqlTab.plan`, shown as a "📊 Plan" result tab by `plan_ui`. ANALYZE is used only for read-only statements, and `is_read_only` treats EXPLAIN ANALYZE of a write as a write. Value viewer: `Grid.view_req` → `App.show_viewer` window follows `active_grid().sel`. Snippets: `App.snippets`, saved in `Saved.snippets` (serde default), left-panel tab plus the "⭐ Save snippet" dialog (same name replaces). `export_menu` sits in the SQL results and table Data toolbars. ER: `Action::OpenEr` from the schema/connection right-click menu opens `Tab::Er`; double-click a table to open its data.
- **UI/UX**: two-row top bar (menu with View/Help and a search box + theme switch; toolbar with the connection's env/commit controls on the right). Theme saved in `Saved.dark`. Don't hard-code colours: use `ux::*` so the light theme works. Status changes become pop-ups automatically (`last_status` diff); free functions call `ux::notify`. Global keys in `App::global_keys` (Ctrl+K/T/W/Tab, F1); `SHORTCUTS` feeds the F1 window and the welcome tips. The command palette (`command_palette`/`palette_entries`) loads table lists of open connections when shown. Closing a tab with a running query cancels it and parks it in `App.orphans` until the connection comes back. Numeric cells are right-aligned.
- **AI assistant** (`src/ai.rs` + `App::ai_*`): right panel, toggled by "🤖 AI Assistant". Runs the person's local Claude Code as `claude -p --output-format json --tools "" --strict-mcp-config --safe-mode --system-prompt … [--resume <session>]`, prompt on stdin, in an empty temp working dir, no console window (CREATE_NO_WINDOW), on a background thread with Cancel (kills the child). Context checkboxes: table structure (`Conn::schema_summary`, sent once per chat per connection), editor SQL, first 50 result rows as CSV. The system prompt names the engine and environment (Production → prefer read-only). ```sql blocks in answers get Copy / Insert into editor (`Action::InsertSql`) / Run in new script.
- **Table data editing**: only tables with a primary key; changes saved as DELETE/UPDATE/INSERT in one transaction (`save_changes`, unit-tested).
- **Persistence**: eframe storage key `"state"` (connections, open scripts, fetch size). Passwords kept only if "Save password" is ticked.

## Packaging

- Installer: `cargo packager --release` (cargo-packager 0.11.8, installed in ~/.cargo/bin). Config is in `[package.metadata.packager]` in Cargo.toml: NSIS, `installer-mode = "currentUser"` (note: *installer*-mode), output in `dist/` (git-ignored). Associates .sqlite/.sqlite3/.db3.
- `build.rs` embeds `assets/icon.ico` + product name via winresource (MSVC rc.exe); `assets/icon.png` is the window icon (`include_bytes!`). `assets/make_icon.py` (Pillow) redraws both. The image generator had no fal.ai key, so the icon is drawn in code.
- `sqlite_arg` picks a database file from the command line → `App::open_sqlite_file` reuses or adds the connection. With a file on first start, no sample DB is created.
- GitHub Releases: `.github/workflows/release.yml` builds the installer on windows-latest for tags `v*` (tag must equal `v` + Cargo.toml version) and attaches `dist/*-setup.exe` via softprops/action-gh-release. Tag v0.1.0 pushed 2026-11-23 (setup.exe only); v0.1.1 adds .msi (WiX, per-machine) and a portable .zip to every release. The repo is private, so the run can't be checked from outside; the person sees it under Actions / Releases.
- Release profile: thin LTO, stripped (exe ≈ 17.6 MB, installer ≈ 6.3 MB). Release builds have no console window (`windows_subsystem`).

## Traps

- "Feature X doesn't work": first check which exe the person runs (`Get-Process rustdb-studio | % Path`). The installed copy lives in `%LOCALAPPDATA%\RustDB Studio` and only updates from an installer. Help → About and the Help menu show the version. Real keystrokes can be tested by building to `--target-dir target/keytest`, starting it with a temporary `persistence_path` and sending `WScript.Shell.SendKeys` to that process id (Ctrl+/ verified to arrive as Key::Slash + ctrl and to toggle comments).

- Renderer is **glow** (`default-features = false`): the wgpu renderer randomly killed the process (exit 2173) on this machine. Keep the `system_fonts` feature or emoji icons render as boxes.
- eframe restores a saved minimized window (0×0 at -32000) even with `persist_window = false`; `App::rescue_window` fixes it. Screenshot mode uses its own `persistence_path` in the temp folder.
- `Response::has_focus()` also needs the OS window focused; autocomplete uses `memory().has_focus(id)` instead.
- If the app is open, `cargo build` can't replace the exe; close it normally first.
- Commits: author only the owner's git identity, **no co-author / attribution trailers**. Remote: `origin` → github.com/cdarmawanmersi/rustdb-studio, branch `main`.

## Not done yet

Roadmap ideas: CSV import; AI "explain this error" button and streamed answers; TLS/SSL connections, SSH tunnels, saving ER layouts, keeping a PG cursor open between "fetch next" pages, MySQL server-side early stop (it still streams past the limit, in the background).
