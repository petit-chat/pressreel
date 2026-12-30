//! When to scan: `every` or `manual`. Pure: the clock is passed in, so
//! everything here is tested without waiting.

/// The `when` setting of a blog.
#[derive(Clone, Debug, PartialEq)]
pub enum When {
    /// "every 15m": seconds between scans.
    Every(i64),
    /// "manual": only `pressreel scan`.
    Manual,
}

pub fn parse_when(s: &str) -> Result<When, String> {
    let s = s.trim();
    let help = "use \"every 15m\" (or 2h, 1d), or \"manual\"";
    if s == "manual" {
        return Ok(When::Manual);
    }
    let Some(rest) = s.strip_prefix("every ") else {
        return Err(format!("\"{s}\" is not a schedule; {help}"));
    };
    let rest = rest.trim();
    let split = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let (n, unit) = rest.split_at(split);
    let n: i64 = n
        .parse()
        .map_err(|_| format!("\"{s}\": missing number; {help}"))?;
    let unit_secs = match unit.trim() {
        "m" | "min" | "minute" | "minutes" => 60,
        "h" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86_400,
        "" => return Err(format!("\"{s}\": missing unit (m, h or d); {help}")),
        u => return Err(format!("\"{s}\": unknown unit \"{u}\"; {help}")),
    };
    if n < 1 {
        return Err(format!("\"{s}\": the interval must be at least 1 minute"));
    }
    n.checked_mul(unit_secs)
        .filter(|&secs| secs <= 366 * 86_400)
        .map(When::Every)
        .ok_or_else(|| format!("\"{s}\": the interval must be at most a year"))
}

/// When a blog is next due, from the end of its last scan (None: never
/// scanned); None: manual. A time already past means "now", so after a
/// sleep or a stopped daemon there is exactly one catch-up scan. `seed`
/// (a hash of the blog's address) spreads blogs by up to 10% of the
/// interval, at most 5 minutes, so they do not all ask at the same second;
/// fixed per blog, so a restart does not move them. A last scan in the
/// future means the clock was set back: due now.
pub fn next_due(when: &When, last: Option<i64>, now: i64, seed: u64) -> Option<i64> {
    match (when, last) {
        (When::Manual, _) => None,
        (When::Every(_), None) => Some(now),
        (When::Every(_), Some(last)) if last > now => Some(now),
        (When::Every(secs), Some(last)) => {
            let spread = (secs / 10).min(300);
            Some(last + secs + (seed % (spread as u64 + 1)) as i64)
        }
    }
}

/// A fixed number per blog address, for `next_due`'s spread (FNV-1a:
/// the same on every run, unlike the standard library's hasher).
pub fn seed(url: &str) -> u64 {
    url.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn when_values() {
        assert_eq!(parse_when("every 15m").unwrap(), When::Every(900));
        assert_eq!(parse_when(" every 2 hours ").unwrap(), When::Every(7200));
        assert_eq!(parse_when("every 1d").unwrap(), When::Every(86_400));
        assert_eq!(parse_when("manual").unwrap(), When::Manual);
        for bad in [
            "every",
            "every 0m",
            "every 15",
            "every 15s",
            "every -1h",
            "daily",
            "every 9999d",
        ] {
            assert!(parse_when(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn due_times() {
        let every = When::Every(3600);
        assert_eq!(next_due(&When::Manual, Some(0), 100, 7), None);
        assert_eq!(next_due(&every, None, 100, 7), Some(100));
        // Spread: at most 10% of the interval, and the same for one seed.
        let due = next_due(&every, Some(1000), 2000, seed("https://a.example/")).unwrap();
        assert!((4600..=4960).contains(&due), "{due}");
        assert_eq!(
            next_due(&every, Some(1000), 2000, seed("https://a.example/")),
            Some(due)
        );
        // At most 5 minutes, even for a long interval.
        let day = When::Every(86_400);
        assert!(next_due(&day, Some(0), 0, u64::MAX).unwrap() <= 86_700);
        // Slept for a week: due now (a past time), one catch-up.
        assert!(next_due(&every, Some(0), 7 * 86_400, 1).unwrap() < 7 * 86_400);
        // The clock set back below the last scan: due now.
        assert_eq!(next_due(&every, Some(5000), 100, 1), Some(100));
    }
}
