//! `~/.pressreel/config.toml`: everything a user may change, in one
//! commented file. Commands only ever *append* to it, as text, so the
//! user's comments and layout are never rewritten. A missing file is the
//! same as an empty one: every setting has a default.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Where pressreel keeps its files.
#[derive(Clone, Debug)]
pub struct Paths {
    pub home: PathBuf,
    pub config: PathBuf,
    pub state: PathBuf,
    pub inbox: PathBuf,
    pub done: PathBuf,
    /// One lock file per blog: a scan holds it while it runs.
    pub locks: PathBuf,
    /// The hooks' errors and results (`status` shows the last one).
    pub hooks_log: PathBuf,
}

impl Paths {
    /// `$PRESSREEL_HOME`, else `~/.pressreel`.
    pub fn from_env() -> Result<Paths, String> {
        let home = match std::env::var_os("PRESSREEL_HOME") {
            Some(h) if !h.is_empty() => PathBuf::from(h),
            _ => user_home()?.join(".pressreel"),
        };
        Ok(Paths::at(home))
    }

    pub fn at(home: PathBuf) -> Paths {
        Paths {
            config: home.join("config.toml"),
            state: home.join("state.db"),
            inbox: home.join("inbox"),
            done: home.join("done"),
            locks: home.join("locks"),
            hooks_log: home.join("hooks.log"),
            home,
        }
    }

    /// Creates the folders. On macOS and Linux the pressreel folder is
    /// readable only by the user: what you collect is nobody else's business.
    pub fn create(&self) -> Result<(), String> {
        for dir in [&self.home, &self.inbox, &self.done] {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        private(&self.home, 0o700)
    }
}

/// A lock file, opened (and its folder made): the caller locks it. The
/// system releases the lock when the file is closed or the process ends.
pub fn lock_file(path: &Path) -> Result<std::fs::File, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))
}

fn user_home() -> Result<PathBuf, String> {
    std::env::home_dir()
        .filter(|h| !h.as_os_str().is_empty())
        .ok_or_else(|| {
            "cannot find your home folder; set PRESSREEL_HOME to a folder for pressreel".into()
        })
}

#[cfg(unix)]
fn private(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("cannot protect {}: {e}", path.display()))
}

#[cfg(not(unix))]
fn private(_: &Path, _: u32) -> Result<(), String> {
    // On Windows the user's profile folder is already private to the user.
    Ok(())
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub blog: Vec<Blog>,
    pub hooks: Hooks,
}

/// Commands run by `start` (and `review` for `on_kept`), `{file}` being
/// the new batch or the finished batch's kept.txt.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Hooks {
    pub on_batch: Option<String>,
    pub on_kept: Option<String>,
}

/// Where a blog's posts are listed from.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The REST API, then RSS if the API is closed.
    #[default]
    Auto,
    Api,
    Rss,
}

impl Source {
    pub fn parse(s: &str) -> Option<Source> {
        match s {
            "auto" => Some(Source::Auto),
            "api" => Some(Source::Api),
            "rss" => Some(Source::Rss),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Blog {
    pub url: String,
    /// When `start` scans it.
    #[serde(default = "default_when")]
    pub when: String,
    #[serde(default)]
    pub source: Source,
    /// Allows this blog's exact host and port even if private (test blogs).
    #[serde(default)]
    pub allow_private: bool,
    /// Also try the weak guesses (tier 3): many more requests.
    #[serde(default)]
    pub deep: bool,
    /// Posts in these categories or tags (names or slugs) are skipped.
    #[serde(default)]
    pub exclude: Vec<String>,
}

fn default_when() -> String {
    "every 15m".into()
}

impl Default for Blog {
    fn default() -> Blog {
        Blog {
            url: String::new(),
            when: default_when(),
            source: Source::Auto,
            allow_private: false,
            deep: false,
            exclude: Vec::new(),
        }
    }
}

impl Config {
    /// Reads the config; a missing file gives the defaults.
    pub fn load(path: &Path) -> Result<Config, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Config::parse(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        // toml's message already names the line and shows the mistake.
        let cfg: Config = toml::from_str(text)
            .map_err(|e| format!("{e}\nFix this line, or remove it to use the default."))?;
        for b in &cfg.blog {
            crate::schedule::parse_when(&b.when)
                .map_err(|e| format!("blog {}: when = {e}", b.url))?;
        }
        Ok(cfg)
    }
}

// --- Appending ---------------------------------------------------------------

/// Written when the file does not exist yet, so the file documents itself.
const TEMPLATE: &str = r#"# pressreel settings. Lines starting with # are comments.
# Commands add blocks below without touching your comments.
#
# [[blog]]
# url = "https://example.com"
# when = "every 15m"         # or "every 2h", "every 1d", or "manual"
# source = "auto"            # auto: REST API, then RSS if the API is closed | api | rss
# allow_private = false      # only for a test blog on this computer or your network
# deep = false               # also try the weak guesses (tier 3): many more requests
# exclude = ["sponsored"]    # skip posts in these categories or tags (names or slugs)
#
# Optional: a command after each step. on_batch runs from `pressreel start`;
# on_kept from `start` and `review`. {file} is the new batch, or the kept.txt
# of a batch you finished reviewing, already quoted: do not quote it again.
# [hooks]
# on_batch = "curl -s -d @{file} https://ntfy.sh/my-topic"
# on_kept  = "aria2c -d ~/Movies/pressreel -i {file}"

"#;

/// Appends `block` to the config file, creating it from the template first.
/// The result is parsed before anything is written, so a mistake can never
/// leave a broken file behind.
pub fn append(path: &Path, block: &str) -> Result<(), String> {
    let old = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => TEMPLATE.to_string(),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let mut new = old;
    if !new.is_empty() && !new.ends_with('\n') {
        new.push('\n');
    }
    new.push('\n');
    new.push_str(block);
    Config::parse(&new).map_err(|e| format!("the new settings would not be valid: {e}"))?;
    crate::batch::write_file(path, &new)
}

/// Removes the `[[blog]]` block of `url` (exactly as the config has it),
/// keeping every other line and comment. The result is checked before it
/// is written: only that blog may be gone, everything else the same.
pub fn remove(path: &Path, url: &str) -> Result<(), String> {
    let old = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let lines: Vec<&str> = old.split_inclusive('\n').collect();
    let header = |l: &str| l.trim_start().starts_with('[') && !l.contains('=');
    let mut new = String::new();
    let mut i = 0;
    while i < lines.len() {
        let mut end = i + 1;
        while end < lines.len() && !header(lines[end]) {
            end += 1;
        }
        // Comments and blank lines just before the next header go with it.
        while end > i + 1 && matches!(lines[end - 1].trim_start().chars().next(), None | Some('#'))
        {
            end -= 1;
        }
        let section = lines[i..end].concat();
        let ours = lines[i].trim() == "[[blog]]"
            && Config::parse(&section).is_ok_and(|c| c.blog.first().is_some_and(|b| b.url == url));
        if !ours {
            new.push_str(&section);
        }
        i = end;
    }
    let (before, after) = (Config::parse(&old)?, Config::parse(&new));
    let expected: Vec<&Blog> = before.blog.iter().filter(|b| b.url != url).collect();
    match after {
        Ok(a) if a.blog.iter().collect::<Vec<_>>() == expected && a.hooks == before.hooks => {
            crate::batch::write_file(path, &new)
        }
        _ => Err(format!(
            "could not remove {url} from {} safely: delete its [[blog]] block by hand.",
            path.display()
        )),
    }
}

/// The `[[blog]]` block `pressreel add` appends.
pub fn blog_block(b: &Blog) -> String {
    let mut s = format!(
        "[[blog]]\nurl = {}\nwhen = {}\n",
        quote(&b.url),
        quote(&b.when)
    );
    match b.source {
        Source::Auto => {}
        Source::Api => s.push_str("source = \"api\"\n"),
        Source::Rss => s.push_str("source = \"rss\"\n"),
    }
    if !b.exclude.is_empty() {
        let list: Vec<String> = b.exclude.iter().map(|x| quote(x)).collect();
        s.push_str(&format!("exclude = [{}]\n", list.join(", ")));
    }
    if b.allow_private {
        s.push_str("allow_private = true   # this exact host and port only\n");
    }
    s
}

/// A TOML basic string, escaped by hand (the toml crate's writer would add a
/// dependency for this one use).
fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pressreel-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn blog(url: &str) -> Blog {
        Blog {
            url: url.into(),
            ..Blog::default()
        }
    }

    #[test]
    fn empty_config_works_and_mistakes_name_the_line() {
        assert!(Config::parse("").unwrap().blog.is_empty());
        assert!(Config::load(Path::new("/nonexistent/pressreel/config.toml")).is_ok());
        let e =
            Config::parse("[[blog]]\nurl = \"https://a.example\"\nsorce = \"rss\"\n").unwrap_err();
        assert!(e.contains("sorce") && e.contains("line 3"), "{e}");
    }

    #[test]
    fn hooks_and_schedules_are_checked() {
        let cfg = Config::parse(
            "[hooks]\non_kept = \"aria2c -i {file}\"\n[[blog]]\nurl = \"https://b.example\"\nwhen = \"every 2h\"\n",
        )
        .unwrap();
        assert_eq!(cfg.hooks.on_kept.as_deref(), Some("aria2c -i {file}"));
        assert_eq!(cfg.hooks.on_batch, None);
        let bad =
            Config::parse("[[blog]]\nurl = \"https://b.example\"\nwhen = \"daily\"\n").unwrap_err();
        assert!(
            bad.contains("https://b.example") && bad.contains("not a schedule"),
            "{bad}"
        );
        assert!(
            Config::parse("[hooks]\non_scan = \"x\"\n").is_err(),
            "unknown hook"
        );
    }

    #[test]
    fn append_keeps_comments_and_never_breaks_the_file() {
        let dir = temp_dir("append");
        let path = dir.join("config.toml");
        std::fs::write(&path, "# my own note").unwrap();
        let b = Blog {
            source: Source::Rss,
            allow_private: true,
            exclude: vec!["Sponsored".into(), "a \"b\"".into()],
            ..blog("https://a.example/\"odd\"")
        };
        append(&path, &blog_block(&b)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# my own note\n"));
        assert_eq!(Config::parse(&text).unwrap().blog, vec![b]);

        // An invalid block is refused and the file stays as it was.
        assert!(append(&path, "[[blog]]\nnot valid").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remove_takes_out_one_block_and_keeps_the_rest() {
        let dir = temp_dir("remove");
        let path = dir.join("config.toml");
        let text = "# mine\n[[blog]]\nurl = \"https://a.example/\"\n# about b\n\n[[blog]]\nurl = \"https://b.example/\"\nexclude = [\n  \"x\",\n]\n\n# hooks\n[hooks]\non_batch = \"true\"\n";
        std::fs::write(&path, text).unwrap();
        remove(&path, "https://b.example/").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# mine\n[[blog]]\nurl = \"https://a.example/\"\n# about b\n\n\n# hooks\n[hooks]\non_batch = \"true\"\n"
        );
        remove(&path, "https://a.example/").unwrap();
        assert!(Config::load(&path).unwrap().blog.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_append_writes_the_commented_template() {
        let dir = temp_dir("template");
        let path = dir.join("config.toml");
        append(&path, &blog_block(&blog("https://a.example"))).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# pressreel settings."));
        assert_eq!(
            Config::parse(&text).unwrap().blog,
            vec![blog("https://a.example")]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn home_folder_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        let paths = Paths::at(dir.join("home"));
        paths.create().unwrap();
        let mode = std::fs::metadata(&paths.home).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert!(paths.inbox.is_dir() && paths.done.is_dir());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
