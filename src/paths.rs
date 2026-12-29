use std::io::Write;
use std::path::{Component, Path, PathBuf, Prefix};

use anyhow::{Context, Result};

/// Where the database lives: an explicit `--db`, then `$MUISTIO_DB`, then
/// `~/.muistio/muistio.db`.
pub fn database_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Some(path) = std::env::var_os("MUISTIO_DB").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let home = std::env::home_dir().context("cannot find the home directory; pass --db")?;
    Ok(home.join(".muistio").join("muistio.db"))
}

/// The log beside the database this process opened last.
static LOG_BESIDE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Log beside this database from now on: `muistio.log` in its folder. For
/// the default store that is `~/.muistio/muistio.log`; a store elsewhere
/// (`--db`, a test, a copy) keeps its errors out of the default store's log.
pub fn log_beside(db: &Path) {
    // `--db copy.db` has an empty parent: that is the working directory,
    // not a reason to write to the default store's log.
    let dir = match db.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        Some(_) => Path::new("."),
        None => return,
    };
    if let Ok(mut beside) = LOG_BESIDE.lock() {
        *beside = Some(dir.join("muistio.log"));
    }
}

/// Where hooks log their internal errors: `$MUISTIO_LOG`, else beside the
/// database in use, else `~/.muistio/muistio.log` (a unit test build, with
/// no database file, logs to the temporary folder instead).
pub fn log_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("MUISTIO_LOG").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(path));
    }
    default_log_path()
}

fn default_log_path() -> Option<PathBuf> {
    if let Some(beside) = LOG_BESIDE.lock().ok().and_then(|b| b.clone()) {
        return Some(beside);
    }
    if cfg!(test) {
        return Some(std::env::temp_dir().join("muistio-unit-tests.log"));
    }
    std::env::home_dir().map(|h| h.join(".muistio").join("muistio.log"))
}

/// Stop child processes from inheriting this process's standard handles.
///
/// Windows hands a child every inheritable handle of its parent, whatever
/// the child's own standard handles are. A hook's standard handles are the
/// pipes its agent reads the answer from, and the agent waits until every
/// holder of them has exited: a child that outlives the hook (the panel, a
/// `git` still running when the hook gives up) would keep the agent waiting.
#[cfg(windows)]
pub fn std_handles_not_inheritable() {
    type Handle = *mut core::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> Handle;
        fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    // STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE.
    for which in [-10i32, -11, -12] {
        // SAFETY: plain Win32 calls on this process's own standard
        // handles; an invalid or missing handle makes them fail, which
        // is ignored.
        unsafe {
            let h = GetStdHandle(which as u32);
            if !h.is_null() && h as isize != -1 {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Unix children get only the descriptors a `Command` gives them.
#[cfg(not(windows))]
pub fn std_handles_not_inheritable() {}

/// Append one line to the log. Never fails: logging must not break a hook.
pub fn log_line(message: &str) {
    let Some(path) = log_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    append_line(&path, message);
}

fn append_line(path: &Path, message: &str) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        // One write for the whole line: formatting straight into the file
        // writes it piece by piece, and hooks that log at the same moment
        // then end up inside each other's lines.
        let one_line = message.replace(['\r', '\n'], " | ");
        let line = format!("{} {one_line}\n", utc_stamp(secs));
        let _ = f.write_all(line.as_bytes());
    }
}

/// `2026-12-19T08:30:05Z` for seconds since the Unix epoch (proleptic
/// Gregorian, UTC; Howard Hinnant's days-to-civil algorithm).
pub fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// `path` as the file system names it: the longest part of it that exists
/// is resolved (symlinks, Windows short names such as `RUNNER~1`,
/// junctions), the rest is kept as written. Applied once where a path comes
/// in from outside (a working directory, a hook's file path, an anchor
/// given to `remember`), so the same folder reached two ways is one
/// project and one file; `normalize_path` itself stays free of system calls.
pub fn physical(path: &Path) -> PathBuf {
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    for dir in path.ancestors() {
        if let Ok(real) = std::fs::canonicalize(dir) {
            let mut out = plain_prefix(real);
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match dir.file_name() {
            Some(name) => rest.push(name),
            None => break,
        }
    }
    path.to_path_buf()
}

/// A canonical Windows path without its `\\?\` prefix, as other paths are
/// written (`C:\x`, `\\server\share\x`); unchanged elsewhere.
fn plain_prefix(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    match s.strip_prefix(r"\\?\") {
        Some(disk) if disk.as_bytes().get(1) == Some(&b':') => PathBuf::from(disk),
        _ => path,
    }
}

/// Turn a path into the key Muistio stores and compares: absolute (relative
/// paths are joined to `cwd`), `.` and `..` resolved lexically, forward
/// slashes, and lowercased on Windows where the file system ignores case.
/// Symlinks are not resolved: that would cost a system call per anchor.
/// Paths from outside go through [`physical`] first.
pub fn normalize_path(path: &Path, cwd: &Path) -> String {
    let joined;
    let abs = if path.is_absolute() {
        path
    } else {
        joined = cwd.join(path);
        &joined
    };
    let mut prefix = String::new();
    let mut rooted = false;
    let mut parts: Vec<String> = Vec::new();
    for c in abs.components() {
        match c {
            Component::Prefix(p) => {
                prefix = match p.kind() {
                    Prefix::Disk(d) | Prefix::VerbatimDisk(d) => format!("{}:", d as char),
                    _ => p.as_os_str().to_string_lossy().replace('\\', "/"),
                }
            }
            Component::RootDir => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
        }
    }
    let mut out = prefix;
    if rooted {
        out.push('/');
    }
    out.push_str(&parts.join("/"));
    if cfg!(windows) {
        out = out.to_lowercase();
    }
    out
}

/// The project a directory belongs to: the nearest ancestor holding `.git`,
/// else the directory itself. Returned as a normalized path.
///
/// A linked worktree (`git worktree add`) belongs to its main repository:
/// it is the same project checked out a second time, so it shares that
/// project's memories. `MUISTIO_ISOLATE_WORKTREES=1` keeps each worktree a
/// project of its own. Submodules stay projects of their own either way.
pub fn detect_project(cwd: &Path) -> String {
    let isolate = std::env::var("MUISTIO_ISOLATE_WORKTREES").is_ok_and(|v| v == "1");
    for dir in cwd.ancestors() {
        if dir.join(".git").exists() {
            if !isolate && let Some(main) = main_worktree(dir) {
                return normalize_path(&main, cwd);
            }
            return normalize_path(dir, cwd);
        }
    }
    normalize_path(cwd, cwd)
}

/// For a linked worktree at `dir` (whose `.git` is a file pointing into
/// `<main>/.git/worktrees/<name>`), the main repository's root. `None` for
/// a main checkout, a submodule (its git dir has no `commondir`) or a bare
/// main repository.
pub fn main_worktree(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    let gitdir = dir.join(gitdir);
    let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    // Resolved by text, as `normalize_path` resolves the session's folder:
    // canonicalizing here would follow symlinks (macOS `/var` is
    // `/private/var`) and expand Windows short names (`RUNNER~1`), so the
    // same repository would get a different project id from a worktree
    // than from its main checkout.
    let common = lexical(&gitdir.join(common.trim()));
    if common.file_name()? != ".git" {
        return None;
    }
    let root = common.parent()?.to_path_buf();
    Some(root)
}

/// `path` with `.` and `..` resolved by text, without asking the file system.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The git repository root containing `path` (a file or directory), if any.
pub fn git_root(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|d| d.join(".git").exists())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_elsewhere_never_logs_into_the_default_store_log() {
        let real = std::env::home_dir().map(|h| h.join(".muistio"));
        // Unit tests: whatever store another test opened last.
        let path = default_log_path().unwrap();
        assert!(
            real.as_ref().is_none_or(|r| !path.starts_with(r)),
            "{path:?}"
        );
        // A database in another folder logs beside itself.
        let dir = tempfile::tempdir().unwrap();
        crate::store::Store::open(&dir.path().join("m.db")).unwrap();
        let path = default_log_path().unwrap();
        assert!(
            real.as_ref().is_none_or(|r| !path.starts_with(r)),
            "{path:?}"
        );
    }

    #[test]
    fn lines_logged_at_the_same_moment_stay_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.log");
        std::thread::scope(|s| {
            for n in 0..8 {
                let path = &path;
                s.spawn(move || {
                    for _ in 0..100 {
                        append_line(path, &format!("writer {n} says\nits piece"));
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 800);
        for line in text.lines() {
            let (stamp, rest) = line.split_once(' ').unwrap();
            assert!(stamp.len() == 20 && stamp.ends_with('Z'), "{line}");
            assert!(
                rest.starts_with("writer ") && rest.ends_with(" says | its piece"),
                "{line}"
            );
        }
    }

    #[test]
    fn log_stamps_are_readable_utc() {
        assert_eq!(utc_stamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_stamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_stamp(1_797_633_861), "2026-12-18T22:44:21Z");
    }

    #[test]
    fn normalize_resolves_relative_and_dots() {
        let cwd = Path::new(if cfg!(windows) {
            r"C:\Work\Repo"
        } else {
            "/work/repo"
        });
        let got = normalize_path(Path::new("src/../src/./lib.rs"), cwd);
        let want = if cfg!(windows) {
            "c:/work/repo/src/lib.rs"
        } else {
            "/work/repo/src/lib.rs"
        };
        assert_eq!(got, want);
    }

    #[cfg(windows)]
    #[test]
    fn normalize_folds_case_and_backslashes_on_windows() {
        let cwd = Path::new(r"C:\x");
        assert_eq!(
            normalize_path(Path::new(r"D:\Repo\SRC\Main.rs"), cwd),
            "d:/repo/src/main.rs"
        );
        assert_eq!(
            normalize_path(Path::new(r"\\?\D:\Repo\a.rs"), cwd),
            "d:/repo/a.rs"
        );
    }

    #[test]
    fn a_linked_worktree_is_its_main_repositorys_project_but_a_submodule_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("app");
        let wt_git = main.join(".git").join("worktrees").join("feature");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        let wt = dir.path().join("app-feature");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
        // A submodule: its git dir lives in the parent's .git/modules, no commondir.
        let sub_git = main.join(".git").join("modules").join("lib");
        std::fs::create_dir_all(&sub_git).unwrap();
        let sub = main.join("lib");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../.git/modules/lib\n").unwrap();

        // A worktree of a bare repository: there is no main checkout to join.
        let bare_wt_git = dir.path().join("repo.git").join("worktrees").join("w");
        std::fs::create_dir_all(&bare_wt_git).unwrap();
        std::fs::write(bare_wt_git.join("commondir"), "../..\n").unwrap();
        let bare_wt = dir.path().join("w");
        std::fs::create_dir_all(&bare_wt).unwrap();
        std::fs::write(
            bare_wt.join(".git"),
            format!("gitdir: {}\n", bare_wt_git.display()),
        )
        .unwrap();

        let src = wt.join("src");
        assert_eq!(detect_project(&src), normalize_path(&main, &src));
        assert_eq!(detect_project(&bare_wt), normalize_path(&bare_wt, &bare_wt));
        assert_eq!(detect_project(&sub), normalize_path(&sub, &sub));
        assert_eq!(detect_project(&main), normalize_path(&main, &main));
    }

    /// Reached through a symlink (as macOS reaches `/var` through
    /// `/private/var`), a worktree still names its main checkout by the
    /// path the session used, not the symlink's target.
    #[cfg(unix)]
    #[test]
    fn a_worktree_reached_through_a_symlink_keeps_the_path_it_was_given() {
        let real = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let link = links.path().join("via");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        let main = link.join("app");
        let wt_git = main.join(".git").join("worktrees").join("feature");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        let wt = link.join("app-feature");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
        assert_eq!(detect_project(&wt), normalize_path(&main, &wt));
    }

    #[test]
    fn detect_project_finds_the_git_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        let sub = dir.path().join("a").join("b");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(detect_project(&sub), normalize_path(dir.path(), &sub));
    }
}
