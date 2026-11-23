# RustDB Studio

A desktop database manager written in Rust (eframe/egui), in the spirit of DBeaver.

## Features

- Connections to **SQLite**, **PostgreSQL** and **MySQL / MariaDB** (saved between runs, with a connection test)
- Database navigator: connections → schemas → tables / views → columns, with filter and right-click actions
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
