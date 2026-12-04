//! Finding command-line tools (`gh`, `claude`). GUI apps on macOS get a bare
//! PATH (and on Linux a desktop launcher may too), so the login shell's PATH is
//! asked for once and searched first, then the usual install locations.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The interactive login shell's PATH, asked once.
fn login_path() -> Option<&'static str> {
    // Windows: no POSIX login shell; GUI apps already get the full PATH.
    if cfg!(windows) {
        return None;
    }
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    PATH.get_or_init(|| {
        // Markers: an interactive shell may print its own things (motd, prompts).
        let script = r#"printf '__GHB__%s__GHB__' "$PATH""#;
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let out = Command::new(shell).args(["-i", "-l", "-c", script]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        text.split("__GHB__").nth(1).filter(|s| !s.is_empty()).map(str::to_string)
    })
    .as_deref()
}

/// Full path to `name`: an explicit path if given, else the login shell's PATH,
/// the process PATH, then common install folders.
pub fn which(name: &str, given: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = given.map(str::trim).filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
    let dirs = login_path()
        .into_iter()
        .flat_map(|p| p.split(':').map(PathBuf::from).collect::<Vec<_>>())
        .chain(std::env::var_os("PATH").into_iter().flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>()))
        .chain([
            home.join(".local/bin"),
            home.join(".claude/local"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/home/linuxbrew/.linuxbrew/bin"),
            PathBuf::from("/snap/bin"),
        ])
        .chain(windows_dirs());
    // Windows executables carry an extension (gh.exe, claude.cmd).
    let exts: &[&str] = if cfg!(windows) { &["", ".exe", ".cmd", ".bat"] } else { &[""] };
    dirs.flat_map(|d| exts.iter().map(move |e| d.join(format!("{name}{e}")))).find(|p| p.is_file())
}

/// Usual Windows install folders, for when the app was started with a stale PATH.
fn windows_dirs() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let var = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let mut dirs = Vec::new();
    for pf in [var("ProgramFiles"), var("ProgramFiles(x86)")].into_iter().flatten() {
        dirs.push(pf.join("GitHub CLI"));
    }
    if let Some(local) = var("LOCALAPPDATA") {
        dirs.push(local.join("Programs").join("GitHub CLI"));
        dirs.push(local.join("Microsoft").join("WinGet").join("Links"));
    }
    if let Some(roaming) = var("APPDATA") {
        dirs.push(roaming.join("npm"));
    }
    dirs
}

/// The PATH to give child processes: the login shell's, so tools they call
/// (git, node…) resolve the same as in a terminal.
pub fn child_path() -> Option<&'static str> {
    login_path()
}
