//! Timestamped lifecycle lines in the core's and the holder's log file, kept
//! under a size cap. Never call it per read, frame or relay: it takes a lock
//! and writes a file.

use std::fmt::Display;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// How large a log file grows before it moves to `<name>.1`, replacing the one there.
pub const MAX_BYTES: u64 = 2 * 1024 * 1024;

static CAPPED: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Caps `path` from now on when it is this process's stderr. A process started
/// from a terminal keeps writing there, uncapped.
pub fn init(path: &Path) {
    if crate::platform::stderr_is_log(path) {
        *CAPPED.lock().unwrap_or_else(|p| p.into_inner()) = Some(path.to_path_buf());
    }
}

/// Writes `message` to stderr after a UTC timestamp, then moves the file aside
/// once it passes [`MAX_BYTES`].
pub fn line(message: impl Display) {
    let capped = CAPPED.lock().unwrap_or_else(|p| p.into_inner());
    let _ = writeln!(std::io::stderr(), "{}  {message}", timestamp(SystemTime::now()));
    if let Some(path) = capped.as_deref() {
        crate::platform::cap_stderr(path, MAX_BYTES);
    }
}

/// `2026-12-05T16:00:00Z`, the app log's format.
pub fn timestamp(at: SystemTime) -> String {
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil(days as i64);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

// Howard Hinnant's days-to-civil: the date `days` after 1970-01-01.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_log_file_that_is_not_stderr_is_never_capped() {
        let path = std::env::temp_dir().join(format!("hc-log-not-stderr-{}", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        init(&path);
        assert!(CAPPED.lock().unwrap().is_none(), "a core started from a terminal never moves its log");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn timestamps_are_utc_dates_on_both_sides_of_a_leap_day() {
        let at = |secs| timestamp(UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(1_764_950_399), "2025-12-05T15:59:59Z");
    }
}
