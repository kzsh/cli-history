mod db;
mod legacy;
mod time;

use crate::db::{Db, Entry, ExitFilter, Query};
use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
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
    Log(LogArgs),
    /// Print recorded commands, newest first.
    Search(SearchArgs),
    /// Ingest legacy plaintext logs (`~/.logs/bash-history-*.log`). Idempotent.
    Import {
        /// Files to read. Reads stdin when omitted or when given `-`.
        paths: Vec<PathBuf>,
        /// Report what would be imported without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run a SQL statement against the database. Read-only unless `--write` is given.
    Sql {
        /// The statement. Read from stdin when omitted.
        statement: Option<String>,
        /// Print column names as the first row.
        #[arg(long)]
        header: bool,
        /// Open the database for writing.
        #[arg(long)]
        write: bool,
    },
    /// Print the database path.
    Path,
}

#[derive(Debug, Args)]
struct LogArgs {
    /// Exit status of the command. Recorded as unknown when omitted.
    #[arg(long, allow_hyphen_values = true)]
    exit_code: Option<i64>,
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
}

#[derive(Debug, Args)]
struct SearchArgs {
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
    /// Only commands with this exit status.
    #[arg(long, value_name = "N", allow_hyphen_values = true)]
    exit_code: Option<i64>,
    /// Only commands that exited non-zero.
    #[arg(long, conflicts_with_all = ["exit_code", "succeeded"])]
    failed: bool,
    /// Shorthand for `--exit-code 0`.
    #[arg(long, conflicts_with = "exit_code")]
    succeeded: bool,
    /// Collapse repeated command lines, keeping the most recent occurrence.
    #[arg(long)]
    unique: bool,
    /// Maximum rows to print.
    #[arg(long, default_value_t = 50)]
    limit: i64,
    /// Print every match, ignoring --limit.
    #[arg(long, conflicts_with = "limit")]
    all: bool,
    #[arg(long, value_enum, default_value_t = Format::Human)]
    format: Format,
    /// Separate records with NUL instead of newline, for `fzf --read0`.
    #[arg(long = "null", short = '0')]
    null: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    /// `timestamp  exit  duration  cwd  command`
    Human,
    /// `timestamp \t cwd \t exit_code \t command`, the legacy log format
    Tsv,
    /// The command line only
    Command,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let path = match cli.db {
        Some(path) => path,
        None => db::default_path()?,
    };

    match cli.command {
        Command::Path => println!("{}", path.display()),
        Command::Log(args) => log(&path, args)?,
        Command::Search(args) => search(&path, args)?,
        Command::Import { paths, dry_run } => import(&path, paths, dry_run)?,
        Command::Sql {
            statement,
            header,
            write,
        } => sql(&path, statement, header, write)?,
    }
    Ok(())
}

fn log(path: &std::path::Path, args: LogArgs) -> Result<()> {
    let command = if args.command.is_empty() {
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .context("reading command from stdin")?;
        buffer
    } else {
        args.command.join(" ")
    };
    let command = command.trim();
    if command.is_empty() {
        return Ok(());
    }

    let cwd = match args.cwd {
        Some(cwd) => cwd,
        None => std::env::current_dir().context("resolving current directory")?,
    };

    Db::open(path)?.insert(&Entry {
        ts_ms: time::now_ms(),
        session: non_empty(args.session),
        host: non_empty(args.host),
        cwd: cwd.to_string_lossy().into_owned(),
        exit_code: args.exit_code,
        duration_ms: args.duration_ms,
        command: command.to_string(),
    })?;
    Ok(())
}

fn search(path: &std::path::Path, args: SearchArgs) -> Result<()> {
    let cwd = match args.cwd {
        Some(cwd) => Some(
            std::fs::canonicalize(&cwd)
                .with_context(|| format!("resolving {}", cwd.display()))?
                .to_string_lossy()
                .into_owned(),
        ),
        None => None,
    };
    let since_ms = match args.since {
        Some(since) => Some(time::parse_since(&since, time::now_ms())?),
        None => None,
    };
    let exit = if args.failed {
        ExitFilter::NonZero
    } else if args.succeeded {
        ExitFilter::Exactly(0)
    } else {
        match args.exit_code {
            Some(code) => ExitFilter::Exactly(code),
            None => ExitFilter::Any,
        }
    };

    let entries = Db::open(path)?.search(&Query {
        text: args.query,
        cwd,
        session: args.session,
        since_ms,
        exit,
        unique: args.unique,
        limit: if args.all { None } else { Some(args.limit) },
    })?;

    let separator = if args.null { '\0' } else { '\n' };
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    for entry in &entries {
        let ts = time::format_ms(entry.ts_ms, time::LEGACY_TS)?;
        let written = match args.format {
            Format::Command => write!(out, "{}{separator}", entry.command),
            Format::Tsv => write!(
                out,
                "{ts}\t{}\t{}\t{}{separator}",
                entry.cwd,
                entry
                    .exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_default(),
                entry.command
            ),
            Format::Human => {
                let exit = entry
                    .exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let duration = entry
                    .duration_ms
                    .map(time::format_duration)
                    .unwrap_or_else(|| "-".to_string());
                write!(
                    out,
                    "{ts}  {exit:>3}  {duration:>7}  {}  {}{separator}",
                    entry.cwd, entry.command
                )
            }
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

fn sql(path: &std::path::Path, statement: Option<String>, header: bool, write: bool) -> Result<()> {
    let statement = match statement {
        Some(statement) => statement,
        None => {
            let mut buffer = String::new();
            std::io::stdin()
                .read_to_string(&mut buffer)
                .context("reading statement from stdin")?;
            buffer
        }
    };
    if statement.trim().is_empty() {
        anyhow::bail!("no statement given");
    }

    // Writing opens through the normal path so migrations have run and the caller
    // is looking at the current schema.
    let database = if write {
        Db::open(path)?
    } else {
        Db::open_read_only(path)?
    };

    let stdout = std::io::stdout();
    let mut sink = TsvSink {
        out: std::io::BufWriter::new(stdout.lock()),
        header,
        broken_pipe: false,
    };
    let result = db::run_sql(&database, &statement, &mut sink);
    if sink.broken_pipe {
        return Ok(());
    }
    result?;
    sink.out.flush().or_else(ignore_broken_pipe)?;
    Ok(())
}

struct TsvSink<W: Write> {
    out: W,
    header: bool,
    broken_pipe: bool,
}

impl<W: Write> TsvSink<W> {
    fn write_record(&mut self, values: &[String]) -> Result<()> {
        match writeln!(self.out, "{}", values.join("\t")) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::BrokenPipe => {
                self.broken_pipe = true;
                // Returning an error is the only way to stop mid-stream; the flag
                // tells the caller it was a closed pipe rather than a real failure.
                Err(anyhow::anyhow!("broken pipe"))
            }
            Err(error) => Err(error).context("writing results"),
        }
    }
}

impl<W: Write> db::SqlSink for TsvSink<W> {
    fn columns(&mut self, columns: &[String]) -> Result<()> {
        if self.header {
            self.write_record(columns)?;
        }
        Ok(())
    }

    fn row(&mut self, values: &[String]) -> Result<()> {
        self.write_record(values)
    }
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
            Command::Log(args) => {
                assert_eq!(args.exit_code, Some(-1));
                assert_eq!(args.duration_ms, None);
                assert_eq!(args.command, vec!["ls", "-la"]);
            }
            other => panic!("unexpected subcommand: {other:?}"),
        }
    }

    #[test]
    fn exit_status_filters_are_mutually_exclusive() {
        for conflicting in [
            vec!["--failed", "--succeeded"],
            vec!["--failed", "--exit-code", "0"],
            vec!["--succeeded", "--exit-code", "0"],
        ] {
            let mut argv = vec!["cli-history", "search"];
            argv.extend(conflicting.iter().copied());
            assert!(
                Cli::try_parse_from(&argv).is_err(),
                "expected conflict for {conflicting:?}"
            );
        }
    }

    #[test]
    fn negative_search_exit_codes_are_arguments_not_flags() {
        let cli = Cli::parse_from(["cli-history", "search", "--exit-code", "-1"]);
        match cli.command {
            Command::Search(args) => assert_eq!(args.exit_code, Some(-1)),
            other => panic!("unexpected subcommand: {other:?}"),
        }
    }

    #[test]
    fn all_and_limit_are_mutually_exclusive() {
        assert!(Cli::try_parse_from(["cli-history", "search", "--all", "--limit", "10"]).is_err());
        let cli = Cli::parse_from(["cli-history", "search", "--all"]);
        match cli.command {
            Command::Search(args) => assert!(args.all),
            other => panic!("unexpected subcommand: {other:?}"),
        }
    }

    #[test]
    fn log_without_an_exit_code_records_none() {
        let cli = Cli::parse_from(["cli-history", "log", "--", "ls"]);
        match cli.command {
            Command::Log(args) => assert_eq!(args.exit_code, None),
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
