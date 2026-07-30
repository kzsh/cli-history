use crate::db::Entry;
use crate::time::{parse_local, LEGACY_TS};
use anyhow::{anyhow, Result};

/// Parses one line of the plaintext logs written by the old `log_history` shell
/// function: `timestamp \t cwd \t exit_code \t command`. The command itself may
/// contain tabs, so only the first three separators are significant.
pub fn parse_line(line: &str) -> Result<Entry> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let mut fields = line.splitn(4, '\t');
    let (Some(ts), Some(cwd), Some(exit_code), Some(command)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(anyhow!("expected 4 tab separated fields: {line:?}"));
    };

    let command = command.trim();
    if command.is_empty() {
        return Err(anyhow!("empty command: {line:?}"));
    }

    Ok(Entry {
        ts_ms: parse_local(ts, LEGACY_TS)?,
        session: None,
        duration_ms: None,
        host: None,
        cwd: cwd.to_string(),
        exit_code: Some(
            exit_code
                .trim()
                .parse()
                .map_err(|_| anyhow!("invalid exit code {exit_code:?} in {line:?}"))?,
        ),
        command: command.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::format_ms;

    #[test]
    fn parses_a_log_line() {
        let entry = parse_line("2025-12-03.10:11:12\t/home/kzsh\t0\tgit status").unwrap();
        assert_eq!(
            format_ms(entry.ts_ms, LEGACY_TS).unwrap(),
            "2025-12-03.10:11:12"
        );
        assert_eq!(entry.cwd, "/home/kzsh");
        assert_eq!(entry.exit_code, Some(0));
        assert_eq!(entry.command, "git status");
        assert_eq!(entry.session, None);
    }

    #[test]
    fn keeps_tabs_inside_the_command() {
        let entry = parse_line("2025-12-03.10:11:12\t/tmp\t1\tawk '{ print $1\t$2 }'").unwrap();
        assert_eq!(entry.command, "awk '{ print $1\t$2 }'");
        assert_eq!(entry.exit_code, Some(1));
    }

    #[test]
    fn rejects_malformed_lines() {
        for bad in [
            "",
            "2025-12-03.10:11:12\t/tmp\t0",
            "not-a-date\t/tmp\t0\tls",
            "2025-12-03.10:11:12\t/tmp\tnope\tls",
            "2025-12-03.10:11:12\t/tmp\t0\t   ",
        ] {
            assert!(parse_line(bad).is_err(), "expected error for {bad:?}");
        }
    }
}
