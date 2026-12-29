//! The work log: which files each session edited and which commits touched
//! them. No model reads the session; the record is what the hooks saw.
//!
//! * `PreToolUse` on a file-writing tool (Edit, Write, MultiEdit,
//!   NotebookEdit) records the file for the session ([`record_edit`]).
//! * `Stop` looks up, in each repository the session edited, the commits
//!   since the session's first edit that touched those files
//!   ([`refresh_commits`]). Commits of other sessions in the same tree that
//!   touched other files are not attributed to this one.
//! * Reading: `muistio worklog`, the MCP `worklog` tool, and one line at
//!   session start about the last session in this project
//!   ([`last_session_line`]).
//!
//! It is a log, not memory: nothing here is searched or injected as a
//! memory, so it cannot crowd out what the owner chose to keep. Commit
//! subjects pass through [`crate::redact::scrub`].

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use crate::anchor::git;
use crate::inject::clip;
use crate::paths::{detect_project, normalize_path};
use crate::store::Store;

/// Tools whose file argument is written, not only read.
pub const WRITE_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// Most commits recorded per repository per refresh.
const MAX_COMMITS: usize = 20;

/// Record that `session` is about to write `raw` (the path as the tool got
/// it, relative to `cwd`, the session's working directory). The normalized
/// path is the key; the path as written, with `/` separators, is shown.
pub fn record_edit(store: &Store, session: &str, cwd: &Path, raw: &str, tool: &str) -> Result<()> {
    // Key, shown path and project all come from the one resolved path, so
    // `relative` can strip the project from what is shown.
    let cwd = &crate::paths::physical(cwd);
    let full = crate::paths::physical(&cwd.join(raw));
    let path = normalize_path(&full, cwd);
    let shown = full
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/");
    let file_project = detect_project(Path::new(&path).parent().unwrap_or(Path::new(&path)));
    store.connection().execute(
        "INSERT INTO work_file (session_id, session_project, project, path, shown, tool) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT (session_id, path) DO UPDATE SET edits = edits + 1, tool = excluded.tool, \
         shown = excluded.shown, last_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        params![
            session,
            detect_project(cwd),
            file_project,
            path,
            shown,
            tool
        ],
    )?;
    Ok(())
}

/// How long the `Stop` hook looks for commits. What it did not get to is
/// looked up after a later turn.
pub const REFRESH_BUDGET: Duration = Duration::from_millis(1500);

/// Most git processes at a time.
const GIT_WORKERS: usize = 8;

/// Find the commits that touched this session's files since its first
/// edit, in every repository it edited, within `budget`. Does nothing
/// unless files were edited since the last complete refresh. Returns how
/// many commits are new.
///
/// A session that works through subagents can edit files in dozens of
/// worktrees, and git takes a tenth of a second or more to start on
/// Windows. So a repository whose `HEAD` has not moved since it was last
/// looked at is not asked again, the rest are asked side by side, and each
/// is recorded as it answers: a refresh cut short goes on where it stopped
/// instead of starting over after every turn.
pub fn refresh_commits(store: &Store, session: &str, budget: Duration) -> Result<usize> {
    let started = Instant::now();
    let conn = store.connection();
    let due: Option<String> = conn
        .query_row(
            "SELECT min(f.first_at) FROM work_file f WHERE f.session_id = ?1 \
             AND f.last_at > coalesce((SELECT refreshed_at FROM work_session WHERE session_id = ?1), '')",
            [session],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if due.is_none() {
        return Ok(0);
    }
    // Stamped with the time before looking: what happens meanwhile is new.
    let now: String = conn.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')", [], |r| {
        r.get(0)
    })?;
    let since: String = conn.query_row(
        "SELECT min(first_at) FROM work_file WHERE session_id = ?1",
        [session],
        |r| r.get(0),
    )?;
    let mut stmt =
        conn.prepare("SELECT path FROM work_file WHERE session_id = ?1 ORDER BY last_at DESC")?;
    let paths: Vec<String> = stmt
        .query_map([session], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    // Group files by repository, as pathspecs relative to its root. The
    // repositories edited last come first.
    let mut roots = Roots::default();
    let mut repos: Vec<(String, Vec<String>)> = Vec::new();
    let mut place: HashMap<String, usize> = HashMap::new();
    for p in &paths {
        let Some(root) = roots.of(Path::new(p)) else {
            continue;
        };
        let root = normalize_path(&root, &root);
        if let Some(rel) = p.strip_prefix(&format!("{root}/")) {
            let at = *place.entry(root.clone()).or_insert_with(|| {
                repos.push((root, Vec::new()));
                repos.len() - 1
            });
            repos[at].1.push(format!(":(icase){rel}"));
        }
    }
    let mut waiting = VecDeque::new();
    for (root, specs) in repos {
        let looked: Option<f64> = conn
            .query_row(
                "SELECT (julianday(refreshed_at) - 2440587.5) * 86400.0 FROM work_session \
                 WHERE session_id = ?1",
                [repo_key(session, &root)],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(looked) = looked
            && head_moved_at(Path::new(&root)).is_some_and(|moved| moved + 2.0 < looked)
        {
            continue;
        }
        let mut args: Vec<String> = vec![
            "log".into(),
            format!("--since={since}"),
            "--format=%h%x09%s".into(),
            format!("-n{MAX_COMMITS}"),
            "--".into(),
        ];
        args.extend(specs.into_iter().take(200));
        waiting.push_back((root, args));
    }
    let asked = waiting.len();
    let answers = ask_git(waiting, started, budget);
    let mut added = 0;
    let mut answered = 0;
    while answered < asked {
        let Ok((root, out)) = answers.recv_timeout(budget.saturating_sub(started.elapsed())) else {
            break;
        };
        let tx = store.write_tx()?;
        for line in out.lines() {
            let Some((sha, subject)) = line.split_once('\t') else {
                continue;
            };
            added += tx.execute(
                "INSERT OR IGNORE INTO work_commit (session_id, repo, sha, subject) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![session, root, sha, crate::redact::scrub(subject).text],
            )?;
        }
        stamp(&tx, &repo_key(session, &root), &now)?;
        tx.commit()?;
        answered += 1;
    }
    if answered == asked {
        stamp(conn, session, &now)?;
    }
    Ok(added)
}

/// The key a repository of a session has in `work_session`, beside the
/// session's own row.
fn repo_key(session: &str, root: &str) -> String {
    format!("{session}\t{root}")
}

fn stamp(conn: &rusqlite::Connection, key: &str, at: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO work_session (session_id, refreshed_at) VALUES (?1, ?2) \
         ON CONFLICT (session_id) DO UPDATE SET refreshed_at = excluded.refreshed_at",
        [key, at],
    )?;
    Ok(())
}

/// Run git for each repository, a few at a time, and send what it said
/// (nothing, when it failed). The threads are not waited for: one that is
/// still running when the time is up ends with the process.
fn ask_git(
    waiting: VecDeque<(String, Vec<String>)>,
    started: Instant,
    budget: Duration,
) -> mpsc::Receiver<(String, String)> {
    let (tx, rx) = mpsc::channel();
    let workers = GIT_WORKERS.min(waiting.len());
    let waiting = Arc::new(Mutex::new(waiting));
    for _ in 0..workers {
        let (tx, waiting) = (tx.clone(), waiting.clone());
        std::thread::spawn(move || {
            while started.elapsed() < budget {
                let Some((root, args)) = waiting.lock().ok().and_then(|mut w| w.pop_front()) else {
                    return;
                };
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let out = git(Path::new(&root), &refs).ok().flatten();
                if tx.send((root, out.unwrap_or_default())).is_err() {
                    return;
                }
            }
        });
    }
    rx
}

/// Repository roots by folder, each folder looked at once.
#[derive(Default)]
struct Roots(HashMap<PathBuf, Option<PathBuf>>);

impl Roots {
    fn of(&mut self, file: &Path) -> Option<PathBuf> {
        let mut passed = Vec::new();
        let mut found = None;
        for dir in file.ancestors() {
            if let Some(known) = self.0.get(dir) {
                found = known.clone();
                break;
            }
            passed.push(dir.to_path_buf());
            if dir.join(".git").exists() {
                found = Some(dir.to_path_buf());
                break;
            }
        }
        for dir in passed {
            self.0.insert(dir, found.clone());
        }
        found
    }
}

/// When the repository's `HEAD` last moved (a commit, a checkout, a reset),
/// in seconds since 1970, from its reflog. `None` when it keeps none.
fn head_moved_at(root: &Path) -> Option<f64> {
    let dot = root.join(".git");
    let dir = if dot.is_dir() {
        dot
    } else {
        // A linked worktree: `.git` is a file that names its folder.
        let text = std::fs::read_to_string(&dot).ok()?;
        root.join(text.strip_prefix("gitdir:")?.trim())
    };
    let moved = std::fs::metadata(dir.join("logs").join("HEAD"))
        .and_then(|m| m.modified())
        .ok()?;
    let since_epoch = moved.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since_epoch.as_secs_f64())
}

/// One session's work.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionWork {
    pub session_id: String,
    pub started_at: String,
    pub ended_at: String,
    /// (project, path relative to it) by most edits first.
    pub files: Vec<(String, String)>,
    /// (sha, subject), newest first.
    pub commits: Vec<(String, String)>,
}

/// `shown` relative to `project` (a normalized path, lowercase on
/// Windows), keeping `shown`'s own case.
fn relative(project: &str, shown: &str) -> String {
    let prefix = format!("{project}/");
    match shown.get(..prefix.len()) {
        Some(head) if head.eq_ignore_ascii_case(&prefix) => shown[prefix.len()..].to_string(),
        _ => shown.to_string(),
    }
}

/// Sessions with edits in `project` (by the files' repository or the
/// session's working directory; `None`: every project) within `days`,
/// newest first, optionally only those whose files or commits contain
/// `query` (case-insensitive).
pub fn sessions(
    store: &Store,
    project: Option<&str>,
    days: f64,
    query: Option<&str>,
    limit: usize,
) -> Result<Vec<SessionWork>> {
    let conn = store.connection();
    let mut stmt = conn.prepare(
        "SELECT session_id, min(first_at), max(last_at) FROM work_file \
         WHERE (?1 IS NULL OR project = ?1 OR session_project = ?1) \
         AND julianday(last_at) >= julianday('now') - ?2 \
         GROUP BY session_id ORDER BY max(last_at) DESC",
    )?;
    let heads: Vec<(String, String, String)> = stmt
        .query_map(params![project, days], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let needle = query
        .map(str::to_lowercase)
        .filter(|q| !q.trim().is_empty());
    let mut out = Vec::new();
    for (session_id, started_at, ended_at) in heads {
        let mut f = conn.prepare_cached(
            "SELECT project, shown FROM work_file WHERE session_id = ?1 \
             ORDER BY edits DESC, last_at DESC",
        )?;
        let files: Vec<(String, String)> = f
            .query_map([&session_id], |r| {
                let (p, path): (String, String) = (r.get(0)?, r.get(1)?);
                Ok((p.clone(), relative(&p, &path)))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut c = conn.prepare_cached(
            "SELECT sha, subject FROM work_commit WHERE session_id = ?1 ORDER BY rowid DESC",
        )?;
        let commits: Vec<(String, String)> = c
            .query_map([&session_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if let Some(q) = &needle {
            let hit = files
                .iter()
                .any(|(_, p)| p.to_lowercase().contains(q.as_str()))
                || commits.iter().any(|(s, m)| {
                    s.starts_with(q.as_str()) || m.to_lowercase().contains(q.as_str())
                });
            if !hit {
                continue;
            }
        }
        out.push(SessionWork {
            session_id,
            started_at,
            ended_at,
            files,
            commits,
        });
        if out.len() == limit {
            break;
        }
    }
    Ok(out)
}

/// How long session start reads the work log. The line about earlier
/// sessions is an extra; the memories that follow it are not.
pub const SESSIONS_BUDGET: Duration = Duration::from_millis(500);

/// [`sessions`] in `project`, given up when it takes longer than `budget`
/// (a machine short of memory or disk).
pub fn sessions_within(
    store: &Store,
    project: &str,
    days: f64,
    limit: usize,
    budget: Duration,
) -> Result<Vec<SessionWork>> {
    let started = Instant::now();
    let conn = store.connection();
    conn.progress_handler(500, Some(move || started.elapsed() > budget))?;
    let found = sessions(store, Some(project), days, None, limit);
    conn.progress_handler(0, None::<fn() -> bool>)?;
    found
}

/// `2026-12-17T23:30:12.000Z` as `2026-12-17 23:30` (UTC): ISO 8601 order,
/// which reads the same in every language.
pub fn short_time(iso: &str) -> String {
    match (
        iso.get(0..4),
        iso.get(5..7),
        iso.get(8..10),
        iso.get(11..16),
    ) {
        (Some(y), Some(m), Some(d), Some(t)) => format!("{y}-{m}-{d} {t}"),
        _ => iso.to_string(),
    }
}

/// One compact line about a session: files and commits.
pub fn render(w: &SessionWork, max_files: usize, max_commits: usize) -> String {
    let names: Vec<&str> = w
        .files
        .iter()
        .take(max_files)
        .map(|(_, p)| p.as_str())
        .collect();
    let mut line = format!(
        "{} UTC: edited {}",
        short_time(&w.ended_at),
        names.join(", ")
    );
    if w.files.len() > max_files {
        line.push_str(&format!(" (+{} more)", w.files.len() - max_files));
    }
    if !w.commits.is_empty() {
        let commits: Vec<String> = w
            .commits
            .iter()
            .take(max_commits)
            .map(|(sha, s)| format!("{sha} {}", clip(s, 60)))
            .collect();
        line.push_str(&format!("; commits: {}", commits.join("; ")));
        if w.commits.len() > max_commits {
            line.push_str(&format!(" (+{} more)", w.commits.len() - max_commits));
        }
    }
    line
}

/// The last other session with edits in this project within `days`.
pub fn last_session(
    store: &Store,
    project: &str,
    current: &str,
    days: f64,
) -> Result<Option<SessionWork>> {
    let recent = sessions(store, Some(project), days, None, 2)?;
    Ok(recent.into_iter().find(|w| w.session_id != current))
}

/// The session-start line about `w` for the model.
pub fn session_line(w: &SessionWork) -> String {
    format!(
        "Last session with edits here, {} (`muistio worklog` for more)",
        render(w, 6, 3)
    )
}

/// The session-start line about the last other session with edits in this
/// project within `days`, or `None`.
pub fn last_session_line(
    store: &Store,
    project: &str,
    current: &str,
    days: f64,
) -> Result<Option<String>> {
    Ok(last_session(store, project, current, days)?.map(|w| session_line(&w)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Time enough for git on a busy test machine.
    const LONG: Duration = Duration::from_secs(120);

    fn store_with_edits() -> (tempfile::TempDir, Store, String) {
        let dir = tempfile::tempdir().unwrap();
        // Resolved as the hook resolves its working directory.
        let home = crate::paths::physical(dir.path());
        let repo = home.join("app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let store = Store::open_in_memory().unwrap();
        let file = |n: &str| repo.join("src").join(n).to_string_lossy().to_string();
        record_edit(&store, "s1", &home, &file("a.rs"), "Edit").unwrap();
        record_edit(&store, "s1", &home, &file("b.rs"), "Write").unwrap();
        record_edit(&store, "s1", &home, &file("b.rs"), "Edit").unwrap();
        record_edit(&store, "s2", &repo, &file("c.rs"), "Edit").unwrap();
        let project = detect_project(&repo);
        (dir, store, project)
    }

    #[test]
    fn edits_are_grouped_per_session_most_edited_first() {
        let (dir, store, project) = store_with_edits();
        let all = sessions(&store, Some(&project), 7.0, None, 10).unwrap();
        assert_eq!(all.len(), 2);
        let s1 = all.iter().find(|w| w.session_id == "s1").unwrap();
        assert_eq!(
            s1.files.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>(),
            vec!["src/b.rs", "src/a.rs"]
        );
        // s1 ran from the parent directory: found by its files' project and
        // by its own working directory.
        let home = detect_project(&crate::paths::physical(dir.path()));
        let from_home = sessions(&store, Some(&home), 7.0, None, 10).unwrap();
        assert_eq!(
            from_home
                .iter()
                .map(|w| w.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["s1"]
        );
        assert_eq!(
            sessions(&store, Some(&project), 7.0, Some("C.RS"), 10)
                .unwrap()
                .len(),
            1
        );
        assert!(
            sessions(&store, Some("/elsewhere"), 7.0, None, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn last_session_line_skips_the_current_session_and_formats_dates() {
        let (_dir, store, project) = store_with_edits();
        let line = last_session_line(&store, &project, "s2", 7.0)
            .unwrap()
            .unwrap();
        assert!(line.contains("edited src/b.rs, src/a.rs"), "{line}");
        assert!(line.contains(" UTC: "), "{line}");
        assert!(
            last_session_line(&store, "/nowhere", "s2", 7.0)
                .unwrap()
                .is_none()
        );
        assert_eq!(short_time("2026-12-17T23:30:12.000Z"), "2026-12-17 23:30");
    }

    #[test]
    fn commits_touching_the_sessions_files_are_attributed_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("app");
        std::fs::create_dir_all(&repo).unwrap();
        let run_at = |date: Option<&str>, args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            if let Some(d) = date {
                cmd.env("GIT_AUTHOR_DATE", d).env("GIT_COMMITTER_DATE", d);
            }
            let ok = cmd
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            assert!(ok, "git {args:?}");
        };
        let run = |args: &[&str]| run_at(None, args);
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return; // no git on this machine
        }
        run(&["init", "-q"]);
        std::fs::write(repo.join("mine.rs"), "1").unwrap();
        std::fs::write(repo.join("other.rs"), "1").unwrap();
        run(&["add", "."]);
        // An hour before the session: outside its window.
        run_at(
            Some("2000-01-01T00:00:00Z"),
            &["commit", "-q", "-m", "before the session"],
        );
        let store = Store::open_in_memory().unwrap();
        // The session's first edit is "now"; back-date it so the commit
        // below is clearly after it in git's one-second resolution.
        let mine = repo.join("mine.rs").to_string_lossy().to_string();
        record_edit(&store, "s", &repo, &mine, "Edit").unwrap();
        store
            .connection()
            .execute("UPDATE work_file SET first_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-5 seconds')", [])
            .unwrap();
        std::fs::write(repo.join("mine.rs"), "2").unwrap();
        run(&[
            "commit",
            "-q",
            "-am",
            "change mine with PASSWORD=Tr0ub4dor&3",
        ]);
        std::fs::write(repo.join("other.rs"), "2").unwrap();
        run(&["commit", "-q", "-am", "another session's commit"]);
        assert_eq!(refresh_commits(&store, "s", LONG).unwrap(), 1);
        assert_eq!(
            refresh_commits(&store, "s", LONG).unwrap(),
            0,
            "nothing new to look up"
        );
        let w = &sessions(&store, None, 7.0, None, 5).unwrap()[0];
        assert_eq!(w.commits.len(), 1);
        assert_eq!(
            w.commits[0].1,
            "change mine with PASSWORD=[REDACTED:secret]"
        );
    }

    #[test]
    fn a_repository_is_asked_again_only_when_its_head_moved() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return; // no git on this machine
        }
        let dir = tempfile::tempdir().unwrap();
        let main = crate::paths::physical(dir.path()).join("app");
        std::fs::create_dir_all(&main).unwrap();
        let run = |at: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(at)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "git {args:?}");
        };
        run(&main, &["init", "-q"]);
        run(&main, &["commit", "-q", "--allow-empty", "-m", "start"]);
        // A linked worktree, whose `.git` is a file.
        let tree = main.parent().unwrap().join("tree");
        run(&main, &["worktree", "add", "-q", &tree.to_string_lossy()]);
        assert!(head_moved_at(&main).is_some() && head_moved_at(&tree).is_some());

        let store = Store::open_in_memory().unwrap();
        let conn = store.connection();
        let edit_and_commit = |at: &Path, subject: &str| {
            let file = at.join("a.rs");
            std::fs::write(&file, subject).unwrap();
            record_edit(&store, "s", at, &file.to_string_lossy(), "Edit").unwrap();
            conn.execute(
                "UPDATE work_file SET first_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-5 seconds'), \
                 last_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 hour')",
                [],
            )
            .unwrap();
            run(at, &["add", "."]);
            run(at, &["commit", "-q", "-m", subject]);
        };
        edit_and_commit(&main, "one");
        edit_and_commit(&tree, "two");

        // No time: nothing found, and nothing marked as looked at.
        assert_eq!(refresh_commits(&store, "s", Duration::ZERO).unwrap(), 0);
        let rows = || -> i64 {
            conn.query_row("SELECT count(*) FROM work_session", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(rows(), 0);
        assert_eq!(refresh_commits(&store, "s", LONG).unwrap(), 2);
        assert_eq!(rows(), 3, "the session and its two repositories");

        // As if both were looked at after this commit: neither is asked.
        edit_and_commit(&tree, "three");
        let looked = |shift: &str| {
            conn.execute(
                "UPDATE work_session SET refreshed_at = \
                 strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1) WHERE session_id <> 's'",
                [shift],
            )
            .unwrap();
        };
        looked("+1 hour");
        assert_eq!(refresh_commits(&store, "s", LONG).unwrap(), 0);
        // Looked at before it: the worktree's HEAD has moved since.
        looked("-1 hour");
        assert_eq!(refresh_commits(&store, "s", LONG).unwrap(), 1);
    }

    #[test]
    fn a_work_log_that_takes_too_long_is_given_up_and_the_store_still_reads() {
        let (_dir, store, project) = store_with_edits();
        for n in 0..500 {
            store
                .connection()
                .execute(
                    "INSERT INTO work_file (session_id, session_project, project, path, shown, tool) \
                     VALUES ('big', ?1, ?1, ?2, ?2, 'Edit')",
                    params![project, format!("{project}/{n}.rs")],
                )
                .unwrap();
        }
        assert!(sessions_within(&store, &project, 7.0, 3, Duration::ZERO).is_err());
        let all = sessions_within(&store, &project, 7.0, 3, LONG).unwrap();
        assert_eq!(all.len(), 3);
    }
}
