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

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use crate::anchor::git;
use crate::inject::clip;
use crate::paths::{detect_project, git_root, normalize_path};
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

/// Find the commits that touched this session's files since its first
/// edit, in every repository it edited. Runs git only when files were
/// edited since the last refresh. Returns how many commits are new.
pub fn refresh_commits(store: &Store, session: &str) -> Result<usize> {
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
    let since: String = conn.query_row(
        "SELECT min(first_at) FROM work_file WHERE session_id = ?1",
        [session],
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare("SELECT path FROM work_file WHERE session_id = ?1")?;
    let paths: Vec<String> = stmt
        .query_map([session], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    // Group files by repository, as pathspecs relative to its root.
    let mut repos: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for p in &paths {
        let Some(root) = git_root(Path::new(p)) else {
            continue;
        };
        let root = normalize_path(&root, &root);
        if let Some(rel) = p.strip_prefix(&format!("{root}/")) {
            repos
                .entry(root)
                .or_default()
                .push(format!(":(icase){rel}"));
        }
    }
    let mut added = 0;
    for (root, specs) in &repos {
        let mut args: Vec<String> = vec![
            "log".into(),
            format!("--since={since}"),
            "--format=%h%x09%s".into(),
            format!("-n{MAX_COMMITS}"),
            "--".into(),
        ];
        args.extend(specs.iter().take(200).cloned());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let Ok(Some(out)) = git(Path::new(root), &refs) else {
            continue;
        };
        for line in out.lines() {
            let Some((sha, subject)) = line.split_once('\t') else {
                continue;
            };
            added += conn.execute(
                "INSERT OR IGNORE INTO work_commit (session_id, repo, sha, subject) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![session, root, sha, crate::redact::scrub(subject).text],
            )?;
        }
    }
    conn.execute(
        "INSERT INTO work_session (session_id, refreshed_at) \
         VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) \
         ON CONFLICT (session_id) DO UPDATE SET refreshed_at = excluded.refreshed_at",
        [session],
    )?;
    Ok(added)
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
        assert_eq!(refresh_commits(&store, "s").unwrap(), 1);
        assert_eq!(
            refresh_commits(&store, "s").unwrap(),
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
}
