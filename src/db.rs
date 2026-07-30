use anyhow::{anyhow, Context, Result};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, ToSql};
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: i64 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub ts_ms: i64,
    pub session: Option<String>,
    pub host: Option<String>,
    pub cwd: String,
    /// Exit status, when the shell reported one.
    pub exit_code: Option<i64>,
    /// Wall clock runtime, when the shell was able to measure it.
    pub duration_ms: Option<i64>,
    pub command: String,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ExitFilter {
    #[default]
    Any,
    Exactly(i64),
    NonZero,
}

#[derive(Debug, Default)]
pub struct Query {
    pub text: Option<String>,
    pub cwd: Option<String>,
    pub session: Option<String>,
    pub since_ms: Option<i64>,
    pub exit: ExitFilter,
    /// Collapse repeated command lines, keeping the most recent occurrence.
    pub unique: bool,
    /// Maximum rows to return. `None` returns every match.
    pub limit: Option<i64>,
}

/// `${XDG_DATA_HOME:-$HOME/.local/share}/cli-history/history.db`.
pub fn default_path() -> Result<PathBuf> {
    let data_home = match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let home = std::env::var_os("HOME")
                .ok_or_else(|| anyhow!("neither XDG_DATA_HOME nor HOME is set"))?;
            PathBuf::from(home).join(".local/share")
        }
    };
    Ok(data_home.join("cli-history/history.db"))
}

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::prepare(conn)
    }

    /// Opens an existing database without the ability to write to it, and without
    /// running migrations. For ad hoc queries.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {} read-only", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Self { conn })
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::prepare(Connection::open_in_memory()?)
    }

    fn prepare(conn: Connection) -> Result<Self> {
        // WAL keeps concurrent shells from serialising on the writer lock; the
        // busy timeout absorbs the overlap that remains.
        // `PRAGMA journal_mode` answers with the resulting mode, so it has to be
        // run as a query rather than through `pragma_update`.
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let db = Self { conn };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version >= SCHEMA_VERSION {
            return Ok(());
        }
        if version < 1 {
            self.conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS commands (
                     id        INTEGER PRIMARY KEY,
                     ts_ms     INTEGER NOT NULL,
                     session   TEXT,
                     host      TEXT,
                     cwd       TEXT NOT NULL,
                     exit_code INTEGER NOT NULL,
                     command   TEXT NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS commands_ts_ms ON commands(ts_ms);
                 CREATE INDEX IF NOT EXISTS commands_cwd ON commands(cwd);
                 CREATE INDEX IF NOT EXISTS commands_session ON commands(session, id);",
            )?;
        }
        if version < 2 {
            self.conn
                .execute_batch("ALTER TABLE commands ADD COLUMN duration_ms INTEGER")?;
        }
        if version < 3 {
            // Dropping NOT NULL from exit_code needs a table rebuild. Indexes go
            // with the dropped table, so they are recreated afterwards.
            self.conn.execute_batch(
                "BEGIN;
                 CREATE TABLE commands_v3 (
                     id          INTEGER PRIMARY KEY,
                     ts_ms       INTEGER NOT NULL,
                     session     TEXT,
                     host        TEXT,
                     cwd         TEXT NOT NULL,
                     exit_code   INTEGER,
                     duration_ms INTEGER,
                     command     TEXT NOT NULL
                 );
                 INSERT INTO commands_v3
                     (id, ts_ms, session, host, cwd, exit_code, duration_ms, command)
                 SELECT id, ts_ms, session, host, cwd, exit_code, duration_ms, command
                 FROM commands;
                 DROP TABLE commands;
                 ALTER TABLE commands_v3 RENAME TO commands;
                 CREATE INDEX IF NOT EXISTS commands_ts_ms ON commands(ts_ms);
                 CREATE INDEX IF NOT EXISTS commands_cwd ON commands(cwd);
                 CREATE INDEX IF NOT EXISTS commands_session ON commands(session, id);
                 COMMIT;",
            )?;
        }
        self.conn
            .pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(())
    }

    /// Inserts `entry` unless it repeats the previous command of the same session.
    /// Returns whether a row was written.
    pub fn insert(&self, entry: &Entry) -> Result<bool> {
        // Insertion order is the right notion here: what did this shell run last,
        // regardless of the timestamps of anything backfilled since.
        let previous: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT cwd, command FROM commands
                 WHERE session IS ?1 ORDER BY id DESC LIMIT 1",
                params![entry.session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if previous.as_ref() == Some(&(entry.cwd.clone(), entry.command.clone())) {
            return Ok(false);
        }
        self.write(entry)?;
        Ok(true)
    }

    /// Inserts every entry, skipping rows already present verbatim. Used by `import`,
    /// which must stay idempotent across repeated runs over the same log files.
    pub fn insert_unique(&self, entry: &Entry) -> Result<bool> {
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM commands
                 WHERE ts_ms = ?1 AND cwd = ?2 AND exit_code IS ?3 AND command = ?4)",
            params![entry.ts_ms, entry.cwd, entry.exit_code, entry.command],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(false);
        }
        self.write(entry)?;
        Ok(true)
    }

    fn write(&self, entry: &Entry) -> Result<()> {
        self.conn.execute(
            "INSERT INTO commands (ts_ms, session, host, cwd, exit_code, duration_ms, command)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.ts_ms,
                entry.session,
                entry.host,
                entry.cwd,
                entry.exit_code,
                entry.duration_ms,
                entry.command
            ],
        )?;
        Ok(())
    }

    pub fn transaction<T>(&mut self, work: impl FnOnce(&Db) -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN")?;
        match work(self) {
            Ok(value) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(value)
            }
            Err(error) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    /// Newest match first.
    pub fn search(&self, query: &Query) -> Result<Vec<Entry>> {
        let mut sql =
            String::from("SELECT ts_ms, session, host, cwd, exit_code, duration_ms, command");
        if query.unique {
            // SQLite resolves the bare columns above from the row holding this
            // maximum, which is what makes "most recent occurrence" correct. Only
            // one min/max aggregate may appear or that guarantee is lost, so this
            // is the sole aggregate in the query.
            sql.push_str(", MAX(ts_ms)");
        }
        sql.push_str(" FROM commands WHERE 1 = 1");
        let mut binds: Vec<Box<dyn ToSql>> = Vec::new();

        if let Some(text) = &query.text {
            sql.push_str(" AND command LIKE ?");
            sql.push_str(&(binds.len() + 1).to_string());
            binds.push(Box::new(format!("%{}%", escape_like(text))));
            sql.push_str(" ESCAPE '\\'");
        }
        if let Some(cwd) = &query.cwd {
            sql.push_str(" AND cwd = ?");
            sql.push_str(&(binds.len() + 1).to_string());
            binds.push(Box::new(cwd.clone()));
        }
        if let Some(session) = &query.session {
            sql.push_str(" AND session = ?");
            sql.push_str(&(binds.len() + 1).to_string());
            binds.push(Box::new(session.clone()));
        }
        if let Some(since_ms) = query.since_ms {
            sql.push_str(" AND ts_ms >= ?");
            sql.push_str(&(binds.len() + 1).to_string());
            binds.push(Box::new(since_ms));
        }
        match query.exit {
            ExitFilter::Any => {}
            ExitFilter::Exactly(code) => {
                sql.push_str(" AND exit_code = ?");
                sql.push_str(&(binds.len() + 1).to_string());
                binds.push(Box::new(code));
            }
            // Both forms exclude rows with an unrecorded status, since SQL
            // comparisons against NULL are never true.
            ExitFilter::NonZero => sql.push_str(" AND exit_code != 0"),
        }
        // Ordered by when the command ran, not by when the row was written, so
        // imported or otherwise backfilled history sorts into its rightful place.
        if query.unique {
            sql.push_str(" GROUP BY command ORDER BY MAX(ts_ms) DESC, command ASC LIMIT ?");
        } else {
            sql.push_str(" ORDER BY ts_ms DESC, id DESC LIMIT ?");
        }
        sql.push_str(&(binds.len() + 1).to_string());
        // SQLite treats a negative LIMIT as unbounded.
        binds.push(Box::new(query.limit.unwrap_or(-1)));

        let mut statement = self.conn.prepare(&sql)?;
        let binds: Vec<&dyn ToSql> = binds.iter().map(|bind| bind.as_ref()).collect();
        let rows = statement.query_map(binds.as_slice(), |row| {
            Ok(Entry {
                ts_ms: row.get(0)?,
                session: row.get(1)?,
                host: row.get(2)?,
                cwd: row.get(3)?,
                exit_code: row.get(4)?,
                duration_ms: row.get(5)?,
                command: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("reading search results")
    }
}

/// Receives the result of an ad hoc statement, a row at a time.
pub trait SqlSink {
    fn columns(&mut self, columns: &[String]) -> Result<()>;
    fn row(&mut self, values: &[String]) -> Result<()>;
}

/// Runs a caller supplied statement, streaming rendered rows into `sink`.
pub fn run_sql(db: &Db, sql: &str, sink: &mut dyn SqlSink) -> Result<()> {
    let mut statement = db.conn.prepare(sql).context("preparing statement")?;
    let columns: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    sink.columns(&columns)?;

    let mut rows = statement.query([]).context("running statement")?;
    let mut rendered = Vec::with_capacity(columns.len());
    while let Some(row) = rows.next().context("reading row")? {
        rendered.clear();
        for index in 0..columns.len() {
            rendered.push(render_value(row.get_ref(index)?));
        }
        sink.row(&rendered)?;
    }
    Ok(())
}

fn render_value(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => String::new(),
        ValueRef::Integer(number) => number.to_string(),
        ValueRef::Real(number) => number.to_string(),
        ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        ValueRef::Blob(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2 + 3);
            hex.push_str("x'");
            for byte in bytes {
                use std::fmt::Write;
                let _ = write!(hex, "{byte:02x}");
            }
            hex.push('\'');
            hex
        }
    }
}

fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ts_ms: i64, cwd: &str, command: &str) -> Entry {
        Entry {
            ts_ms,
            session: Some("s1".into()),
            host: Some("box".into()),
            cwd: cwd.into(),
            exit_code: Some(0),
            duration_ms: Some(12),
            command: command.into(),
        }
    }

    fn commands(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.command.as_str()).collect()
    }

    #[test]
    fn round_trips_an_entry() {
        let db = Db::open_in_memory().unwrap();
        let written = entry(10, "/tmp", "ls -la");
        assert!(db.insert(&written).unwrap());

        let found = db
            .search(&Query {
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(found, vec![written]);
    }

    #[test]
    fn skips_consecutive_duplicates_per_session() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.insert(&entry(10, "/tmp", "ls")).unwrap());
        assert!(!db.insert(&entry(11, "/tmp", "ls")).unwrap());
        // Same command from another directory is a distinct event.
        assert!(db.insert(&entry(12, "/var", "ls")).unwrap());
        // As is the command coming back after something else ran.
        assert!(db.insert(&entry(13, "/var", "pwd")).unwrap());
        assert!(db.insert(&entry(14, "/var", "ls")).unwrap());

        let found = db
            .search(&Query {
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&found), vec!["ls", "pwd", "ls", "ls"]);
    }

    #[test]
    fn duplicate_detection_is_scoped_to_a_session() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.insert(&entry(10, "/tmp", "ls")).unwrap());
        let mut other = entry(11, "/tmp", "ls");
        other.session = Some("s2".into());
        assert!(db.insert(&other).unwrap());
        let mut sessionless = entry(12, "/tmp", "ls");
        sessionless.session = None;
        assert!(db.insert(&sessionless).unwrap());
        assert!(!db.insert(&sessionless).unwrap());
    }

    #[test]
    fn insert_unique_is_idempotent() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.insert_unique(&entry(10, "/tmp", "ls")).unwrap());
        assert!(!db.insert_unique(&entry(10, "/tmp", "ls")).unwrap());
        assert!(db.insert_unique(&entry(11, "/tmp", "ls")).unwrap());
    }

    #[test]
    fn filters_and_orders_results() {
        let db = Db::open_in_memory().unwrap();
        let mut failed = entry(30, "/var", "cargo build");
        failed.exit_code = Some(101);
        for e in [
            entry(10, "/tmp", "git status"),
            entry(20, "/tmp", "cargo test"),
            failed.clone(),
        ] {
            db.insert(&e).unwrap();
        }

        let by_text = db
            .search(&Query {
                text: Some("cargo".into()),
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&by_text), vec!["cargo build", "cargo test"]);

        let by_cwd = db
            .search(&Query {
                cwd: Some("/tmp".into()),
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&by_cwd), vec!["cargo test", "git status"]);

        let by_since = db
            .search(&Query {
                since_ms: Some(20),
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&by_since), vec!["cargo build", "cargo test"]);

        let failures = db
            .search(&Query {
                exit: ExitFilter::NonZero,
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(failures, vec![failed]);

        let succeeded = db
            .search(&Query {
                exit: ExitFilter::Exactly(0),
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&succeeded), vec!["cargo test", "git status"]);

        let exactly_101 = db
            .search(&Query {
                exit: ExitFilter::Exactly(101),
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&exactly_101), vec!["cargo build"]);

        let exactly_7 = db
            .search(&Query {
                exit: ExitFilter::Exactly(7),
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert!(exactly_7.is_empty());

        let limited = db
            .search(&Query {
                limit: Some(1),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&limited), vec!["cargo build"]);

        let unlimited = db.search(&Query::default()).unwrap();
        assert_eq!(
            commands(&unlimited),
            vec!["cargo build", "cargo test", "git status"]
        );
    }

    #[test]
    fn like_wildcards_in_the_query_are_literal() {
        let db = Db::open_in_memory().unwrap();
        db.insert(&entry(10, "/tmp", "echo 50%")).unwrap();
        db.insert(&entry(11, "/tmp", "echo nope")).unwrap();

        let found = db
            .search(&Query {
                text: Some("50%".into()),
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&found), vec!["echo 50%"]);

        let none = db
            .search(&Query {
                text: Some("%%%".into()),
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn migration_is_reentrant_on_disk() {
        let dir = std::env::temp_dir().join(format!("cli-history-test-{}", std::process::id()));
        let path = dir.join("nested/history.db");
        let _ = std::fs::remove_dir_all(&dir);

        {
            let db = Db::open(&path).unwrap();
            db.insert(&entry(10, "/tmp", "ls")).unwrap();
        }
        {
            let db = Db::open(&path).unwrap();
            db.insert(&entry(11, "/tmp", "pwd")).unwrap();
            let found = db
                .search(&Query {
                    limit: Some(10),
                    ..Query::default()
                })
                .unwrap();
            assert_eq!(commands(&found), vec!["pwd", "ls"]);
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unrecorded_exit_status_is_stored_and_filtered_out() {
        let db = Db::open_in_memory().unwrap();
        let mut unknown = entry(10, "/tmp", "attached to a pty");
        unknown.exit_code = None;
        assert!(db.insert(&unknown).unwrap());
        db.insert(&entry(20, "/tmp", "ls")).unwrap();

        let all = db
            .search(&Query {
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&all), vec!["ls", "attached to a pty"]);
        assert_eq!(all[1].exit_code, None);

        for exit in [
            ExitFilter::Exactly(0),
            ExitFilter::Exactly(1),
            ExitFilter::NonZero,
        ] {
            let found = db
                .search(&Query {
                    exit,
                    limit: Some(10),
                    ..Query::default()
                })
                .unwrap();
            assert!(
                !commands(&found).contains(&"attached to a pty"),
                "{exit:?} should not match an unrecorded status"
            );
        }

        // Import stays idempotent for rows without a status.
        assert!(!db.insert_unique(&unknown).unwrap());
    }

    #[test]
    fn orders_by_when_the_command_ran_not_when_it_was_written() {
        let db = Db::open_in_memory().unwrap();
        // Written first but ran most recently, as happens when older history is
        // imported after the tool has already been logging.
        db.insert(&entry(5_000, "/tmp", "today")).unwrap();
        db.insert(&entry(1_000, "/tmp", "last year")).unwrap();
        db.insert(&entry(3_000, "/tmp", "last month")).unwrap();

        let found = db.search(&Query::default()).unwrap();
        assert_eq!(commands(&found), vec!["today", "last month", "last year"]);

        let unique = db
            .search(&Query {
                unique: true,
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&unique), vec!["today", "last month", "last year"]);

        // A limit takes the newest by time, not the last few rows written.
        let newest = db
            .search(&Query {
                limit: Some(1),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&newest), vec!["today"]);
    }

    #[test]
    fn unique_keeps_the_most_recent_occurrence() {
        let db = Db::open_in_memory().unwrap();
        for e in [
            entry(10, "/tmp", "make"),
            entry(20, "/tmp", "git status"),
            entry(30, "/var", "make"),
            entry(40, "/tmp", "ls"),
        ] {
            db.insert(&e).unwrap();
        }

        let found = db
            .search(&Query {
                unique: true,
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&found), vec!["ls", "make", "git status"]);
        // The surviving `make` row is the newer one, from /var.
        assert_eq!(found[1].cwd, "/var");
        assert_eq!(found[1].ts_ms, 30);

        // Recency is by timestamp, so a later row with an older timestamp does not
        // become the survivor.
        db.insert(&entry(15, "/backfilled", "make")).unwrap();
        let after_backfill = db
            .search(&Query {
                unique: true,
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&after_backfill), vec!["ls", "make", "git status"]);
        assert_eq!(after_backfill[1].cwd, "/var");
        assert_eq!(after_backfill[1].ts_ms, 30);
    }

    #[test]
    fn unique_respects_the_other_filters() {
        let db = Db::open_in_memory().unwrap();
        let mut failed = entry(30, "/tmp", "make");
        failed.exit_code = Some(2);
        for e in [entry(10, "/tmp", "make"), entry(20, "/var", "ls"), failed] {
            db.insert(&e).unwrap();
        }

        let found = db
            .search(&Query {
                unique: true,
                exit: ExitFilter::Exactly(0),
                cwd: Some("/tmp".into()),
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&found), vec!["make"]);
        assert_eq!(found[0].exit_code, Some(0));
        assert_eq!(found[0].ts_ms, 10);
    }

    #[test]
    fn upgrades_a_version_1_database() {
        let dir = std::env::temp_dir().join(format!("cli-history-v1-{}", std::process::id()));
        let path = dir.join("history.db");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let legacy = Connection::open(&path).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE commands (
                     id        INTEGER PRIMARY KEY,
                     ts_ms     INTEGER NOT NULL,
                     session   TEXT,
                     host      TEXT,
                     cwd       TEXT NOT NULL,
                     exit_code INTEGER NOT NULL,
                     command   TEXT NOT NULL
                 );
                 INSERT INTO commands (ts_ms, session, host, cwd, exit_code, command)
                 VALUES (10, 's1', 'box', '/tmp', 0, 'ls');
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        drop(legacy);

        let db = Db::open(&path).unwrap();
        db.insert(&entry(20, "/tmp", "pwd")).unwrap();
        let mut unknown = entry(30, "/tmp", "mystery");
        unknown.exit_code = None;
        db.insert(&unknown).unwrap();

        let found = db
            .search(&Query {
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&found), vec!["mystery", "pwd", "ls"]);
        assert_eq!(found[1].duration_ms, Some(12));
        // Rows written before the migration have no duration.
        assert_eq!(found[2].duration_ms, None);
        // The v1 row keeps its status while the rebuilt table accepts NULL.
        assert_eq!(found[2].exit_code, Some(0));
        assert_eq!(found[0].exit_code, None);

        // Indexes survived the table rebuild.
        let index_count: i64 = db
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_master
                 WHERE type = 'index' AND tbl_name = 'commands' AND name LIKE 'commands_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index_count, 3);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct Collector {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    }

    impl SqlSink for Collector {
        fn columns(&mut self, columns: &[String]) -> Result<()> {
            self.columns = columns.to_vec();
            Ok(())
        }

        fn row(&mut self, values: &[String]) -> Result<()> {
            self.rows.push(values.to_vec());
            Ok(())
        }
    }

    #[test]
    fn runs_ad_hoc_statements() {
        let db = Db::open_in_memory().unwrap();
        db.insert(&entry(10, "/tmp", "ls")).unwrap();
        let mut sessionless = entry(20, "/var", "make");
        sessionless.session = None;
        sessionless.duration_ms = None;
        db.insert(&sessionless).unwrap();

        let mut collector = Collector {
            columns: Vec::new(),
            rows: Vec::new(),
        };
        run_sql(
            &db,
            "SELECT cwd, session, duration_ms, exit_code / 2.0 AS half
             FROM commands ORDER BY id",
            &mut collector,
        )
        .unwrap();

        assert_eq!(collector.columns, ["cwd", "session", "duration_ms", "half"]);
        assert_eq!(
            collector.rows,
            vec![
                vec!["/tmp", "s1", "12", "0"],
                // NULL renders as the empty string.
                vec!["/var", "", "", "0"],
            ]
        );
    }

    #[test]
    fn ad_hoc_statement_errors_surface() {
        let db = Db::open_in_memory().unwrap();
        let mut collector = Collector {
            columns: Vec::new(),
            rows: Vec::new(),
        };
        assert!(run_sql(&db, "SELECT nope FROM commands", &mut collector).is_err());
        assert!(run_sql(&db, "not sql at all", &mut collector).is_err());
    }

    #[test]
    fn read_only_connections_reject_writes() {
        let dir = std::env::temp_dir().join(format!("cli-history-ro-{}", std::process::id()));
        let path = dir.join("history.db");
        let _ = std::fs::remove_dir_all(&dir);

        {
            let db = Db::open(&path).unwrap();
            db.insert(&entry(10, "/tmp", "ls")).unwrap();
        }

        let db = Db::open_read_only(&path).unwrap();
        let mut collector = Collector {
            columns: Vec::new(),
            rows: Vec::new(),
        };
        run_sql(&db, "SELECT count(*) FROM commands", &mut collector).unwrap();
        assert_eq!(collector.rows, vec![vec!["1"]]);

        let error = run_sql(&db, "DELETE FROM commands", &mut collector).unwrap_err();
        let chain = format!("{error:#}");
        assert!(chain.contains("readonly"), "unexpected error: {chain}");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn transaction_rolls_back_on_error() {
        let mut db = Db::open_in_memory().unwrap();
        let result: Result<()> = db.transaction(|db| {
            db.insert(&entry(10, "/tmp", "ls"))?;
            Err(anyhow!("boom"))
        });
        assert!(result.is_err());
        let found = db
            .search(&Query {
                limit: Some(10),
                ..Query::default()
            })
            .unwrap();
        assert!(found.is_empty());
    }
}
