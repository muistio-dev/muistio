//! Checking anchors and moving memories between `active` and `suspect`.
//!
//! * `file_span`: stat the file first; if size and mtime are what they were
//!   when the fingerprint was last computed, the file is not read. Otherwise
//!   the anchored lines are normalized and fingerprinted again.
//! * `symbol`: the identifier must still occur in the file.
//! * `commit`: `git cat-file -e <sha>^{commit}` in the repository. Spawning
//!   git is slow on Windows, so hooks ([`Depth::Cheap`]) skip it; `muistio
//!   verify` ([`Depth::Full`]) runs it.
//! * `url`: never checked (no network in v1); it never affects status.
//!
//! A memory with any `changed` or `missing` anchor becomes `suspect`, with the
//! anchors' reasons; a suspect memory whose anchors all match again becomes
//! `active`. A check that fails for an outside reason (`error`, e.g. git is
//! not installed) changes nothing. Retired memories are not checked.
//!
//! Renamed files: when an anchored file is gone, `muistio verify` (only
//! [`Depth::Full`], never a hook) asks git once per repository for renames
//! (staged ones in `git status`, committed ones in the last
//! [`RENAME_HISTORY`] commits of `git log`). If the file was renamed and the
//! new path exists, the anchor moves there and is checked against it: the
//! memory stays active if the anchored lines or symbol are unchanged. A file
//! that is gone without a rename stays "file not found", which is the safe
//! answer.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::Result;

use crate::anchor::{
    contains_identifier, file_stat, fingerprint, git, normalized_span, trusted_mtime,
};
use crate::model::{Anchor, AnchorKind, AnchorState, Status};
use crate::paths::{git_root, normalize_path};
use crate::store::Store;

/// How many commits back `verify` looks for renames.
pub const RENAME_HISTORY: usize = 500;

/// Renames git knows about in `repo`, as (old, new) normalized paths: staged
/// renames first, then committed ones, newest first. Empty if git is
/// missing or `repo` is not a repository.
pub fn git_renames(repo: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut add = |old: &str, new: &str| {
        // Quoted paths (unusual characters) are skipped rather than parsed.
        if !old.starts_with('"') && !new.starts_with('"') {
            out.push((
                normalize_path(Path::new(old), repo),
                normalize_path(Path::new(new), repo),
            ));
        }
    };
    if let Ok(Some(status)) = git(
        repo,
        &["status", "--porcelain=v1", "-M", "--untracked-files=no"],
    ) {
        for line in status.lines() {
            if line.starts_with('R')
                && let Some((old, new)) = line.get(3..).and_then(|rest| rest.split_once(" -> "))
            {
                add(old, new);
            }
        }
    }
    let n = format!("-n{RENAME_HISTORY}");
    if let Ok(Some(log)) = git(
        repo,
        &[
            "log",
            "-M",
            "--diff-filter=R",
            "--name-status",
            "--format=",
            &n,
        ],
    ) {
        for line in log.lines() {
            let mut parts = line.split('\t');
            if let (Some(code), Some(old), Some(new)) = (parts.next(), parts.next(), parts.next())
                && code.starts_with('R')
            {
                add(old, new);
            }
        }
    }
    out
}

/// Where a missing file went, following a chain of renames to a path that
/// exists. `renames` is newest first.
pub fn follow_rename(path: &str, renames: &[(String, String)]) -> Option<String> {
    let mut current = path.to_string();
    // Oldest first, so a -> b (old commit) then b -> c (newer) ends at c.
    for (old, new) in renames.iter().rev() {
        if *old == current {
            current = new.clone();
        }
    }
    (current != path && Path::new(&current).exists()).then_some(current)
}

/// How much work a check may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    /// Only stat/read files. Used by hooks, which must stay fast.
    Cheap,
    /// Also run git for commit anchors.
    Full,
}

/// The outcome of checking one anchor.
#[derive(Clone, Debug, PartialEq)]
pub struct AnchorCheck {
    pub state: AnchorState,
    pub reason: Option<String>,
    pub file_size: Option<i64>,
    pub file_mtime: Option<i64>,
    /// The source matched the fingerprint (moves `verified_at`).
    pub matched: bool,
}

impl AnchorCheck {
    fn new(state: AnchorState, reason: Option<String>) -> Self {
        Self {
            state,
            reason,
            file_size: None,
            file_mtime: None,
            matched: state == AnchorState::Ok,
        }
    }
}

fn span_label(a: &Anchor) -> String {
    match (a.line_start, a.line_end) {
        (Some(s), Some(e)) if s == e => format!("line {s}"),
        (Some(s), Some(e)) => format!("lines {s}-{e}"),
        _ => "content".to_string(),
    }
}

fn check_file(a: &Anchor, path: &str) -> Option<AnchorCheck> {
    let (size, mtime) = match file_stat(Path::new(path)) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Some(AnchorCheck::new(
                AnchorState::Missing,
                Some(format!("file not found: {path}")),
            ));
        }
        Err(e) => {
            return Some(AnchorCheck::new(
                AnchorState::Error,
                Some(format!("cannot stat {path}: {e}")),
            ));
        }
    };
    // Cheap path: the stored state was computed against exactly this file.
    let same_stat = a.file_size == Some(size) && a.file_mtime == Some(mtime);
    if same_stat && matches!(a.state, AnchorState::Ok | AnchorState::Changed) {
        return None;
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            return Some(AnchorCheck::new(
                AnchorState::Error,
                Some(format!("cannot read {path}: {e}")),
            ));
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut check = match a.kind {
        AnchorKind::Symbol => {
            if contains_identifier(&text, &a.fingerprint) {
                AnchorCheck::new(AnchorState::Ok, None)
            } else {
                AnchorCheck::new(
                    AnchorState::Missing,
                    Some(format!("symbol {} no longer in {path}", a.fingerprint)),
                )
            }
        }
        _ => match normalized_span(&text, a.line_start, a.line_end) {
            Ok(span) if fingerprint(&span) == a.fingerprint => {
                AnchorCheck::new(AnchorState::Ok, None)
            }
            Ok(_) => AnchorCheck::new(
                AnchorState::Changed,
                Some(format!("{} of {path} changed", span_label(a))),
            ),
            Err(count) => AnchorCheck::new(
                AnchorState::Changed,
                Some(format!(
                    "{path} now has {count} lines; {} are gone",
                    span_label(a)
                )),
            ),
        },
    };
    check.file_size = Some(size);
    check.file_mtime = trusted_mtime(mtime);
    Some(check)
}

fn check_commit(a: &Anchor, depth: Depth) -> Option<AnchorCheck> {
    if depth == Depth::Cheap {
        return None;
    }
    let Some(repo) = a.path.as_deref() else {
        return Some(AnchorCheck::new(
            AnchorState::Error,
            Some("commit anchor without repository".into()),
        ));
    };
    if !Path::new(repo).join(".git").exists() {
        return Some(AnchorCheck::new(
            AnchorState::Missing,
            Some(format!("repository not found: {repo}")),
        ));
    }
    let rev = format!("{}^{{commit}}", a.fingerprint);
    Some(match git(Path::new(repo), &["cat-file", "-e", &rev]) {
        Ok(Some(_)) => AnchorCheck::new(AnchorState::Ok, None),
        Ok(None) => AnchorCheck::new(
            AnchorState::Missing,
            Some(format!(
                "commit {} no longer in {repo}",
                &a.fingerprint[..a.fingerprint.len().min(12)]
            )),
        ),
        Err(e) => AnchorCheck::new(AnchorState::Error, Some(format!("cannot run git: {e}"))),
    })
}

/// Check one anchor. `None` means nothing to record: the anchor was not
/// re-examined (URL, commit in cheap mode, or file unchanged since last time).
pub fn check_anchor(a: &Anchor, depth: Depth) -> Option<AnchorCheck> {
    match a.kind {
        AnchorKind::Url => None,
        AnchorKind::Commit => check_commit(a, depth),
        AnchorKind::FileSpan | AnchorKind::Symbol => match a.path.as_deref() {
            Some(path) => check_file(a, path),
            None => Some(AnchorCheck::new(
                AnchorState::Error,
                Some("anchor without a path".into()),
            )),
        },
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VerifyReport {
    pub memories_checked: usize,
    pub anchors_checked: usize,
    /// Memories that became suspect, with the reason.
    pub now_suspect: Vec<(i64, String)>,
    /// Memories that were suspect and match their sources again.
    pub now_active: Vec<i64>,
    /// Anchors that could not be checked, with the reason.
    pub errors: Vec<(i64, String)>,
    /// Anchors that followed a renamed file: (memory id, old path, new path).
    pub renamed: Vec<(i64, String, String)>,
}

/// Check the anchors of these memories and update their status.
pub fn verify_memories(store: &Store, ids: &[i64], depth: Depth) -> Result<VerifyReport> {
    let mut report = VerifyReport::default();
    // Most memories have no anchors: load only those that do.
    let anchored: Vec<i64> = store.anchors_for(ids)?.into_keys().collect();
    if anchored.is_empty() {
        return Ok(report);
    }
    // Check every anchor first, without the write lock (hashing files and
    // reading git history take time, and hooks of other sessions wait on
    // the lock); then write all the results in one short transaction.
    let mut writes: Vec<Write> = Vec::new();
    let mut renames: HashMap<std::path::PathBuf, Vec<(String, String)>> = HashMap::new();
    for m in store.get_many(&anchored)? {
        if m.status == Status::Retired || m.anchors.is_empty() {
            continue;
        }
        report.memories_checked += 1;
        let mut broken: Vec<String> = Vec::new();
        for a in &m.anchors {
            let mut check = check_anchor(a, depth);
            if depth == Depth::Full
                && let Some(c) = &check
                && c.state == AnchorState::Missing
                && matches!(a.kind, AnchorKind::FileSpan | AnchorKind::Symbol)
                && let Some(old) = a.path.as_deref()
                && !Path::new(old).exists()
                && let Some(repo) = git_root(Path::new(old))
            {
                let known = renames
                    .entry(repo.clone())
                    .or_insert_with(|| git_renames(&repo));
                if let Some(new) = follow_rename(old, known) {
                    let target = a.target.replacen(old, &new, 1);
                    writes.push(Write::Move(a.id, new.clone(), target.clone()));
                    let moved = Anchor {
                        path: Some(new.clone()),
                        target,
                        file_size: None,
                        file_mtime: None,
                        ..a.clone()
                    };
                    check = check_anchor(&moved, depth);
                    report.renamed.push((m.id, old.to_string(), new));
                }
            }
            let (state, reason) = match check {
                Some(c) => {
                    report.anchors_checked += 1;
                    writes.push(Write::Check(a.id, c.clone()));
                    (c.state, c.reason)
                }
                None => (a.state, a.reason.clone()),
            };
            if state.is_broken() {
                broken.push(reason.unwrap_or_else(|| format!("{} {}", a.kind, state)));
            } else if state == AnchorState::Error {
                report
                    .errors
                    .push((m.id, reason.unwrap_or_else(|| "check failed".into())));
            }
        }
        if !broken.is_empty() {
            let reason = broken.join("; ");
            if m.status != Status::Suspect || m.status_reason.as_deref() != Some(&reason) {
                writes.push(Write::Status(m.id, Status::Suspect, Some(reason.clone())));
            }
            if m.status != Status::Suspect {
                report.now_suspect.push((m.id, reason));
            }
        } else if m.status == Status::Suspect {
            writes.push(Write::Status(m.id, Status::Active, None));
            report.now_active.push(m.id);
        }
    }
    if !writes.is_empty() {
        let tx = store.write_tx()?;
        for w in writes {
            match w {
                Write::Move(id, path, target) => store.move_anchor(id, &path, &target)?,
                Write::Check(id, c) => store.record_anchor_check(
                    id,
                    c.state,
                    c.reason.as_deref(),
                    c.file_size,
                    c.file_mtime,
                    c.matched,
                )?,
                Write::Status(id, status, reason) => {
                    store.set_status(id, status, reason.as_deref())?
                }
            }
        }
        tx.commit()?;
    }
    Ok(report)
}

/// A result of `verify_memories` to store.
enum Write {
    Move(i64, String, String),
    Check(i64, AnchorCheck),
    Status(i64, Status, Option<String>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anchor::resolve;
    use crate::gate::{Approval, write};
    use crate::model::{Kind, NewMemory};
    use std::fs;

    fn remember(store: &Store, anchors: &[&str], cwd: &Path) -> i64 {
        let new = NewMemory {
            kind: Kind::Fact,
            title: "t".into(),
            body: "b".into(),
            project: None,
            anchors: anchors.iter().map(|s| resolve(s, cwd).unwrap()).collect(),
            source_key: None,
            aliases: Vec::new(),
        };
        write(store, &new, Approval::Explicit).unwrap().id()
    }

    fn status(store: &Store, id: i64) -> (Status, Option<String>) {
        let m = store.get(id).unwrap().unwrap();
        (m.status, m.status_reason)
    }

    const SRC: &str = "fn a() {}\nconst RATE: u32 = 1350;\nconst LOW: u32 = 1000;\nfn b() {}\n";

    #[test]
    fn editing_the_anchored_lines_makes_the_memory_suspect_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rates.rs");
        fs::write(&file, SRC).unwrap();
        let store = Store::open_in_memory().unwrap();
        let id = remember(&store, &["rates.rs:2-3"], dir.path());

        let r = verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert!(r.now_suspect.is_empty());
        assert_eq!(status(&store, id).0, Status::Active);

        fs::write(&file, SRC.replace("1350", "1400")).unwrap();
        let r = verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert_eq!(r.now_suspect.len(), 1);
        let (s, reason) = status(&store, id);
        assert_eq!(s, Status::Suspect);
        assert!(reason.unwrap().contains("lines 2-3"));

        // Checking again changes nothing and reports nothing new.
        let r = verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert!(r.now_suspect.is_empty() && r.now_active.is_empty());
        assert_eq!(status(&store, id).0, Status::Suspect);

        fs::write(&file, SRC).unwrap();
        let r = verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert_eq!(r.now_active, vec![id]);
        assert_eq!(status(&store, id), (Status::Active, None));
    }

    #[test]
    fn line_endings_trailing_space_and_edits_elsewhere_are_not_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rates.rs");
        fs::write(&file, SRC).unwrap();
        let store = Store::open_in_memory().unwrap();
        let id = remember(&store, &["rates.rs:2-3"], dir.path());
        fs::write(&file, SRC.replace('\n', "  \r\n")).unwrap();
        verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert_eq!(status(&store, id).0, Status::Active);
        fs::write(&file, SRC.replace("fn b() {}", "fn b() { todo!() }")).unwrap();
        verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert_eq!(status(&store, id).0, Status::Active);
    }

    #[test]
    fn deleted_and_truncated_files_are_suspect_with_reason() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rates.rs");
        fs::write(&file, SRC).unwrap();
        let store = Store::open_in_memory().unwrap();
        let id = remember(&store, &["rates.rs:2-3"], dir.path());

        fs::write(&file, "fn a() {}\n").unwrap();
        verify_memories(&store, &[id], Depth::Cheap).unwrap();
        let (s, reason) = status(&store, id);
        assert_eq!(s, Status::Suspect);
        assert!(reason.unwrap().contains("now has 1 lines"));

        fs::remove_file(&file).unwrap();
        verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert!(status(&store, id).1.unwrap().contains("file not found"));
        let m = store.get(id).unwrap().unwrap();
        assert_eq!(m.anchors[0].state, AnchorState::Missing);
        assert!(m.anchors[0].checked_at.is_some());
    }

    fn set_mtime(file: &Path, t: std::time::SystemTime) {
        fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[test]
    fn old_unchanged_size_and_mtime_skip_reading_the_file() {
        // Documents the trade-off of the cheap path: an edit that keeps both
        // size and an old (trusted) mtime identical is not seen.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rates.rs");
        fs::write(&file, SRC).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        set_mtime(&file, old);
        let store = Store::open_in_memory().unwrap();
        let id = remember(&store, &["rates.rs:2-3"], dir.path());
        fs::write(&file, SRC.replace("1350", "1400")).unwrap();
        set_mtime(&file, old);
        let r = verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert_eq!(r.anchors_checked, 0);
        assert_eq!(status(&store, id).0, Status::Active);
    }

    #[test]
    fn same_size_edit_within_one_clock_tick_is_still_caught() {
        // Racy case: content changes, size and (fresh) mtime stay identical.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rates.rs");
        fs::write(&file, SRC).unwrap();
        // An mtime a minute ahead stays "fresh" (inside the racy window) for
        // the whole test however slow the machine is; the file's real mtime
        // would leave the 2 s window on a busy one and be trusted.
        let fresh = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        set_mtime(&file, fresh);
        let store = Store::open_in_memory().unwrap();
        let id = remember(&store, &["rates.rs:2-3"], dir.path());
        fs::write(&file, SRC.replace("1350", "1400")).unwrap();
        set_mtime(&file, fresh);
        verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert_eq!(status(&store, id).0, Status::Suspect);
        fs::write(&file, SRC).unwrap();
        set_mtime(&file, fresh);
        verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert_eq!(status(&store, id).0, Status::Active);
    }

    #[test]
    fn symbol_anchor_follows_the_identifier() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lib.rs");
        fs::write(&file, "pub fn load_config() {}\n").unwrap();
        let store = Store::open_in_memory().unwrap();
        let id = remember(&store, &["symbol:load_config@lib.rs"], dir.path());
        fs::write(&file, "// moved on\npub fn load_config() {}\n").unwrap();
        verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert_eq!(status(&store, id).0, Status::Active);
        fs::write(&file, "pub fn read_config() {}\n").unwrap();
        verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert_eq!(status(&store, id).0, Status::Suspect);
    }

    #[test]
    fn url_anchors_never_change_status() {
        let store = Store::open_in_memory().unwrap();
        let id = remember(&store, &["https://example.com"], Path::new("."));
        let r = verify_memories(&store, &[id], Depth::Full).unwrap();
        assert_eq!(r.anchors_checked, 0);
        assert_eq!(status(&store, id).0, Status::Active);
    }

    fn git_available() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok()
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    #[test]
    fn commit_anchor_is_checked_only_in_full_mode() {
        if !git_available() {
            eprintln!("git not installed; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"]);
        fs::write(dir.path().join("a.txt"), "x").unwrap();
        run_git(dir.path(), &["add", "a.txt"]);
        run_git(dir.path(), &["commit", "-q", "-m", "first"]);
        let head = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["rev-parse", "--short", "HEAD"])
            .output()
            .unwrap();
        let sha = String::from_utf8(head.stdout).unwrap().trim().to_string();
        let store = Store::open_in_memory().unwrap();
        let id = remember(&store, &[&format!("commit:{sha}")], dir.path());
        assert_eq!(
            store.get(id).unwrap().unwrap().anchors[0].fingerprint.len(),
            40,
            "short sha is stored in full"
        );

        let r = verify_memories(&store, &[id], Depth::Full).unwrap();
        assert_eq!(r.anchors_checked, 1);
        assert_eq!(status(&store, id).0, Status::Active);

        // Rename rather than delete: git marks objects read-only on Windows.
        fs::rename(dir.path().join(".git"), dir.path().join("gone")).unwrap();
        let r = verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert_eq!(r.anchors_checked, 0, "hooks never spawn git");
        verify_memories(&store, &[id], Depth::Full).unwrap();
        let (s, reason) = status(&store, id);
        assert_eq!(s, Status::Suspect);
        assert!(reason.unwrap().contains("repository not found"));
    }

    #[test]
    fn follow_rename_walks_chains_oldest_first() {
        let here = std::env::current_dir().unwrap();
        let exists = normalize_path(Path::new("Cargo.toml"), &here);
        let gone = |n: &str| normalize_path(Path::new(n), &here);
        // Newest first: b -> Cargo.toml happened after a -> b.
        let renames = vec![
            (gone("b.toml"), exists.clone()),
            (gone("a.toml"), gone("b.toml")),
        ];
        assert_eq!(
            follow_rename(&gone("a.toml"), &renames),
            Some(exists.clone())
        );
        assert_eq!(follow_rename(&gone("b.toml"), &renames), Some(exists));
        assert_eq!(follow_rename(&gone("x.toml"), &renames), None);
        // A chain that ends at a missing file is not followed.
        let dead = vec![(gone("a.toml"), gone("nowhere.toml"))];
        assert_eq!(follow_rename(&gone("a.toml"), &dead), None);
    }

    #[test]
    fn verify_follows_git_renames_and_hooks_do_not() {
        if !git_available() {
            eprintln!("git not installed; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // Resolved as the CLI resolves its working directory.
        let root = &crate::paths::physical(dir.path());
        run_git(root, &["init", "-q"]);
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/rates.rs"), SRC).unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "first"]);
        let store = Store::open_in_memory().unwrap();
        let id = remember(
            &store,
            &["src/rates.rs:2-3", "symbol:RATE@src/rates.rs"],
            root,
        );

        // A staged rename (git mv): hooks see a missing file and stop there.
        run_git(root, &["mv", "src/rates.rs", "src/vat.rs"]);
        let r = verify_memories(&store, &[id], Depth::Cheap).unwrap();
        assert!(r.renamed.is_empty(), "hooks never ask git");
        assert_eq!(status(&store, id).0, Status::Suspect);
        // verify follows it, and the unchanged lines make it active again.
        let r = verify_memories(&store, &[id], Depth::Full).unwrap();
        assert_eq!(r.renamed.len(), 2, "both anchors moved");
        assert_eq!(status(&store, id), (Status::Active, None));
        let m = store.get(id).unwrap().unwrap();
        let vat = normalize_path(Path::new("src/vat.rs"), root);
        assert!(
            m.anchors
                .iter()
                .all(|a| a.path.as_deref() == Some(vat.as_str()))
        );
        assert!(
            m.anchors.iter().all(|a| a.target.contains(&vat)),
            "{:?}",
            m.anchors
        );

        // Committed renames, two in a row, with an edit to the anchored lines.
        run_git(root, &["commit", "-q", "-m", "rename"]);
        run_git(root, &["mv", "src/vat.rs", "src/tax.rs"]);
        run_git(root, &["commit", "-q", "-m", "again"]);
        run_git(root, &["mv", "src/tax.rs", "src/taxes.rs"]);
        run_git(root, &["commit", "-q", "-m", "and again"]);
        fs::write(root.join("src/taxes.rs"), SRC.replace("1350", "1400")).unwrap();
        let r = verify_memories(&store, &[id], Depth::Full).unwrap();
        assert_eq!(r.renamed.len(), 2);
        let (s, reason) = status(&store, id);
        assert_eq!(s, Status::Suspect, "followed, then found the lines changed");
        assert!(reason.unwrap().contains("taxes.rs changed"));
    }

    #[test]
    fn retired_memories_are_not_checked() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "x\n").unwrap();
        let store = Store::open_in_memory().unwrap();
        let id = remember(&store, &["a.rs:1"], dir.path());
        store.retire(id, None).unwrap();
        fs::remove_file(dir.path().join("a.rs")).unwrap();
        let r = verify_memories(&store, &[id], Depth::Full).unwrap();
        assert_eq!(r.memories_checked, 0);
        assert_eq!(status(&store, id).0, Status::Retired);
    }
}
