//! Finding git when this process's `PATH` doesn't have it.
//!
//! A program gets its environment from whatever started it, as that
//! environment was when *it* started. On Windows that's often older than
//! the registry's: an installer's "Launch tt-git" run from a browser that
//! has been open since before Git was installed, a shell or launcher left
//! open, Explorer before it saw a change. tt-git runs `git` by name, so
//! with that `PATH` every repository fails to open with "could not run
//! git: program not found".
//!
//! On Windows, [`repair`] (run first thing in `main`) adds the folders of
//! the registry's `PATH` (the machine's, then the user's), and failing that
//! Git for Windows' own `cmd` folder, to the end of this process's `PATH`
//! when git isn't on it. Everything tt-git starts (git, plugins, terminal
//! panes, editors) gets the repaired `PATH`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// git's file name in a `PATH` folder.
const GIT: &str = if cfg!(windows) { "git.exe" } else { "git" };

/// Whether `path` (a `PATH` value) has a folder with git in it.
pub fn has_git(path: &OsStr) -> bool {
    std::env::split_paths(path).any(|dir| dir.join(GIT).is_file())
}

/// `current` with each folder of `extra` that it lacks added at the end,
/// in order. Folders match ignoring case and a trailing separator, as
/// Windows matches them; empty ones are skipped.
pub fn merge(current: Vec<PathBuf>, extra: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    fn key(dir: &Path) -> String {
        dir.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
    }
    let mut seen: Vec<String> = current.iter().map(|d| key(d)).collect();
    let mut merged = current;
    for dir in extra {
        let k = key(&dir);
        if k.is_empty() || seen.contains(&k) {
            continue;
        }
        seen.push(k);
        merged.push(dir);
    }
    merged
}

/// `value` with each `%NAME%` replaced by `lookup(NAME)`, as Windows
/// expands a `REG_EXPAND_SZ` value. A name `lookup` doesn't know, and a
/// lone `%`, stay as they're written.
pub fn expand(value: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match (!name.is_empty()).then(|| lookup(name)).flatten() {
                    Some(v) => {
                        out.push_str(&v);
                        rest = &after[end + 1..];
                    }
                    None => {
                        out.push_str(&rest[start..start + end + 2]);
                        rest = &after[end + 1..];
                    }
                }
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Adds the registry's `PATH`, then Git for Windows' install folder, to
/// this process's `PATH` when git isn't on it. Returns what it did, for the
/// log (`None` when git was on `PATH` already).
#[cfg(windows)]
pub fn repair() -> Option<String> {
    use windows_registry::{CURRENT_USER, LOCAL_MACHINE};

    let current = std::env::var_os("PATH").unwrap_or_default();
    if has_git(&current) {
        return None;
    }
    let lookup = |name: &str| std::env::var(name).ok();
    let mut extra = Vec::new();
    for (root, key) in [
        (
            LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
        (CURRENT_USER, "Environment"),
    ] {
        if let Ok(value) = root.open(key).and_then(|k| k.get_string("Path")) {
            extra.extend(std::env::split_paths(&expand(&value, lookup)));
        }
    }
    for root in [LOCAL_MACHINE, CURRENT_USER] {
        if let Ok(dir) = root
            .open(r"SOFTWARE\GitForWindows")
            .and_then(|k| k.get_string("InstallPath"))
        {
            extra.push(PathBuf::from(dir).join("cmd"));
        }
    }
    let merged = merge(std::env::split_paths(&current).collect(), extra);
    let Ok(joined) = std::env::join_paths(&merged) else {
        return Some("git isn't on PATH, and the registry's PATH couldn't be added to it".into());
    };
    if !has_git(&joined) {
        return Some("git isn't on PATH, the registry's PATH or in Git for Windows' install folder".into());
    }
    tt_git_win::env::set_path(&joined);
    Some("git wasn't on this process's PATH (started from an older environment?): added the registry's".into())
}

/// Elsewhere a program's `PATH` comes from the login shell or the desktop
/// session, and there's no registry to read.
#[cfg(not(windows))]
pub fn repair() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(name: &str) -> Option<String> {
        match name {
            "SystemRoot" => Some(r"C:\Windows".into()),
            "NVM_HOME" => Some(r"C:\nvm".into()),
            _ => None,
        }
    }

    #[test]
    fn expand_replaces_known_variables() {
        assert_eq!(
            expand(r"%SystemRoot%\system32;%NVM_HOME%", vars),
            r"C:\Windows\system32;C:\nvm"
        );
    }

    #[test]
    fn expand_keeps_unknown_variables_and_lone_percents() {
        assert_eq!(expand(r"%NOPE%\bin;50%", vars), r"%NOPE%\bin;50%");
        assert_eq!(expand(r"a%%b", vars), r"a%%b");
        assert_eq!(expand(r"%NOPE%;%SystemRoot%", vars), r"%NOPE%;C:\Windows");
    }

    #[test]
    fn merge_appends_only_missing_folders_in_order() {
        let merged = merge(
            vec![PathBuf::from(r"C:\Tools"), PathBuf::from(r"C:\Program Files\Git\cmd\")],
            [
                PathBuf::from(r"c:\program files\git\CMD"),
                PathBuf::from(""),
                PathBuf::from(r"C:\Go\bin"),
                PathBuf::from(r"C:\tools\"),
                PathBuf::from(r"C:\Go\bin"),
            ],
        );
        assert_eq!(
            merged,
            [r"C:\Tools", r"C:\Program Files\Git\cmd\", r"C:\Go\bin"].map(PathBuf::from)
        );
    }

    #[test]
    fn has_git_looks_in_each_folder() {
        let empty = tempfile::tempdir().unwrap();
        let with_git = tempfile::tempdir().unwrap();
        std::fs::write(with_git.path().join(GIT), "").unwrap();
        let without = std::env::join_paths([empty.path()]).unwrap();
        let with = std::env::join_paths([empty.path(), with_git.path()]).unwrap();
        assert!(!has_git(&without));
        assert!(has_git(&with));
    }
}
