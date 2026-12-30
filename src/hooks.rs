//! `on_batch` and `on_kept`: the user's own commands, run in the background
//! so the scheduler never waits for them. A hook that fails or hangs
//! changes nothing in pressreel: its result is written to `hooks.log`
//! (shown by `status`) and that is all. A hook is never stopped: a
//! download can rightly take hours.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};

/// The command with `{file}` replaced by the file, quoted for the shell so
/// no file name can run anything. Pure.
pub fn command_line(template: &str, file: &Path) -> Result<String, String> {
    let file = file.to_string_lossy();
    let quoted = if cfg!(windows) {
        // cmd.exe expands %VAR% even inside quotes, and a Windows file name
        // cannot hold a double quote: refuse the one, quote the rest.
        if file.contains('%') {
            return Err(format!(
                "{file}: a % in the path cannot be passed to cmd safely"
            ));
        }
        format!("\"{file}\"")
    } else {
        format!("'{}'", file.replace('\'', r"'\''"))
    };
    Ok(template.replace("{file}", &quoted))
}

/// Runs `name` (on_batch or on_kept) for `file` in a thread: its errors
/// (stderr) and its result go to `log`; its output is not kept.
pub fn run(name: &'static str, template: &str, file: &Path, log: &Path) {
    let (template, file, log) = (template.to_string(), file.to_path_buf(), log.to_path_buf());
    std::thread::spawn(move || {
        let result = command_line(&template, &file)
            .and_then(|line| spawn(&line, &log))
            .and_then(|mut c| c.wait().map_err(|e| e.to_string()));
        let how = match result {
            Ok(s) if s.success() => "ok".to_string(),
            Ok(s) => format!("failed ({s})"),
            Err(e) => format!("failed: {e}"),
        };
        note(&log, &format!("{name} {}: {how}", file.display()));
    });
}

fn spawn(line: &str, log: &Path) -> Result<std::process::Child, String> {
    let errors = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .map_err(|e| format!("cannot open {}: {e}", log.display()))?;
    #[cfg(windows)]
    let mut c = {
        // Raw: Rust's own quoting of an argument is not what cmd.exe reads.
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        // /S and outer quotes: cmd then strips exactly those two, whatever
        // the line holds (`"C:\\Program Files\\x.exe" {file}` keeps its quotes).
        c.raw_arg(format!("/S /C \"{line}\""));
        c
    };
    #[cfg(not(windows))]
    let mut c = {
        let mut c = Command::new("sh");
        c.args(["-c", line]);
        c
    };
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(errors)
        .spawn()
        .map_err(|e| format!("cannot start the command: {e}"))
}

/// One line of ours in the log, marked so `status` can find it among the
/// commands' own messages.
fn note(log: &Path, text: &str) {
    let line = format!(
        "pressreel {} {text}\n",
        crate::batch::utc(crate::batch::now())
    );
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// The last hook result, for `status`: from the log's last 64 KB only (it
/// grows with the commands' messages), whatever their encoding.
pub fn last(log: &Path) -> Option<String> {
    let mut f = std::fs::File::open(log).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(64 * 1024)))
        .ok()?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail).ok()?;
    String::from_utf8_lossy(&tail)
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("pressreel "))
        .map(str::to_string)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Waits for a hook result containing `want` (no fixed sleep).
    pub fn wait_for(log: &Path, want: &str) -> String {
        let start = Instant::now();
        loop {
            if let Some(l) = last(log).filter(|l| l.contains(want)) {
                return l;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "no {want} in the log"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    #[cfg(unix)]
    fn file_names_cannot_run_anything() {
        let f = Path::new("/tmp/it's $(rm -rf ~); x.txt");
        assert_eq!(
            command_line("cat {file}", f).unwrap(),
            r"cat '/tmp/it'\''s $(rm -rf ~); x.txt'"
        );
    }

    #[test]
    #[cfg(unix)]
    fn hooks_run_in_the_background_and_report() {
        let dir = std::env::temp_dir().join(format!("pressreel-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (log, file) = (dir.join("hooks.log"), dir.join("a b.txt"));
        std::fs::write(&file, "x").unwrap();
        // A hook that hangs does not block the caller.
        let started = Instant::now();
        run("on_batch", "sleep 30", &file, &log);
        assert!(started.elapsed() < Duration::from_secs(1));
        run("on_kept", "cp {file} {file}.copy", &file, &log);
        assert!(wait_for(&log, "on_kept").ends_with(": ok"));
        assert!(dir.join("a b.txt.copy").exists());
        // Its messages, even not UTF-8, do not hide the result.
        run("on_kept", r"printf 'oops \377\n' >&2; exit 3", &file, &log);
        assert!(wait_for(&log, "failed").contains("exit status: 3"));
        assert!(String::from_utf8_lossy(&std::fs::read(&log).unwrap()).contains("oops"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
