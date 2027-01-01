<img src="assets/burrow.svg" width="96" alt="Burrow logo">

# Burrow

A small, fast desktop client for **PostgreSQL**, **MySQL / MariaDB** and **SQLite**, written
in Rust. It connects to databases on this machine or on a remote server through an SSH
tunnel, and opens SQLite database files.
It is a native program: no browser engine, no Java, no Electron.

![A SQL console with the database explorer on the left and query results below](assets/screenshots/console.png)

## Install

You need Rust 1.96 or newer (<https://rustup.rs>) and a C compiler (`sudo apt install gcc`).
SQLite itself is built into the program.

```bash
./install.sh
```

This builds the program, installs it to `~/.local/bin/burrow` and adds it to your
applications menu. `./install.sh --remove` uninstalls it. To run without installing:

```bash
cargo run --release
```

Exporting and importing whole PostgreSQL and MySQL databases uses the official tools
(`pg_dump`, `psql`, `mysqldump`, `mysql`). Everything else, including SQLite, works without
them. To install them:

```bash
sudo apt install postgresql-client mysql-client
```

## Connect

Press **+ Connection**, fill in the form and press **Test**.

For a remote database, tick **Connect through an SSH tunnel**. *Host* is then the address
as seen **from the SSH server**, which is usually `localhost`. You can log in with a private
key, a password or your SSH agent. The first time you connect to a server you are shown its
key fingerprint; if the key changes later, the connection is refused.

![The new connection form with the SSH tunnel options open](assets/screenshots/ssh.png)

In the sidebar each connection has the logo of its database: an elephant for PostgreSQL, a
dolphin for MySQL, a seal for MariaDB, a page for SQLite. MariaDB is recognised the first time you connect. The
dot on the logo is green when connected, amber while connecting and red after an error.

### SQLite

Choose **SQLite** in the form and pick the file with **Browse…**. Any SQLite database works,
whatever its name ends in. If the file does not exist, Burrow says so, and only creates a new
database when you tick the box for it.

![A SQLite database with its tables, a query and the result](assets/screenshots/sqlite.png)

- Each value keeps its type when you edit it: a number stays a number, text stays text. Binary
  data is shown and typed as `0x…`.
- Tables without a primary key are edited by their row number, shown as the first column.
- Other programs can use the file at the same time. If one of them is writing, Burrow waits up
  to 5 seconds and then tells you that the database is locked.
- Foreign keys are enforced. `PRAGMA foreign_keys=OFF` turns that off for one console.
- SQLite needs to write to the folder of the file as well. Without that permission, or when a
  sandbox hands over only the file, the database can be read but not changed.

## What it does

- **Explorer**: databases, schemas, tables, views, routines, sequences, triggers (SQLite),
  columns and indexes.
  Right-click to create, rename, truncate or drop. You always see the SQL before it runs.
- **SQL consoles**: highlighting, suggestions for tables and columns, run the current
  statement, the selection or everything, format like DataGrip, cancel, explain,
  transactions with commit and roll back. Consoles are saved and come back when you restart.
- **Editable results**: double-click a cell in a query result, change it and press **Save**
  (or Ctrl+S). Works for a query on one table that includes its key; joins, unions, grouped
  queries and views are read-only. In an open transaction the change waits for your commit.
- **Table data**: edit cells, add and delete rows, filter, sort, page, follow foreign keys.
  Changes are collected and saved together: either all of them succeed or none is applied.
- **Export and import databases** as `.sql` or `.dump` files, see [below](#export-and-import).
- **Export rows** of a table or query to CSV, JSON or SQL inserts, straight to disk, at any size.
- **Safety**: asks before `DELETE` or `UPDATE` without `WHERE`, `DROP` and `TRUNCATE`;
  read-only connections; warns before closing with unsaved rows, an open transaction or an
  export or import that is still running.

Rows can be edited only in tables with a primary key (or a unique, non-null key). In SQLite
every ordinary table works.

![Table data in the light theme, with two edited rows waiting to be saved](assets/screenshots/table.png)

## Export and import

Right-click a database in the sidebar.

**Export database…** saves all of it to a file. **Browse…** picks the folder and the name.

![The export window with the format, what to include and where to save](assets/screenshots/export.png)

| Format | PostgreSQL | MySQL / MariaDB | SQLite |
| --- | --- | --- | --- |
| `.sql` | SQL script | SQL script | SQL script, also for `sqlite3` |
| `.dump` | Compressed archive, also for `pg_restore` | The same SQL script: there is no other format | Not offered |

You can include everything, only the structure or only the data. For PostgreSQL, owners and
permissions are left out unless you tick them, so the file also loads on a server with other
users.

**Import .sql or .dump…** loads a file into the database. The kind of file is recognised by its
content, not its name.

- PostgreSQL: import into an empty database. If something fails everything is undone, unless
  the file has its own `COMMIT`.
- MySQL / MariaDB: tables with the same names are usually replaced, and what ran before an
  error stays.
- SQLite: tables that already exist are not replaced. Either the whole file is imported or
  nothing changes.
- Only import files you trust, because they can run any SQL.
- Read-only connections cannot import.

Both work through SSH, can be stopped, and can go on in the background while you work.

## Shortcuts

| Keys | Action |
| --- | --- |
| Ctrl+Enter | Run the selection or the statement at the cursor |
| Ctrl+Shift+Enter | Run the whole console |
| Ctrl+Space | Suggest names |
| Ctrl+Alt+L | Format the selection, or the whole console |
| Ctrl+/ | Comment or uncomment |
| Ctrl+T, Ctrl+W, Ctrl+Tab | New console, close tab, next tab |
| Enter, F2 or typing | Edit a cell |
| Delete | Mark rows for deletion |
| Ctrl+S | Save row changes, in a table or a query result |
| Ctrl+C, Ctrl+V | Copy and paste cells |
| F5 | Refresh the table |
| Ctrl+Plus, Ctrl+Minus | Zoom |

## Memory

Queries load only as many rows as the limit in the console's top right corner (500 by
default), even if the result has millions. Exports are streamed and never held in memory.
The number in the bottom right corner is what the program is using now. It leaves out the
program's own code, about 10 MB, which the table below includes. Neither counts the database
export and import tools, which run next to Burrow.

Measured with version 0.1.0 on Ubuntu 26.04:

| State | Own memory |
| --- | --- |
| Just started | 32 MB |
| Connected through SSH, table open | 35 MB |
| 100,000 rows of 12 columns loaded | 53 MB |
| After closing that result | 35 MB |

Version 0.2.0, with SQLite built in, uses 35 MB when just started and 38 MB with a SQLite
database open.

System monitors may show around 100 MB because they also count graphics libraries that are
shared with other programs.

## Where things are stored

- Connections, consoles and history: `~/.config/burrow`, readable only by you.
- Passwords: the system keyring (GNOME Keyring, KWallet), never in those files. Without a
  keyring you are asked for the password each time.
- Statements containing the word `password` are left out of the history. Text you leave in
  a console is saved as it is.
- Trusted SSH servers: your normal `~/.ssh/known_hosts`.

## Tests

```bash
cargo test
```

This includes the SQLite tests, which use temporary files. The other integration tests start PostgreSQL, MySQL, MariaDB and an SSH server in Docker:

```bash
tests/servers.sh up && tests/servers.sh test; tests/servers.sh down
```
