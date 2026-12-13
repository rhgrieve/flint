//! Small shared helpers: paths, processes, opening files, the clipboard.

use gtk::prelude::*;
use gtk::{gdk, gio};
use std::path::{Path, PathBuf};

/// Show a path the way the user typed it (~ for home).
pub fn tilde(p: &Path) -> String {
    tilde_in(p, &dirs::home_dir().unwrap_or_default())
}

fn tilde_in(p: &Path, home: &Path) -> String {
    match p.strip_prefix(home) {
        Ok(rel) if rel.as_os_str().is_empty() => "~".to_string(),
        Ok(rel) => format!("~/{}", rel.display()),
        Err(_) => p.display().to_string(),
    }
}

/// The folder itself, or the folder a file is in.
pub fn dir_of(p: &Path) -> PathBuf {
    if p.is_dir() { p.to_path_buf() } else { p.parent().map(Path::to_path_buf).unwrap_or_default() }
}

/// The configured terminal argv with `{cwd}` filled in.
pub fn terminal_argv(terminal: &[String], cwd: &Path) -> Vec<String> {
    let cwd = cwd.display().to_string();
    terminal.iter().map(|a| a.replace("{cwd}", &cwd)).collect()
}

/// The configured terminal opened on `dir` with its default shell. The config
/// ends in "-e" (a command follows when resuming), which must go here.
pub fn terminal_here(terminal: &[String], dir: &Path) -> Vec<String> {
    let mut argv = terminal_argv(terminal, dir);
    if argv.len() > 1 && matches!(argv.last().map(String::as_str), Some("-e" | "-x" | "--" | "--command" | "--execute")) {
        argv.pop();
    }
    argv
}

/// An app's icon as an `Item::icon` string ("gicon:<serialized>").
pub fn app_icon(app: &gio::AppInfo) -> String {
    app.icon()
        .and_then(|i| IconExt::to_string(&i))
        .map(|s| format!("gicon:{s}"))
        .unwrap_or_else(|| "application-x-executable".into())
}

/// An image for an icon string: a themed icon name or "gicon:<serialized>".
pub fn icon_image(icon: &str) -> gtk::Image {
    match icon.strip_prefix("gicon:") {
        Some(s) => gio::Icon::for_string(s)
            .map(|i| gtk::Image::from_gicon(&i))
            .unwrap_or_else(|_| gtk::Image::from_icon_name("application-x-executable")),
        None => gtk::Image::from_icon_name(icon),
    }
}

pub fn clipboard() -> gdk::Clipboard {
    gdk::Display::default().unwrap().clipboard()
}

/// Start `argv` in its own session so it outlives the daemon.
pub fn spawn_detached(argv: &[String]) {
    if argv.is_empty() {
        return;
    }
    let argv = argv.to_vec();
    std::thread::spawn(move || {
        let _ = std::process::Command::new("setsid")
            .arg("-f")
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
}

pub fn content_type(p: &Path) -> String {
    if p.is_dir() {
        "inode/directory".to_string()
    } else {
        gio::content_type_guess(Some(p), None::<&[u8]>).0.to_string()
    }
}

/// Open a file or folder with its default app. xdg-open on a bare compositor
/// runs terminal apps (micro, nvim, ...) with no terminal, so they exit at
/// once; Flint starts those inside the configured terminal instead.
/// Open a web address with the default browser (xdg-open if GIO can't).
pub fn open_url(url: &str) {
    if gio::AppInfo::launch_default_for_uri(url, None::<&gio::AppLaunchContext>).is_err() {
        spawn_detached(&["xdg-open".into(), url.to_string()]);
    }
}

pub fn open_path(p: &Path, terminal: &[String]) {
    if let Some(app) = gio::AppInfo::default_for_type(&content_type(p), false)
        && open_with(&app, p, terminal)
    {
        return;
    }
    spawn_detached(&["xdg-open".into(), p.display().to_string()]);
}

/// Launch `app` on `p`, inside the terminal if it's a terminal app.
pub fn open_with(app: &gio::AppInfo, p: &Path, terminal: &[String]) -> bool {
    let wants_terminal = app
        .downcast_ref::<gio_unix::DesktopAppInfo>()
        .map(|d| d.boolean("Terminal"))
        .unwrap_or(false);
    if wants_terminal && let Some(cmdline) = app.commandline() {
        let cmdline = cmdline.to_string_lossy();
        // Exec lines may quote arguments; fall back to plain words if they're malformed.
        let words = shell_words(&cmdline).unwrap_or_else(|| cmdline.split_whitespace().map(String::from).collect());
        let mut argv = terminal_argv(terminal, &dir_of(p));
        argv.extend(words.into_iter().filter(|t| !t.starts_with('%')));
        argv.push(p.display().to_string());
        spawn_detached(&argv);
        return true;
    }
    let ctx = gdk::Display::default().unwrap().app_launch_context();
    app.launch(&[gio::File::for_path(p)], Some(&ctx)).is_ok()
}

/// Split a command line like a POSIX shell: whitespace separates words,
/// '...' is literal, "..." allows \" \\ \$ \`, and \ escapes outside quotes.
/// None on an unclosed quote or trailing backslash.
pub fn shell_words(s: &str) -> Option<Vec<String>> {
    let mut out = vec![];
    let mut cur = String::new();
    // Tracks "" so an empty quoted argument still counts as a word.
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => cur.push(c),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            c @ ('"' | '\\' | '$' | '`') => cur.push(c),
                            c => {
                                cur.push('\\');
                                cur.push(c);
                            }
                        },
                        c => cur.push(c),
                    }
                }
            }
            '\\' => {
                in_word = true;
                cur.push(chars.next()?);
            }
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    Some(out)
}

/// Replace `path` with `contents` so a crash mid-write can't leave it torn.
pub fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)
}

/// Delete all but the `keep` newest files in `dir` (by modification time).
pub fn prune_dir(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok().filter(|m| m.is_file())?;
            Some((m.modified().ok()?, e.path()))
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, p) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(v: &[&str]) -> Option<Vec<String>> {
        Some(v.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn shell_words_quotes() {
        assert_eq!(shell_words("nvim -p  %F"), w(&["nvim", "-p", "%F"]));
        assert_eq!(shell_words(r#"sh -c "echo \"hi there\"""#), w(&["sh", "-c", r#"echo "hi there""#]));
        assert_eq!(shell_words("a 'b c' d"), w(&["a", "b c", "d"]));
        assert_eq!(shell_words(r"a\ b 'it\'"), w(&["a b", r"it\"]));
        assert_eq!(shell_words(r#""a\nb" "$\$""#), w(&[r"a\nb", "$$"]));
        assert_eq!(shell_words(r#"x "" '' y"#), w(&["x", "", "", "y"]));
        assert_eq!(shell_words(r#"pre"mid dle"post"#), w(&["premid dlepost"]));
        assert_eq!(shell_words("   "), w(&[]));
        assert_eq!(shell_words("'open"), None);
        assert_eq!(shell_words("\"open"), None);
        assert_eq!(shell_words("trail\\"), None);
    }

    #[test]
    fn tilde_paths() {
        let home = Path::new("/home/me");
        assert_eq!(tilde_in(Path::new("/home/me"), home), "~");
        assert_eq!(tilde_in(Path::new("/home/me/"), home), "~");
        assert_eq!(tilde_in(Path::new("/home/me/a/b"), home), "~/a/b");
        assert_eq!(tilde_in(Path::new("/home/meow"), home), "/home/meow");
        assert_eq!(tilde_in(Path::new("/etc"), home), "/etc");
    }

    #[test]
    fn dir_of_file_and_dir() {
        let tmp = std::env::temp_dir().join(format!("flint-dirof-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("x.txt");
        std::fs::write(&f, "").unwrap();
        assert_eq!(dir_of(&tmp), tmp);
        assert_eq!(dir_of(&f), tmp);
        // Missing paths count as files.
        assert_eq!(dir_of(&tmp.join("nope")), tmp);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn terminal_here_drops_exec_flag() {
        let dir = Path::new("/tmp/x y");
        let t = |v: &[&str]| terminal_here(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>(), dir);
        assert_eq!(t(&["ghostty", "--working-directory={cwd}", "-e"]), ["ghostty", "--working-directory=/tmp/x y"]);
        assert_eq!(t(&["foot", "-D", "{cwd}"]), ["foot", "-D", "/tmp/x y"]);
        assert_eq!(t(&["kitty", "--directory", "{cwd}", "--"]), ["kitty", "--directory", "/tmp/x y"]);
    }

    #[test]
    fn atomic_write_and_prune() {
        let tmp = std::env::temp_dir().join(format!("flint-sys-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("a.json");
        write_atomic(&f, b"one").unwrap();
        write_atomic(&f, b"two").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "two");
        assert!(!tmp.join("a.json.tmp").exists());

        let logs = tmp.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        for i in 0..5 {
            let p = logs.join(format!("{i}.log"));
            std::fs::write(&p, "").unwrap();
            let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000 + i);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
        }
        prune_dir(&logs, 2);
        let mut left: Vec<String> =
            std::fs::read_dir(&logs).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["3.log", "4.log"]);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
