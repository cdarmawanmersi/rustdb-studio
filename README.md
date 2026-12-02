# RustDB Studio

A desktop database manager written in Rust (eframe/egui), in the spirit of DBeaver.

## Features

- Connections to **SQLite**, **PostgreSQL** and **MySQL / MariaDB** (saved between runs, with a connection test)
- Database navigator: connections → schemas → tables / views → columns, with filter and right-click actions
- VS Code–style editor: line numbers, current-line and matching-bracket highlight, VS Code colours and Consolas font,
  Tab/Shift+Tab indent, Ctrl+/ comment, Alt+↑/↓ move lines, auto-closing brackets and quotes, "Ln, Col" status line
- SQL editor: syntax highlighting, autocomplete (tables, columns, aliases, keywords; Ctrl+Space), Ctrl+Enter runs the statement under the cursor, Alt+X runs the script
- Queries run in the background with a Cancel button; PostgreSQL SELECTs fetch through a cursor so only the shown rows leave the server; "Fetch next" loads more
- Response time for every query (result tab, footer and status bar)
- Result grid with sorting, copy, CSV export
- Table view: Properties, Data (filter, sort, paging, edit / add / delete rows saved in one transaction) and DDL
- Query history
- SQL formatter (✨ Format / Ctrl+Shift+F)
- Value viewer for long text and JSON (pretty-printed), follows the selected cell
- Export results as CSV, Excel (.xlsx), JSON or SQL INSERT statements (or copy them)
- Saved query snippets (⭐) in the left panel
- Visual EXPLAIN plan (📊 Explain, optional Analyze) with cost/time bars and full-scan warnings
- Light and dark themes, command palette (Ctrl+K), welcome screen, keyboard shortcuts (F1), pop-up notifications
- ER diagram of a schema: tables, keys and foreign-key links on a draggable, zoomable canvas
- Development / Test / Production flag per connection; Production defaults to manual commit (Commit / Rollback in the toolbar), switchable auto / manual commit
- AI assistant panel using your local [Claude Code](https://docs.anthropic.com/en/docs/claude-code) (`claude` on PATH): ask about your data or for a query; it can see the table structure, editor SQL and result rows you choose to send, and SQL in its answers can be inserted or run with one click

## Build and run

```sh
cargo run --release
```

`--screenshot <file.png>` starts the app, draws about 120 frames, saves a picture of the window and exits.
Passing a SQLite file (`rustdb-studio.exe shop.sqlite`) opens it straight away.

## Windows installer

```sh
cargo install cargo-packager --locked   # once
cargo packager --release                # -> dist/rustdb-studio_<version>_x64-setup.exe
```

The installer is self-contained (all database drivers are built in) and installs for the current user without an
administrator prompt. It adds Start-menu and desktop shortcuts and an uninstaller, and opens `.sqlite` / `.sqlite3` /
`.db3` files with RustDB Studio. Settings, connections, snippets and AI chats live in your user profile, so they survive
updates and reinstalls. For a new version, bump `version` in `Cargo.toml` and run the packager again; installing it
over the old one updates in place. The icon is drawn by `assets/make_icon.py`.

## Publishing a release on GitHub

Installed copies (v0.1.3 and later) check GitHub for a newer release at start-up and offer to update in one click
(Help → Check for updates does it on demand). This needs the releases to be visible to the public, i.e. a public repository.

Releases are built by GitHub itself (`.github/workflows/release.yml`): push a version tag and three downloads appear
under **Releases** a few minutes later: the `.exe` installer (per user, no admin), an `.msi` (all users, for IT
roll-out) and a portable `.zip`. Nothing needs to be uploaded by hand.

```sh
# 1. set the new version in Cargo.toml, e.g. version = "0.2.0", and commit it
git tag -a v0.2.0 -m "RustDB Studio 0.2.0"
git push origin v0.2.0
```

Follow the build in the repository's **Actions** tab. The tag must match the `Cargo.toml` version (`v` + version),
otherwise the build stops with a clear message.
