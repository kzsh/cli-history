use anyhow::{anyhow, Context, Result};
use jiff::civil;
use jiff::tz::TimeZone;
use jiff::Timestamp;

/// Format used by the legacy plaintext logs, kept for `import` and `--tsv` output.
pub const LEGACY_TS: &str = "%Y-%m-%d.%H:%M:%S";

pub fn now_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

/// Renders epoch milliseconds in the system time zone using `format`.
pub fn format_ms(ts_ms: i64, format: &str) -> Result<String> {
    let ts = Timestamp::from_millisecond(ts_ms)
        .with_context(|| format!("timestamp out of range: {ts_ms}"))?;
    Ok(ts.to_zoned(TimeZone::system()).strftime(format).to_string())
}

/// Parses a local civil timestamp such as `2025-12-03.10:11:12` into epoch milliseconds.
pub fn parse_local(text: &str, format: &str) -> Result<i64> {
    let dt = civil::DateTime::strptime(format, text)
        .with_context(|| format!("unparsable timestamp: {text}"))?;
    Ok(dt
        .to_zoned(TimeZone::system())
        .with_context(|| format!("no valid instant for local time: {text}"))?
        .timestamp()
        .as_millisecond())
}

/// Resolves a `--since` value to epoch milliseconds.
///
/// Accepts relative offsets (`45s`, `30m`, `12h`, `7d`, `2w`) and absolute local
/// dates (`2025-12-01`) or date-times (`2025-12-01T09:30:00`).
pub fn parse_since(text: &str, now_ms: i64) -> Result<i64> {
    let text = text.trim();
    if text.is_empty() {
        return Err(anyhow!("empty --since value"));
    }

    if let Some(offset_ms) = parse_offset_ms(text)? {
        return Ok(now_ms - offset_ms);
    }

    // A bare date parses as a `DateTime` at midnight, so `Date` needs no separate branch.
    if let Ok(dt) = text.parse::<civil::DateTime>() {
        return Ok(dt
            .to_zoned(TimeZone::system())
            .with_context(|| format!("no valid instant for local time: {text}"))?
            .timestamp()
            .as_millisecond());
    }

    Err(anyhow!(
        "invalid --since value: {text} (expected 30m, 12h, 7d, 2w or 2025-12-01)"
    ))
}

/// Renders a runtime compactly: `251ms`, `1.25s`, `3m04s`, `2h07m`.
pub fn format_duration(ms: i64) -> String {
    if ms < 0 {
        return "-".to_string();
    }
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let seconds = ms / 1_000;
    if seconds < 60 {
        return format!("{}.{:02}s", seconds, (ms % 1_000) / 10);
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{}m{:02}s", minutes, seconds % 60);
    }
    format!("{}h{:02}m", minutes / 60, minutes % 60)
}

fn parse_offset_ms(text: &str) -> Result<Option<i64>> {
    let unit = match text.chars().next_back() {
        Some(unit) => unit,
        None => return Ok(None),
    };
    let digits = &text[..text.len() - unit.len_utf8()];
    let multiplier = match unit {
        's' => 1_000,
        'm' => 60 * 1_000,
        'h' => 60 * 60 * 1_000,
        'd' => 24 * 60 * 60 * 1_000,
        'w' => 7 * 24 * 60 * 60 * 1_000,
        _ => return Ok(None),
    };
    let value: i64 = match digits.parse() {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    value
        .checked_mul(multiplier)
        .map(Some)
        .ok_or_else(|| anyhow!("--since offset too large: {text}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_764_000_000_000;

    #[test]
    fn parses_relative_offsets() {
        assert_eq!(parse_since("45s", NOW).unwrap(), NOW - 45_000);
        assert_eq!(parse_since("30m", NOW).unwrap(), NOW - 1_800_000);
        assert_eq!(parse_since("12h", NOW).unwrap(), NOW - 43_200_000);
        assert_eq!(parse_since("7d", NOW).unwrap(), NOW - 604_800_000);
        assert_eq!(parse_since("2w", NOW).unwrap(), NOW - 1_209_600_000);
    }

    #[test]
    fn trims_whitespace() {
        assert_eq!(parse_since("  1h  ", NOW).unwrap(), NOW - 3_600_000);
    }

    #[test]
    fn parses_absolute_date_as_local_midnight() {
        let ms = parse_since("2025-12-01", NOW).unwrap();
        assert_eq!(
            format_ms(ms, "%Y-%m-%d.%H:%M:%S").unwrap(),
            "2025-12-01.00:00:00"
        );
    }

    #[test]
    fn parses_absolute_date_time() {
        let ms = parse_since("2025-12-01T09:30:00", NOW).unwrap();
        assert_eq!(
            format_ms(ms, "%Y-%m-%d.%H:%M:%S").unwrap(),
            "2025-12-01.09:30:00"
        );
    }

    #[test]
    fn rejects_garbage() {
        for bad in [
            "",
            "yesterday",
            "7",
            "d7",
            "1y",
            "-",
            "99999999999999999999d",
            "1é",
        ] {
            assert!(parse_since(bad, NOW).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(0), "0ms");
        assert_eq!(format_duration(251), "251ms");
        assert_eq!(format_duration(999), "999ms");
        assert_eq!(format_duration(1_000), "1.00s");
        assert_eq!(format_duration(1_254), "1.25s");
        assert_eq!(format_duration(59_990), "59.99s");
        assert_eq!(format_duration(60_000), "1m00s");
        assert_eq!(format_duration(184_000), "3m04s");
        assert_eq!(format_duration(3_599_000), "59m59s");
        assert_eq!(format_duration(3_600_000), "1h00m");
        assert_eq!(format_duration(7_620_000), "2h07m");
        assert_eq!(format_duration(-1), "-");
    }

    #[test]
    fn legacy_timestamps_round_trip() {
        let ms = parse_local("2025-12-03.10:11:12", LEGACY_TS).unwrap();
        assert_eq!(format_ms(ms, LEGACY_TS).unwrap(), "2025-12-03.10:11:12");
    }

    #[test]
    fn rejects_malformed_legacy_timestamp() {
        assert!(parse_local("nonsense", LEGACY_TS).is_err());
    }
}
