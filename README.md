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

## Build and run

```sh
cargo run --release
```

`--screenshot <file.png>` starts the app, draws about 120 frames, saves a picture of the window and exits.
