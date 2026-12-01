//! Freedesktop `.desktop` application index + launcher, written from scratch.
//!
//! - Scans `$XDG_DATA_HOME/applications` then every `$XDG_DATA_DIRS/*/applications`
//!   (user entries shadow system ones by desktop-file ID, like every compliant launcher)
//! - Honors `NoDisplay`, `Hidden`, `OnlyShowIn`, `NotShowIn`, `TryExec`, localized
//!   `Name[tr]` / `GenericName[tr]` / `Keywords[tr]`, and `[Desktop Action …]` groups
//! - Parses `Exec` per the spec (quoting, escapes, field codes) and spawns detached
//!   (`setsid`) so apps outlive the bar; reaps children on a tiny helper thread
//! - `Terminal=true` apps are wrapped with `$TERMINAL` or the first terminal found

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One `[Desktop Action …]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopAction {
    pub name: String,
    pub exec: String,
}

/// One launchable application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopEntry {
    /// Desktop-file ID (e.g. `org.mozilla.firefox.desktop`).
    pub id: String,
    pub name: String,
    pub generic_name: String,
    pub comment: String,
    pub keywords: String,
    pub exec: String,
    pub icon: String,
    pub terminal: bool,
    pub path: PathBuf,
    pub actions: Vec<DesktopAction>,
}

impl DesktopEntry {
    /// Short command name for matching / display (`firefox`, `code`, ...).
    pub fn exec_basename(&self) -> String {
        split_exec(&self.exec)
            .into_iter()
            .find(|a| !a.contains('='))
            .map(|a| {
                Path::new(&a)
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or(a)
            })
            .unwrap_or_default()
    }
}

/// Ordered application directories (highest priority first).
pub fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home = std::env::var("HOME").unwrap_or_default();
    let data_home = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&home).join(".local/share"));
    dirs.push(data_home.join("applications"));
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    for d in data_dirs.split(':').filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(d).join("applications"));
    }
    // Flatpak exports are usually in XDG_DATA_DIRS already; add them if missing.
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs.push(PathBuf::from(&home).join(".local/share/flatpak/exports/share/applications"));
    let mut seen = HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}

/// Preferred locale tags, most specific first (`tr_TR`, `tr`).
pub fn locale_tags() -> Vec<String> {
    let raw = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty() && v != "C"))
        .unwrap_or_default();
    let base = raw.split(['.', '@']).next().unwrap_or("").to_string();
    let mut tags = Vec::new();
    if !base.is_empty() {
        tags.push(base.clone());
        if let Some((lang, _)) = base.split_once('_') {
            tags.push(lang.to_string());
        }
    }
    tags
}

fn current_desktops() -> Vec<String> {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

/// Unescape a `.desktop` string value (`\s \n \t \r \\`).
fn unescape_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn in_path(bin: &str) -> bool {
    if bin.is_empty() {
        return false;
    }
    if bin.contains('/') {
        return Path::new(bin).is_file();
    }
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

#[derive(Default)]
struct Group {
    name: String,
    keys: Vec<(String, String)>,
}

fn parse_groups(text: &str) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            groups.push(Group {
                name: line[1..line.len() - 1].to_string(),
                keys: Vec::new(),
            });
            continue;
        }
        if let (Some(g), Some((k, v))) = (groups.last_mut(), line.split_once('=')) {
            g.keys.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    groups
}

fn localized(keys: &[(String, String)], key: &str, tags: &[String]) -> Option<String> {
    for tag in tags {
        let lk = format!("{key}[{tag}]");
        if let Some((_, v)) = keys.iter().find(|(k, _)| *k == lk) {
            return Some(unescape_value(v));
        }
    }
    keys.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| unescape_value(v))
}

fn plain<'a>(keys: &'a [(String, String)], key: &str) -> Option<&'a str> {
    keys.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Parse one `.desktop` file. Returns `None` for hidden / non-application entries.
pub fn parse_desktop_file(
    id: &str,
    path: &Path,
    text: &str,
    tags: &[String],
    desktops: &[String],
) -> Option<DesktopEntry> {
    let groups = parse_groups(text);
    let main = groups.iter().find(|g| g.name == "Desktop Entry")?;
    let k = &main.keys;
    if plain(k, "Type").unwrap_or("Application") != "Application" {
        return None;
    }
    if plain(k, "NoDisplay") == Some("true") || plain(k, "Hidden") == Some("true") {
        return None;
    }
    let list = |v: Option<&str>| -> Vec<String> {
        v.unwrap_or("")
            .split(';')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .collect()
    };
    let only = list(plain(k, "OnlyShowIn"));
    if !only.is_empty() && !only.iter().any(|d| desktops.contains(d)) {
        return None;
    }
    let not = list(plain(k, "NotShowIn"));
    if not.iter().any(|d| desktops.contains(d)) {
        return None;
    }
    if let Some(try_exec) = plain(k, "TryExec") {
        if !in_path(&unescape_value(try_exec)) {
            return None;
        }
    }
    let name = localized(k, "Name", tags)?;
    let exec = plain(k, "Exec").map(unescape_value).unwrap_or_default();
    if exec.trim().is_empty() && plain(k, "DBusActivatable") != Some("true") {
        return None;
    }

    let mut actions = Vec::new();
    let declared: Vec<&str> = plain(k, "Actions")
        .unwrap_or("")
        .split(';')
        .filter(|s| !s.is_empty())
        .collect();
    for a in declared.iter().take(6) {
        let gname = format!("Desktop Action {a}");
        if let Some(g) = groups.iter().find(|g| g.name == gname) {
            if let (Some(n), Some(e)) = (localized(&g.keys, "Name", tags), plain(&g.keys, "Exec")) {
                actions.push(DesktopAction {
                    name: n,
                    exec: unescape_value(e),
                });
            }
        }
    }

    Some(DesktopEntry {
        id: id.to_string(),
        name,
        generic_name: localized(k, "GenericName", tags).unwrap_or_default(),
        comment: localized(k, "Comment", tags).unwrap_or_default(),
        keywords: localized(k, "Keywords", tags)
            .unwrap_or_default()
            .replace(';', " "),
        exec,
        icon: plain(k, "Icon").map(unescape_value).unwrap_or_default(),
        terminal: plain(k, "Terminal") == Some("true"),
        path: path.to_path_buf(),
        actions,
    })
}

fn collect_files(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>, depth: u8) {
    if depth > 3 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let path = ent.path();
        let fname = ent.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            collect_files(&path, &format!("{prefix}{fname}-"), out, depth + 1);
        } else if fname.ends_with(".desktop") {
            out.push((format!("{prefix}{fname}"), path));
        }
    }
}

/// Scan all application directories (blocking; call from a worker thread).
pub fn scan_applications() -> Vec<DesktopEntry> {
    let tags = locale_tags();
    let desktops = current_desktops();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for dir in application_dirs() {
        let mut files = Vec::new();
        collect_files(&dir, "", &mut files, 0);
        files.sort();
        for (id, path) in files {
            // First directory wins (user entries shadow system ones) even if hidden.
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if meta.len() > 256 * 1024 {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if let Some(e) = parse_desktop_file(&id, &path, &text, &tags, &desktops) {
                out.push(e);
            }
        }
    }
    out.sort_by_cached_key(|e| e.name.to_lowercase());
    out
}

/// Split an `Exec` value into argv per the Desktop Entry spec (quotes + escapes).
pub fn split_exec(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                has_token = true;
            }
            '\\' if in_quotes => {
                if let Some(&n) = chars.peek() {
                    if matches!(n, '"' | '`' | '$' | '\\') {
                        cur.push(n);
                        chars.next();
                        continue;
                    }
                }
                cur.push('\\');
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token || !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            _ => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if has_token || !cur.is_empty() {
        args.push(cur);
    }
    args
}

/// Expand field codes (`%f %F %u %U ...` dropped, `%i %c %k` expanded, `%%` → `%`).
pub fn expand_field_codes(args: Vec<String>, entry: &DesktopEntry) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 2);
    for a in args {
        match a.as_str() {
            "%f" | "%F" | "%u" | "%U" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => continue,
            "%i" => {
                if !entry.icon.is_empty() {
                    out.push("--icon".into());
                    out.push(entry.icon.clone());
                }
                continue;
            }
            _ => {}
        }
        let mut s = String::with_capacity(a.len());
        let mut chars = a.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '%' {
                match chars.next() {
                    Some('%') => s.push('%'),
                    Some('c') => s.push_str(&entry.name),
                    Some('k') => s.push_str(&entry.path.to_string_lossy()),
                    Some(_) | None => {}
                }
            } else {
                s.push(c);
            }
        }
        if !s.is_empty() {
            out.push(s);
        }
    }
    out
}

/// Find a terminal emulator and build the wrapper argv prefix for `Terminal=true` apps.
pub fn terminal_prefix() -> Option<Vec<String>> {
    let env_term = std::env::var("TERMINAL").ok().filter(|t| in_path(t));
    let candidates = [
        "foot",
        "kitty",
        "alacritty",
        "wezterm",
        "ghostty",
        "konsole",
        "gnome-terminal",
        "xfce4-terminal",
        "xterm",
    ];
    let term = env_term.or_else(|| {
        candidates
            .iter()
            .find(|t| in_path(t))
            .map(|t| t.to_string())
    })?;
    let base = Path::new(&term)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| term.clone());
    Some(match base.as_str() {
        "foot" | "kitty" => vec![term],
        "wezterm" => vec![term, "start".into(), "--".into()],
        "gnome-terminal" => vec![term, "--".into()],
        _ => vec![term, "-e".into()],
    })
}

/// Spawn an argv fully detached from BarCrab (new session, null stdio, reaped).
pub fn spawn_detached(argv: &[String], workdir: Option<&Path>) -> Result<(), String> {
    let (bin, rest) = argv.split_first().ok_or("boş komut")?;
    let mut cmd = Command::new(bin);
    cmd.args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = workdir {
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    } else if let Ok(home) = std::env::var("HOME") {
        cmd.current_dir(home);
    }
    // Drop BarCrab-specific environment so children behave like normal launches.
    cmd.env_remove("RUST_LOG");
    // SAFETY: `setsid` is async-signal-safe and only detaches the child's session.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("{bin}: {e}"))?;
    // Reap on a tiny helper thread so no zombie is left behind.
    let _ = std::thread::Builder::new()
        .name("barcrab-reap".into())
        .stack_size(32 * 1024)
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// Launch an application (or one of its desktop actions).
pub fn launch(entry: &DesktopEntry, action: Option<usize>) -> Result<(), String> {
    let exec = match action {
        Some(i) => entry
            .actions
            .get(i)
            .map(|a| a.exec.as_str())
            .unwrap_or(entry.exec.as_str()),
        None => entry.exec.as_str(),
    };
    let mut argv = expand_field_codes(split_exec(exec), entry);
    if argv.is_empty() {
        // DBusActivatable without Exec: fall back to gtk-launch if present
        if in_path("gtk-launch") {
            argv = vec![
                "gtk-launch".into(),
                entry.id.trim_end_matches(".desktop").to_string(),
            ];
        } else {
            return Err("Exec yok".into());
        }
    }
    if entry.terminal {
        if let Some(mut prefix) = terminal_prefix() {
            prefix.extend(argv);
            argv = prefix;
        }
    }
    spawn_detached(&argv, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIREFOX: &str = r#"[Desktop Entry]
Name=Firefox
Name[tr]=Firefox Tarayıcı
GenericName=Web Browser
GenericName[tr]=Web Tarayıcı
Keywords=Internet;WWW;
Exec=/usr/lib/firefox/firefox %u
Icon=firefox
Type=Application
Actions=new-window;new-private-window;

[Desktop Action new-private-window]
Name=New Private Window
Name[tr]=Yeni özel pencere
Exec=/usr/lib/firefox/firefox --private-window %u
"#;

    #[test]
    fn parses_localized_entry_and_actions() {
        let tags = vec!["tr_TR".to_string(), "tr".to_string()];
        let e = parse_desktop_file("firefox.desktop", Path::new("/x"), FIREFOX, &tags, &[])
            .expect("entry");
        assert_eq!(e.name, "Firefox Tarayıcı");
        assert_eq!(e.generic_name, "Web Tarayıcı");
        assert_eq!(e.actions.len(), 1);
        assert_eq!(e.actions[0].name, "Yeni özel pencere");
        assert_eq!(e.exec_basename(), "firefox");
    }

    #[test]
    fn hides_nodisplay_and_wrong_desktop() {
        let hidden = "[Desktop Entry]\nName=X\nExec=x\nNoDisplay=true\n";
        assert!(parse_desktop_file("x", Path::new("/x"), hidden, &[], &[]).is_none());
        let kde = "[Desktop Entry]\nName=X\nExec=x\nOnlyShowIn=KDE;\n";
        assert!(parse_desktop_file("x", Path::new("/x"), kde, &[], &["hyprland".into()]).is_none());
        let link = "[Desktop Entry]\nName=X\nType=Link\nURL=x\n";
        assert!(parse_desktop_file("x", Path::new("/x"), link, &[], &[]).is_none());
    }

    #[test]
    fn exec_quoting_and_field_codes() {
        let args = split_exec(r#"env FOO=1 "/opt/my app/run" --name="a b" "q\"x" %U"#);
        assert_eq!(
            args,
            vec![
                "env",
                "FOO=1",
                "/opt/my app/run",
                "--name=a b",
                "q\"x",
                "%U"
            ]
        );
        let entry = parse_desktop_file(
            "f",
            Path::new("/apps/f.desktop"),
            "[Desktop Entry]\nName=Foo\nExec=foo %i %c 100%% %f\nIcon=foo-icon\n",
            &[],
            &[],
        )
        .expect("entry");
        let argv = expand_field_codes(split_exec(&entry.exec), &entry);
        assert_eq!(argv, vec!["foo", "--icon", "foo-icon", "Foo", "100%"]);
    }
}
