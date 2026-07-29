use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, ToSql};
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: i64 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub ts_ms: i64,
    pub session: Option<String>,
    pub host: Option<String>,
    pub cwd: String,
    pub exit_code: i64,
    /// Wall clock runtime, when the shell was able to measure it.
    pub duration_ms: Option<i64>,
    pub command: String,
}

#[derive(Debug, Default)]
pub struct Query {
    pub text: Option<String>,
    pub cwd: Option<String>,
    pub session: Option<String>,
    pub since_ms: Option<i64>,
    pub failed_only: bool,
    pub limit: i64,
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
        self.conn
            .pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(())
    }

    /// Inserts `entry` unless it repeats the previous command of the same session.
    /// Returns whether a row was written.
    pub fn insert(&self, entry: &Entry) -> Result<bool> {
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
                 WHERE ts_ms = ?1 AND cwd = ?2 AND exit_code = ?3 AND command = ?4)",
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
        let mut sql = String::from(
            "SELECT ts_ms, session, host, cwd, exit_code, duration_ms, command
             FROM commands WHERE 1 = 1",
        );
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
        if query.failed_only {
            sql.push_str(" AND exit_code != 0");
        }
        sql.push_str(" ORDER BY id DESC LIMIT ?");
        sql.push_str(&(binds.len() + 1).to_string());
        binds.push(Box::new(query.limit.max(1)));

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
            exit_code: 0,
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
                limit: 10,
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
                limit: 10,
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
        failed.exit_code = 101;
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
                limit: 10,
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&by_text), vec!["cargo build", "cargo test"]);

        let by_cwd = db
            .search(&Query {
                cwd: Some("/tmp".into()),
                limit: 10,
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&by_cwd), vec!["cargo test", "git status"]);

        let by_since = db
            .search(&Query {
                since_ms: Some(20),
                limit: 10,
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&by_since), vec!["cargo build", "cargo test"]);

        let failures = db
            .search(&Query {
                failed_only: true,
                limit: 10,
                ..Query::default()
            })
            .unwrap();
        assert_eq!(failures, vec![failed]);

        let limited = db
            .search(&Query {
                limit: 1,
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&limited), vec!["cargo build"]);
    }

    #[test]
    fn like_wildcards_in_the_query_are_literal() {
        let db = Db::open_in_memory().unwrap();
        db.insert(&entry(10, "/tmp", "echo 50%")).unwrap();
        db.insert(&entry(11, "/tmp", "echo nope")).unwrap();

        let found = db
            .search(&Query {
                text: Some("50%".into()),
                limit: 10,
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&found), vec!["echo 50%"]);

        let none = db
            .search(&Query {
                text: Some("%%%".into()),
                limit: 10,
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
                    limit: 10,
                    ..Query::default()
                })
                .unwrap();
            assert_eq!(commands(&found), vec!["pwd", "ls"]);
        }

        std::fs::remove_dir_all(&dir).unwrap();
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
        let found = db
            .search(&Query {
                limit: 10,
                ..Query::default()
            })
            .unwrap();
        assert_eq!(commands(&found), vec!["pwd", "ls"]);
        assert_eq!(found[0].duration_ms, Some(12));
        // Rows written before the migration have no duration.
        assert_eq!(found[1].duration_ms, None);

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
                limit: 10,
                ..Query::default()
            })
            .unwrap();
        assert!(found.is_empty());
    }
}
