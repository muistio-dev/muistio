//! `muistio sync <dir>`: keep memories in step across machines through a
//! folder, usually a git repository the owner controls.
//!
//! Each memory is one file, `memories/<uid>.json`, so git merges changes to
//! different memories without conflicts. A memory's `uid` is derived from
//! its `source_key` when it has one (two machines that import the same
//! note agree on it) and random otherwise.
//!
//! One run:
//! 1. In a git repository with an upstream: `git pull` (a conflicting pull
//!    is aborted and nothing else happens).
//! 2. Apply every file: an unknown uid is written through [`crate::gate`];
//!    a known one whose content differs is updated when the file is newer
//!    (last writer wins, by `updated_at`); a retirement always applies, a
//!    retired memory is never brought back.
//! 3. Write every local memory whose file is missing or differs in content.
//! 4. In a git repository: commit `memories/` if it changed, and push when
//!    there is an upstream.
//!
//! What stays on each machine: usage and injection history, the work log,
//! and `suspect` (a check of this machine's files; files say `active`).
//! Text passes through [`crate::redact::scrub`]. Both machines' clocks
//! decide who wrote last; a change made on both sides keeps the later one.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use rusqlite::params;
use serde_json::{Value, json};

use crate::gate::{self, Approval, WriteOutcome};
use crate::model::{Memory, Status};
use crate::redact::scrub;
use crate::store::{self, ListFilter, Store};
use crate::transfer;

pub const FORMAT: &str = "muistio-memory";
pub const VERSION: i64 = 1;

/// FNV-1a, 64 bits, from a given offset: stable on every platform.
fn fnv(bytes: &[u8], offset: u64) -> u64 {
    let mut h = offset;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The uid of a memory with this source key: the same on every machine.
pub fn uid_for_source(source_key: &str) -> String {
    let b = source_key.as_bytes();
    format!(
        "k{:016x}{:016x}",
        fnv(b, 0xcbf2_9ce4_8422_2325),
        fnv(b, 0x6c62_272e_07bb_0142)
    )
}

fn random_uid() -> String {
    let r = || {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    };
    format!("r{:016x}{:016x}", r(), r())
}

/// Give every memory without a uid one. Returns how many were given.
pub fn ensure_uids(store: &Store) -> Result<usize> {
    let conn = store.connection();
    let mut stmt = conn.prepare("SELECT id, source_key FROM memory WHERE uid IS NULL")?;
    let rows: Vec<(i64, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, key) in &rows {
        let uid = key.as_deref().map_or_else(random_uid, uid_for_source);
        conn.execute("UPDATE memory SET uid = ?2 WHERE id = ?1", params![id, uid])?;
    }
    Ok(rows.len())
}

fn stamp(m: &Memory) -> &str {
    m.updated_at.as_deref().unwrap_or(&m.created_at)
}

/// The file content of a memory, without `updated_at`: two records with
/// equal content are equal whenever they were written.
fn content(m: &Memory) -> Value {
    let mut aliases: Vec<String> = m.aliases.iter().map(|a| scrub(a).text).collect();
    aliases.sort_by_key(|a| a.to_lowercase());
    let retired = m.status == Status::Retired;
    json!({
        "kind": m.kind.as_str(),
        "title": scrub(&m.title).text,
        "body": scrub(&m.body).text,
        "project": m.project,
        "status": if retired { "retired" } else { "active" },
        "status_reason": if retired { m.status_reason.clone() } else { None },
        "source_key": m.source_key,
        "aliases": aliases,
        "anchors": m.anchors.iter().map(|a| json!({
            "kind": a.kind.as_str(),
            "target": a.target,
            "path": a.path,
            "line_start": a.line_start,
            "line_end": a.line_end,
            "fingerprint": a.fingerprint,
        })).collect::<Vec<_>>(),
    })
}

fn record(uid: &str, m: &Memory) -> Value {
    let mut v = content(m);
    let o = v.as_object_mut().expect("object");
    o.insert("format".into(), json!(FORMAT));
    o.insert("version".into(), json!(VERSION));
    o.insert("uid".into(), json!(uid));
    o.insert("created_at".into(), json!(m.created_at));
    o.insert("updated_at".into(), json!(stamp(m)));
    v
}

/// The content part of a file, comparable with [`content`].
fn file_content(v: &Value) -> Value {
    let mut c = v.clone();
    if let Some(o) = c.as_object_mut() {
        for k in ["format", "version", "uid", "created_at", "updated_at"] {
            o.remove(k);
        }
        if let Some(Value::Array(a)) = o.get_mut("aliases") {
            a.sort_by_key(|x| x.as_str().unwrap_or("").to_lowercase());
        }
    }
    c
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub created: usize,
    pub updated: usize,
    pub retired: usize,
    pub written: usize,
    /// Files that could not be read or applied: (file name, reason).
    pub skipped: Vec<(String, String)>,
    /// What git did, one line per step; empty outside a repository.
    pub git: Vec<String>,
}

fn local_by_uid(store: &Store) -> Result<HashMap<String, Memory>> {
    let mut ids: HashMap<i64, String> = HashMap::new();
    {
        let mut stmt = store
            .connection()
            .prepare("SELECT id, uid FROM memory WHERE uid IS NOT NULL")?;
        for row in stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (id, uid) = row?;
            ids.insert(id, uid);
        }
    }
    let all = store.list(&ListFilter {
        statuses: vec![Status::Active, Status::Suspect, Status::Retired],
        limit: usize::MAX >> 1,
        ..ListFilter::default()
    })?;
    Ok(all
        .into_iter()
        .filter_map(|m| ids.get(&m.id).cloned().map(|uid| (uid, m)))
        .collect())
}

fn set_stamp(store: &Store, id: i64, uid: Option<&str>, updated_at: &str) -> Result<()> {
    store.connection().execute(
        "UPDATE memory SET updated_at = ?2, uid = coalesce(?3, uid) WHERE id = ?1",
        params![id, updated_at, uid],
    )?;
    Ok(())
}

/// Apply one file to the store.
fn apply(
    store: &Store,
    file: &Value,
    local: &HashMap<String, Memory>,
    report: &mut SyncReport,
) -> Result<()> {
    if file.get("format").and_then(Value::as_str) != Some(FORMAT) {
        bail!("not a Muistio memory file");
    }
    if file.get("version").and_then(Value::as_i64) != Some(VERSION) {
        bail!("unsupported version");
    }
    let uid = file.get("uid").and_then(Value::as_str).context("no uid")?;
    let file_stamp = file
        .get("updated_at")
        .and_then(Value::as_str)
        .context("no updated_at")?;
    let (new, status, reason) = transfer::parse_memory(file)?;
    let new = gate::sanitize(&new);
    let file_retired = status == Status::Retired;
    match local.get(uid) {
        None => {
            if transfer::exists(store, &new)? && new.source_key.is_none() {
                // The same note written on both machines: keep one.
                return Ok(());
            }
            let id = match gate::write(store, &new, Approval::Explicit)? {
                WriteOutcome::Created(id) => id,
                other => other.id(),
            };
            if file_retired {
                store.retire(id, reason.as_deref())?;
            }
            set_stamp(store, id, Some(uid), file_stamp)?;
            report.created += 1;
        }
        Some(m) => {
            if content(m) == file_content(file) {
                return Ok(());
            }
            let newer = file_stamp > stamp(m);
            let mut changed = false;
            if newer {
                let mut ours = content(m);
                let mut theirs = file_content(file);
                for v in [&mut ours, &mut theirs] {
                    let o = v.as_object_mut().expect("object");
                    o.remove("status");
                    o.remove("status_reason");
                }
                if ours != theirs {
                    store::update_memory(store.connection(), m.id, &new)?;
                    report.updated += 1;
                    changed = true;
                }
            }
            if file_retired && m.status != Status::Retired {
                store.retire(m.id, reason.as_deref())?;
                report.retired += 1;
                changed = true;
            }
            if changed && newer {
                set_stamp(store, m.id, None, file_stamp)?;
            }
        }
    }
    Ok(())
}

/// Sync the store with the files in `dir/memories`, without git.
pub fn sync_files(store: &Store, dir: &Path) -> Result<SyncReport> {
    let folder = dir.join("memories");
    std::fs::create_dir_all(&folder)
        .with_context(|| format!("cannot create {}", folder.display()))?;
    ensure_uids(store)?;
    let mut report = SyncReport::default();
    let local = local_by_uid(store)?;
    let mut names: Vec<PathBuf> = std::fs::read_dir(&folder)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    names.sort();
    for path in &names {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let result = std::fs::read_to_string(path)
            .map_err(anyhow::Error::from)
            .and_then(|t| serde_json::from_str::<Value>(&t).map_err(anyhow::Error::from))
            // No outer transaction: the gate opens its own.
            .and_then(|v| apply(store, &v, &local, &mut report));
        if let Err(e) = result {
            report.skipped.push((name, format!("{e:#}")));
        }
    }
    ensure_uids(store)?;
    for (uid, m) in local_by_uid(store)? {
        let path = folder.join(format!("{uid}.json"));
        let current = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok());
        if current.as_ref().map(file_content) == Some(content(&m)) {
            continue;
        }
        let text = serde_json::to_string_pretty(&record(&uid, &m))? + "\n";
        std::fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
        report.written += 1;
    }
    Ok(report)
}

/// Run git in `dir`; `Err` carries its error output.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("cannot run git")?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )
    }
}

/// Sync through `dir`; when it is a git repository, pull first and commit
/// (and push) after.
pub fn sync(store: &Store, dir: &Path) -> Result<SyncReport> {
    let repo = git(dir, &["rev-parse", "--is-inside-work-tree"]).is_ok_and(|s| s == "true");
    let upstream = repo && git(dir, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_ok();
    let mut steps = Vec::new();
    if upstream {
        if let Err(e) = git(dir, &["pull", "--no-rebase", "--no-edit", "--quiet"]) {
            let _ = git(dir, &["merge", "--abort"]);
            bail!(
                "{e:#}\nNothing was changed. Resolve it in {} and sync again.",
                dir.display()
            );
        }
        steps.push("pulled".to_string());
    }
    let mut report = sync_files(store, dir)?;
    if repo {
        git(dir, &["add", "--all", "--", "memories"])?;
        let staged = git(dir, &["diff", "--cached", "--quiet", "--", "memories"]).is_err();
        if staged {
            let message = format!(
                "muistio sync: {} written, {} created, {} updated, {} retired",
                report.written, report.created, report.updated, report.retired
            );
            git(
                dir,
                &["commit", "--quiet", "-m", &message, "--", "memories"],
            )?;
            steps.push("committed".to_string());
            if upstream {
                git(dir, &["push", "--quiet"])?;
                steps.push("pushed".to_string());
            }
        }
    }
    report.git = steps;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Kind, NewMemory};

    fn note(title: &str, key: Option<&str>) -> NewMemory {
        NewMemory {
            kind: Kind::Rule,
            title: title.into(),
            body: format!("{title}, in full"),
            project: None,
            anchors: Vec::new(),
            source_key: key.map(str::to_string),
            aliases: vec!["alias".into()],
        }
    }

    fn titles(store: &Store) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = store
            .list(&ListFilter {
                statuses: vec![Status::Active, Status::Suspect, Status::Retired],
                limit: 1000,
                ..ListFilter::default()
            })
            .unwrap()
            .into_iter()
            .map(|m| (m.title, m.status.as_str().to_string()))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn two_machines_converge_and_retirement_wins() {
        let dir = tempfile::tempdir().unwrap();
        let a = Store::open_in_memory().unwrap();
        let b = Store::open_in_memory().unwrap();
        gate::write(&a, &note("Only on A", None), Approval::Explicit).unwrap();
        gate::write(
            &a,
            &note("Imported note", Some("claude-memory:x.md")),
            Approval::Explicit,
        )
        .unwrap();
        // B imported the same note on its own: same uid, no duplicate.
        gate::write(
            &b,
            &note("Imported note", Some("claude-memory:x.md")),
            Approval::Explicit,
        )
        .unwrap();
        let gone = gate::write(&b, &note("Only on B", None), Approval::Explicit)
            .unwrap()
            .id();

        let r = sync_files(&a, dir.path()).unwrap();
        assert_eq!((r.created, r.written), (0, 2));
        let r = sync_files(&b, dir.path()).unwrap();
        assert_eq!((r.created, r.written), (1, 1), "{r:?}");
        // A has "Only on B" active before B retires it.
        assert_eq!(sync_files(&a, dir.path()).unwrap().created, 1);
        b.retire(gone, Some("obsolete")).unwrap();
        sync_files(&b, dir.path()).unwrap();
        assert_eq!(sync_files(&a, dir.path()).unwrap().retired, 1);
        assert_eq!(titles(&a), titles(&b));
        assert_eq!(titles(&a).len(), 3);
        assert!(titles(&a).contains(&("Only on B".into(), "retired".into())));

        // Nothing changed: a second round writes and creates nothing.
        for s in [&a, &b] {
            let r = sync_files(s, dir.path()).unwrap();
            assert_eq!(
                (r.created, r.updated, r.retired, r.written),
                (0, 0, 0, 0),
                "{r:?}"
            );
        }
    }

    #[test]
    fn the_later_edit_wins_and_an_earlier_one_does_not_overwrite_it() {
        let dir = tempfile::tempdir().unwrap();
        let a = Store::open_in_memory().unwrap();
        let b = Store::open_in_memory().unwrap();
        let key = Some("claude-memory:rule.md");
        gate::write(&a, &note("Version one", key), Approval::Explicit).unwrap();
        sync_files(&a, dir.path()).unwrap();
        sync_files(&b, dir.path()).unwrap();
        // A edits first, B edits later; B syncs first, then A.
        let edit = |s: &Store, title: &str, at: &str| {
            let id = gate::write(s, &note(title, key), Approval::Explicit)
                .unwrap()
                .id();
            s.connection()
                .execute(
                    "UPDATE memory SET updated_at = ?2 WHERE id = ?1",
                    params![id, at],
                )
                .unwrap();
        };
        edit(&a, "Edited on A", "2030-01-01T00:00:00.000Z");
        edit(&b, "Edited on B", "2030-01-02T00:00:00.000Z");
        sync_files(&b, dir.path()).unwrap();
        let r = sync_files(&a, dir.path()).unwrap();
        assert_eq!(r.updated, 1, "{r:?}");
        sync_files(&b, dir.path()).unwrap();
        assert_eq!(
            titles(&a),
            vec![("Edited on B".to_string(), "active".to_string())]
        );
        assert_eq!(titles(&a), titles(&b));
    }

    #[test]
    fn files_hold_no_secrets_and_bad_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let a = Store::open_in_memory().unwrap();
        let mut n = note("Deploy", None);
        n.body = "token ghp_abcdefghijklmnopqrstuvwxyz0123456789 here".into();
        gate::write(&a, &n, Approval::Explicit).unwrap();
        // Stored before redaction existed:
        a.connection()
            .execute("UPDATE memory SET body = 'PASSWORD=Tr0ub4dor&3 x'", [])
            .unwrap();
        std::fs::create_dir_all(dir.path().join("memories")).unwrap();
        std::fs::write(dir.path().join("memories/broken.json"), "{ not json").unwrap();
        let r = sync_files(&a, dir.path()).unwrap();
        assert_eq!(r.skipped.len(), 1);
        let all: String = std::fs::read_dir(dir.path().join("memories"))
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .collect();
        assert!(!all.contains("Tr0ub4dor"), "{all}");
        assert!(all.contains("[REDACTED:secret]"));
        assert_eq!(
            uid_for_source("claude-memory:x.md"),
            uid_for_source("claude-memory:x.md")
        );
        assert_ne!(uid_for_source("a"), uid_for_source("b"));
    }

    #[test]
    fn sync_through_a_git_remote() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        let run = |dir: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        std::fs::create_dir_all(&remote).unwrap();
        run(&remote, &["init", "-q", "--bare"]);
        let clone = |name: &str| {
            run(
                root.path(),
                &["clone", "-q", remote.to_str().unwrap(), name],
            );
            let c = root.path().join(name);
            for (k, v) in [
                ("user.name", "t"),
                ("user.email", "t@t"),
                ("commit.gpgsign", "false"),
            ] {
                run(&c, &["config", k, v]);
            }
            c
        };
        let a = Store::open_in_memory().unwrap();
        let b = Store::open_in_memory().unwrap();
        gate::write(&a, &note("From A", None), Approval::Explicit).unwrap();
        // A's first sync commits; its first push creates the branch.
        let clone_a = clone("a");
        let r = sync(&a, &clone_a).unwrap();
        assert_eq!(r.git, vec!["committed"]);
        run(&clone_a, &["push", "-q", "-u", "origin", "HEAD"]);
        let clones = [clone_a, clone("b")];

        gate::write(&b, &note("From B", None), Approval::Explicit).unwrap();
        let r = sync(&b, &clones[1]).unwrap();
        assert_eq!(r.git, vec!["pulled", "committed", "pushed"]);
        let r = sync(&a, &clones[0]).unwrap();
        assert_eq!(r.created, 1);
        assert_eq!(titles(&a), titles(&b));
        let r = sync(&a, &clones[0]).unwrap();
        assert_eq!(r.git, vec!["pulled"], "nothing new to commit");

        // B committed a change by hand that conflicts with A's next push:
        // the sync fails, leaves no half-done merge, and changes nothing.
        let file = std::fs::read_dir(clones[1].join("memories"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .next()
            .unwrap();
        let name = file.file_name().unwrap().to_owned();
        std::fs::write(&file, "edited on B by hand\n").unwrap();
        run(&clones[1], &["commit", "-q", "-am", "by hand"]);
        std::fs::write(
            clones[0].join("memories").join(&name),
            "edited on A by hand\n",
        )
        .unwrap();
        run(&clones[0], &["commit", "-q", "-am", "by hand"]);
        run(&clones[0], &["push", "-q"]);
        let before = titles(&b);
        let err = sync(&b, &clones[1]).unwrap_err().to_string();
        assert!(err.contains("Nothing was changed"), "{err}");
        assert!(
            !clones[1].join(".git").join("MERGE_HEAD").exists(),
            "merge left half done"
        );
        assert_eq!(titles(&b), before);
    }
}
