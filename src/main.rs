mod db;
mod legacy;
mod time;

use crate::db::{Db, Entry, Query};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::io::{BufRead, ErrorKind, IsTerminal, Read, Write};
use std::path::PathBuf;

/// Records shell commands into SQLite for later recall.
#[derive(Debug, Parser)]
#[command(name = "cli-history", version, about, max_term_width = 100)]
struct Cli {
    /// SQLite database to use.
    #[arg(long, global = true, value_name = "PATH", env = "CLI_HISTORY_DB")]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Record one command. Reads the command from arguments, or from stdin when none are given.
    Log {
        /// Exit status of the command.
        #[arg(long, allow_hyphen_values = true, default_value_t = 0)]
        exit_code: i64,
        /// Directory the command ran in. Defaults to the current directory.
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Shell session identifier; duplicate suppression is scoped to it.
        #[arg(long, env = "CLI_HISTORY_SESSION")]
        session: Option<String>,
        /// Host the command ran on.
        #[arg(long, env = "HOSTNAME")]
        host: Option<String>,
        /// Wall clock runtime in milliseconds.
        #[arg(long, value_name = "MS")]
        duration_ms: Option<i64>,
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Print recorded commands, newest first.
    Search {
        /// Substring the command must contain.
        query: Option<String>,
        /// Restrict to a directory. `.` resolves to the current directory.
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Restrict to a shell session.
        #[arg(long)]
        session: Option<String>,
        /// Only commands newer than this: 30m, 12h, 7d, 2w or 2025-12-01.
        #[arg(long, value_name = "WHEN")]
        since: Option<String>,
        /// Only commands that exited non-zero.
        #[arg(long)]
        failed: bool,
        #[arg(long, default_value_t = 50)]
        limit: i64,
        /// Emit `timestamp \t cwd \t exit_code \t command`, the legacy log format.
        #[arg(long)]
        tsv: bool,
    },
    /// Ingest legacy plaintext logs (`~/.logs/bash-history-*.log`). Idempotent.
    Import {
        /// Files to read. Reads stdin when omitted or when given `-`.
        paths: Vec<PathBuf>,
        /// Report what would be imported without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Print the database path.
    Path,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let path = match cli.db {
        Some(path) => path,
        None => db::default_path()?,
    };

    match cli.command {
        Command::Path => println!("{}", path.display()),
        Command::Log {
            exit_code,
            cwd,
            session,
            host,
            duration_ms,
            command,
        } => log(&path, exit_code, cwd, session, host, duration_ms, command)?,
        Command::Search {
            query,
            cwd,
            session,
            since,
            failed,
            limit,
            tsv,
        } => search(&path, query, cwd, session, since, failed, limit, tsv)?,
        Command::Import { paths, dry_run } => import(&path, paths, dry_run)?,
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn log(
    path: &std::path::Path,
    exit_code: i64,
    cwd: Option<PathBuf>,
    session: Option<String>,
    host: Option<String>,
    duration_ms: Option<i64>,
    command: Vec<String>,
) -> Result<()> {
    let command = if command.is_empty() {
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .context("reading command from stdin")?;
        buffer
    } else {
        command.join(" ")
    };
    let command = command.trim();
    if command.is_empty() {
        return Ok(());
    }

    let cwd = match cwd {
        Some(cwd) => cwd,
        None => std::env::current_dir().context("resolving current directory")?,
    };

    Db::open(path)?.insert(&Entry {
        ts_ms: time::now_ms(),
        session: non_empty(session),
        host: non_empty(host),
        cwd: cwd.to_string_lossy().into_owned(),
        exit_code,
        duration_ms,
        command: command.to_string(),
    })?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn search(
    path: &std::path::Path,
    query: Option<String>,
    cwd: Option<PathBuf>,
    session: Option<String>,
    since: Option<String>,
    failed: bool,
    limit: i64,
    tsv: bool,
) -> Result<()> {
    let cwd = match cwd {
        Some(cwd) => Some(
            std::fs::canonicalize(&cwd)
                .with_context(|| format!("resolving {}", cwd.display()))?
                .to_string_lossy()
                .into_owned(),
        ),
        None => None,
    };
    let since_ms = match since {
        Some(since) => Some(time::parse_since(&since, time::now_ms())?),
        None => None,
    };

    let entries = Db::open(path)?.search(&Query {
        text: query,
        cwd,
        session,
        since_ms,
        failed_only: failed,
        limit,
    })?;

    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    for entry in &entries {
        let ts = time::format_ms(entry.ts_ms, time::LEGACY_TS)?;
        let written = if tsv {
            writeln!(
                out,
                "{ts}\t{}\t{}\t{}",
                entry.cwd, entry.exit_code, entry.command
            )
        } else {
            let duration = entry
                .duration_ms
                .map(time::format_duration)
                .unwrap_or_else(|| "-".to_string());
            writeln!(
                out,
                "{ts}  {:>3}  {duration:>7}  {}  {}",
                entry.exit_code, entry.cwd, entry.command
            )
        };
        if let Err(error) = written {
            // `cli-history search | head` closes the pipe early; that is not a failure.
            if error.kind() == ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(error).context("writing results");
        }
    }
    out.flush().or_else(ignore_broken_pipe)?;
    Ok(())
}

fn import(path: &std::path::Path, paths: Vec<PathBuf>, dry_run: bool) -> Result<()> {
    let mut db = Db::open(path)?;
    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut rejected = 0usize;

    let sources = if paths.is_empty() {
        vec![PathBuf::from("-")]
    } else {
        paths
    };

    for source in sources {
        let reader: Box<dyn BufRead> = if source.as_os_str() == "-" {
            if std::io::stdin().is_terminal() {
                anyhow::bail!("no input files given and stdin is a terminal");
            }
            Box::new(std::io::BufReader::new(std::io::stdin()))
        } else {
            Box::new(std::io::BufReader::new(
                std::fs::File::open(&source)
                    .with_context(|| format!("opening {}", source.display()))?,
            ))
        };

        let mut entries = Vec::new();
        for (index, line) in reader.lines().enumerate() {
            let line = line.with_context(|| format!("reading {}", source.display()))?;
            if line.trim().is_empty() {
                continue;
            }
            match legacy::parse_line(&line) {
                Ok(entry) => entries.push(entry),
                Err(error) => {
                    rejected += 1;
                    eprintln!("{}:{}: {error}", source.display(), index + 1);
                }
            }
        }

        if dry_run {
            imported += entries.len();
            continue;
        }

        let (added, existing) = db.transaction(|db| {
            let mut added = 0usize;
            let mut existing = 0usize;
            for entry in &entries {
                if db.insert_unique(entry)? {
                    added += 1;
                } else {
                    existing += 1;
                }
            }
            Ok((added, existing))
        })?;
        imported += added;
        skipped += existing;
    }

    if dry_run {
        eprintln!("would import {imported}, rejected {rejected}");
    } else {
        eprintln!("imported {imported}, already present {skipped}, rejected {rejected}");
    }
    Ok(())
}

fn ignore_broken_pipe(error: std::io::Error) -> Result<()> {
    if error.kind() == ErrorKind::BrokenPipe {
        Ok(())
    } else {
        Err(error).context("writing results")
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn negative_exit_codes_are_arguments_not_flags() {
        let cli = Cli::parse_from(["cli-history", "log", "--exit-code", "-1", "--", "ls", "-la"]);
        match cli.command {
            Command::Log {
                exit_code,
                duration_ms,
                command,
                ..
            } => {
                assert_eq!(exit_code, -1);
                assert_eq!(duration_ms, None);
                assert_eq!(command, vec!["ls", "-la"]);
            }
            other => panic!("unexpected subcommand: {other:?}"),
        }
    }

    #[test]
    fn blank_values_are_treated_as_absent() {
        assert_eq!(non_empty(Some("  ".into())), None);
        assert_eq!(non_empty(Some("s1".into())), Some("s1".into()));
        assert_eq!(non_empty(None), None);
    }
}
