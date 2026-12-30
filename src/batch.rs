//! The batch format: one JSON object per line, the contract between the steps
//! (PROMPT.md, "The batch format").

use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// One video of a batch.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Line {
    pub id: String,
    pub video_url: String,
    /// The post the video belongs to; none for a video in the media library
    /// that no post uses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_url: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub post_title: String,
    /// UTC, `2026-12-02T09:00:00Z`; empty when the blog does not say.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub published: String,
    /// The picture the video was guessed from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(default)]
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default)]
    pub found_by: FoundBy,
}

/// How a video was found: `source` is api-media, api-content, rss, sitemap,
/// listing or guess; `rule` and `tier` only for a guess.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct FoundBy {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<u8>,
}

/// First 16 hex digits of the SHA-256 of the address: the same video in two
/// posts, or found by two sources, gets the same id, so it is one line.
pub fn id(video_url: &str) -> String {
    Sha256::digest(video_url.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Line {
    pub fn to_json(&self) -> String {
        // A struct of strings and numbers always serialises.
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Reads a batch. A bad line is skipped, never fatal: one broken line must
/// not hide the rest.
pub fn parse(text: &str) -> Vec<Line> {
    text.lines()
        .filter_map(|raw| serde_json::from_str::<Line>(raw).ok())
        .filter(|l| !l.video_url.is_empty())
        .collect()
}

/// Writes a whole batch at once (`write_file`).
pub fn write(path: &Path, lines: &[Line]) -> Result<(), String> {
    let text: String = lines.iter().map(|l| l.to_json() + "\n").collect();
    write_file(path, &text)
}

/// Every file pressreel writes: a temporary file (private to the user),
/// synced, then renamed, so a crash leaves the old or the new file, never
/// half of one, and another step never reads half a batch. A symlink is
/// followed, so the file it points to is replaced, not the link.
pub fn write_file(path: &Path, text: &str) -> Result<(), String> {
    let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", tmp.display());
    // A leftover keeps its old mode: made anew, so it is 0600.
    let _ = std::fs::remove_file(&tmp);
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let mut f = open.open(&tmp).map_err(fail)?;
    f.write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// `inbox/<time>-<host>.jsonl`: sorts by time, says which blog.
pub fn file_name(now: i64, host: &str) -> String {
    let t = utc(now).replace(['-', ':'], "");
    format!("{t}-{host}.jsonl")
}

/// Unix seconds as `2026-12-02T09:00:00Z`. Days to a date by Howard
/// Hinnant's civil-from-days, so no date crate is needed.
pub fn utc(secs: i64) -> String {
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Days since 1970-01-01 to (year, month, day).
pub fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// The inverse of `utc`'s date part: days since 1970-01-01.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_short() {
        let a = id("https://example.com/wp-content/uploads/2026/12/clip.mp4");
        assert_eq!(a.len(), 16);
        assert_eq!(
            a,
            id("https://example.com/wp-content/uploads/2026/12/clip.mp4")
        );
        assert_ne!(
            a,
            id("https://example.com/wp-content/uploads/2026/12/clip2.mp4")
        );
        // SHA-256 of "abc" starts with ba7816bf8f01cfea.
        assert_eq!(id("abc"), "ba7816bf8f01cfea");
    }

    #[test]
    fn bad_lines_are_skipped() {
        let text = "{\"id\":\"a\",\"video_url\":\"https://e.com/a.mp4\"}\nnot json\n\n{\"id\":\"b\"}\n{\"id\":\"c\",\"video_url\":\"https://e.com/c.mp4\"}\n";
        let ids: Vec<String> = parse(text).into_iter().map(|l| l.id).collect();
        assert_eq!(ids, ["a", "c"]);
    }

    #[test]
    fn dates() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_798_538_400), "2026-12-29T10:00:00Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(
            days_from_civil(2026, 12, 29) * 86_400 + 36_000,
            1_798_538_400
        );
        assert_eq!(days_from_civil(1969, 12, 31), -1);
        assert_eq!(
            file_name(1_798_538_400, "example.com"),
            "20261229T100000Z-example.com.jsonl"
        );
    }

    #[test]
    fn writes_whole_files() {
        let dir = std::env::temp_dir().join(format!("pressreel-batch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("b.jsonl");
        let line = Line {
            id: id("https://e.com/a.mp4"),
            video_url: "https://e.com/a.mp4".into(),
            ..Line::default()
        };
        write(&p, std::slice::from_ref(&line)).unwrap();
        assert_eq!(parse(&std::fs::read_to_string(&p).unwrap()), vec![line]);
        assert!(!dir.join("b.jsonl.tmp").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn writes_through_a_symlink() {
        let dir = std::env::temp_dir().join(format!("pressreel-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (real, link) = (dir.join("real.toml"), dir.join("link.toml"));
        std::fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_file(&link, "new").unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
