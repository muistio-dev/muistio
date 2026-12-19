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

use crate::gate::{self, Approval};
use crate::model::{Memory, NewMemory, Status};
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

/// A 128-bit hash of `bytes` as hex, the same on every platform.
pub fn hash_hex(bytes: &[u8]) -> String {
    format!(
        "{:016x}{:016x}",
        fnv(bytes, 0xcbf2_9ce4_8422_2325),
        fnv(bytes, 0x6c62_272e_07bb_0142)
    )
}

/// The uid of a memory with this source key: the same on every machine.
pub fn uid_for_source(source_key: &str) -> String {
    format!("k{}", hash_hex(source_key.as_bytes()))
}

fn random_uid() -> String {
    let r = || {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    };
    format!("r{:016x}{:016x}", r(), r())
}

/// The uid of a note written by hand: from what it says (kind, title,
/// project and body), so the same note written on two machines is one
/// memory from its first sync, and a deletion, retirement or edit on either
/// side reaches the other like any change.
fn uid_for_content(kind: &str, title: &str, project: Option<&str>, body: &str) -> String {
    format!(
        "c{}",
        hash_hex(format!("{kind}\0{title}\0{}\0{body}", project.unwrap_or("")).as_bytes())
    )
}

/// Give every memory without a uid one: from its source key, or from its
/// content. A content uid already taken here (a second copy, say one
/// retired by `merge`), deleted here, or whose file in `folder` is a
/// deletion or a retirement made before this copy was written gives way to
/// a random one: the note was written again after it went, and that is a
/// new note (a copy written before the deletion or retirement is that note,
/// and the deletion or retirement applies to it). When this copy has not
/// been edited since it was written, it joins the uid's file as of the
/// note's first writing, so an edit made since on another machine wins
/// over a copy that only repeats the first version. A note edited after
/// its first sync keeps the uid of its first version, so the same edit
/// written by hand on another machine is a separate note. Returns how many
/// were given.
pub fn ensure_uids(store: &Store, folder: &Path) -> Result<usize> {
    let conn = store.connection();
    let mut stmt = conn.prepare(
        "SELECT id, source_key, kind, title, project, body, created_at, \
         coalesce(updated_at, created_at) = created_at FROM memory WHERE uid IS NULL ORDER BY id",
    )?;
    type Row = (
        i64,
        Option<String>,
        String,
        String,
        Option<String>,
        String,
        String,
        bool,
    );
    let rows: Vec<Row> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let deleted = store.deleted_uids()?;
    for (id, key, kind, title, project, body, created, untouched) in &rows {
        let uid = match key {
            Some(key) => uid_for_source(key),
            None => {
                let uid = uid_for_content(kind, title, project.as_deref(), body);
                let taken: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM memory WHERE uid = ?1)",
                    [&uid],
                    |r| r.get(0),
                )?;
                let file = std::fs::read_to_string(folder.join(format!("{uid}.json")))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok());
                // Retired or deleted elsewhere: this copy is that note only if
                // it was written before then; written after, it is new.
                let gone = file.as_ref().is_some_and(|v| {
                    (is_tombstone(v) || v.get("status").and_then(Value::as_str) == Some("retired"))
                        && v.get("updated_at")
                            .and_then(Value::as_str)
                            .is_some_and(|at| created.as_str() >= at)
                });
                if taken || gone || deleted.contains_key(&uid) {
                    random_uid()
                } else {
                    // Only a copy not edited here since it was written: an
                    // edit made here keeps its own time.
                    if let Some(first) = file
                        .as_ref()
                        .filter(|_| *untouched)
                        .and_then(|v| v.get("created_at"))
                        .and_then(Value::as_str)
                    {
                        conn.execute(
                            "UPDATE memory SET updated_at = ?2 \
                             WHERE id = ?1 AND coalesce(updated_at, created_at) > ?2",
                            params![id, first],
                        )?;
                    }
                    uid
                }
            }
        };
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

/// The content part of a file as written, comparable with [`content`]:
/// equal only when the file needs no rewriting.
fn file_content_as_is(v: &Value) -> Value {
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

/// The content part of a file, comparable with [`content`] to tell whether
/// it is another version of the memory.
fn file_content(v: &Value) -> Value {
    let mut c = file_content_as_is(v);
    if let Some(o) = c.as_object_mut() {
        // Redacted as `content` is: a file written by a build that did not
        // yet redact some kind of secret equals our record of it.
        for k in ["title", "body"] {
            if let Some(Value::String(t)) = o.get_mut(k) {
                *t = scrub(t).text;
            }
        }
        if let Some(Value::Array(a)) = o.get_mut("aliases") {
            for x in a.iter_mut() {
                if let Value::String(t) = x {
                    *t = scrub(t).text;
                }
            }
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
    /// Memories deleted here because another machine deleted them for good.
    pub deleted: usize,
    pub written: usize,
    /// Files stamped in the future (another machine's clock runs ahead;
    /// its edits win until this machine's clock catches up).
    pub future: Vec<String>,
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

/// The file left for a memory deleted for good: no content, only the uid
/// and when, so the deletion reaches every machine.
fn tombstone(uid: &str, deleted_at: &str) -> Value {
    json!({
        "format": FORMAT,
        "version": VERSION,
        "uid": uid,
        "deleted": true,
        "updated_at": deleted_at,
    })
}

fn is_tombstone(v: &Value) -> bool {
    v.get("deleted").and_then(Value::as_bool) == Some(true)
}

/// A JSON value as text with object keys sorted at every level: the same
/// on every machine whatever order a file was written in.
fn canonical(v: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(o) => {
                let mut keys: Vec<&String> = o.keys().collect();
                keys.sort();
                Value::Object(
                    keys.into_iter()
                        .map(|k| (k.clone(), sorted(&o[k])))
                        .collect(),
                )
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    sorted(v).to_string()
}

/// Whether a file's version of a memory wins over ours: the later stamp;
/// on equal stamps (two machines changed it in the same instant, or two
/// stores that each took the other's stamp) the greater content, compared
/// the same way on both sides, so they settle on one version instead of
/// trading theirs for ours on every sync.
fn file_wins(file_stamp: &str, file: &Value, ours_stamp: &str, ours: &Value) -> bool {
    match file_stamp.cmp(ours_stamp) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => canonical(file) > canonical(ours),
    }
}

/// What one sync run has learned so far, shared by every file it applies.
struct Pass<'a> {
    store: &'a Store,
    /// Local memories by uid; kept current as uids change.
    local: HashMap<String, Memory>,
    deleted: HashMap<String, String>,
    /// Stamps after this are a clock running ahead.
    future: String,
    report: SyncReport,
}

impl Pass<'_> {
    /// Apply one file to the store.
    fn apply(&mut self, name: &str, file: &Value) -> Result<()> {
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
        if file_stamp > self.future.as_str() {
            self.report.future.push(name.to_string());
        }
        if is_tombstone(file) {
            return self.apply_deletion(uid, file_stamp);
        }
        if let Some(at) = self.deleted.get(uid)
            && file_stamp <= at.as_str()
        {
            // Deleted here after that version was written: the tombstone
            // this run writes replaces the file.
            return Ok(());
        }
        let (new, status, reason) = transfer::parse_memory(file)?;
        let new = gate::sanitize(&new);
        if let Some(m) = self.local.get(uid).cloned() {
            return self.update(&m, file, &new, status, reason.as_deref(), file_stamp);
        }
        let id = gate::write(self.store, &new, Approval::Explicit)?.id();
        if status == Status::Retired {
            self.store.retire(id, reason.as_deref())?;
        }
        set_stamp(self.store, id, Some(uid), file_stamp)?;
        self.store.mark_synced(id)?;
        self.report.created += 1;
        Ok(())
    }

    /// A tombstone: delete our copy unless it changed after the deletion.
    fn apply_deletion(&mut self, uid: &str, at: &str) -> Result<()> {
        match self.local.get(uid) {
            Some(m) if stamp(m) <= at => {
                self.store.delete(m.id)?;
                self.store.record_deleted(uid, at, false)?;
                self.local.remove(uid);
                self.deleted.insert(uid.to_string(), at.to_string());
                self.report.deleted += 1;
            }
            // Edited here after it was deleted there: it stays, and our
            // record replaces the tombstone.
            Some(_) => {}
            None => {
                self.store.record_deleted(uid, at, true)?;
                let entry = self.deleted.entry(uid.to_string()).or_default();
                if entry.as_str() < at {
                    *entry = at.to_string();
                }
            }
        }
        Ok(())
    }

    /// A file for a memory we have: last writer wins; a retirement always
    /// applies.
    fn update(
        &mut self,
        m: &Memory,
        file: &Value,
        new: &NewMemory,
        status: Status,
        reason: Option<&str>,
        file_stamp: &str,
    ) -> Result<()> {
        let theirs_all = file_content(file);
        if content(m) == theirs_all {
            // The same memory, changed later there (both retired it, say):
            // take the later stamp too, so every machine weighs a deletion
            // against the same time and settles the same way.
            if file_stamp > stamp(m) {
                set_stamp(self.store, m.id, None, file_stamp)?;
            }
            return Ok(());
        }
        let newer = file_wins(file_stamp, &theirs_all, stamp(m), &content(m));
        let mut changed = false;
        if newer {
            let mut ours = content(m);
            let mut theirs = theirs_all;
            for v in [&mut ours, &mut theirs] {
                let o = v.as_object_mut().expect("object");
                o.remove("status");
                o.remove("status_reason");
            }
            if ours != theirs {
                store::update_memory(self.store.connection(), m.id, new, store::Aliases::Replace)?;
                self.report.updated += 1;
                changed = true;
            }
        }
        if status == Status::Retired && m.status != Status::Retired {
            self.store.retire(m.id, reason)?;
            self.report.retired += 1;
            changed = true;
        }
        if changed && newer {
            set_stamp(self.store, m.id, None, file_stamp)?;
            self.store.mark_synced(m.id)?;
        }
        Ok(())
    }
}

/// How far ahead of this machine's clock a file's stamp may be before the
/// report says that machine's clock runs ahead.
const CLOCK_SLACK: &str = "+10 minutes";

/// Sync the store with the files in `dir/memories`, without git.
pub fn sync_files(store: &Store, dir: &Path) -> Result<SyncReport> {
    let folder = dir.join("memories");
    std::fs::create_dir_all(&folder)
        .with_context(|| format!("cannot create {}", folder.display()))?;
    ensure_uids(store, &folder)?;
    let future: String = store.connection().query_row(
        &format!("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '{CLOCK_SLACK}')"),
        [],
        |r| r.get(0),
    )?;
    let mut pass = Pass {
        store,
        local: local_by_uid(store)?,
        deleted: store.deleted_uids()?,
        future,
        report: SyncReport::default(),
    };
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
            .and_then(|v| pass.apply(&name, &v));
        if let Err(e) = result {
            pass.report.skipped.push((name, format!("{e:#}")));
        }
    }
    let mut report = pass.report;
    ensure_uids(store, &folder)?;
    let local = local_by_uid(store)?;
    let read = |path: &Path| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    };
    for (uid, at) in store.deleted_uids()? {
        if local.contains_key(&uid) {
            continue;
        }
        let path = folder.join(format!("{uid}.json"));
        let current = read(&path);
        let stale = match &current {
            Some(v) if is_tombstone(v) => {
                v.get("updated_at").and_then(Value::as_str) < Some(at.as_str())
            }
            Some(v) => v.get("updated_at").and_then(Value::as_str) <= Some(at.as_str()),
            None => true,
        };
        if stale {
            let text = serde_json::to_string_pretty(&tombstone(&uid, &at))? + "\n";
            std::fs::write(&path, text)
                .with_context(|| format!("cannot write {}", path.display()))?;
            report.written += 1;
        }
    }
    for (uid, m) in local {
        let path = folder.join(format!("{uid}.json"));
        let current = read(&path);
        if current
            .as_ref()
            // A secret the file holds that this build redacts is written
            // over, though the memory did not change; so is a file with an
            // older stamp for the same memory (written again elsewhere
            // after a deletion, say), so every machine ends on the later
            // stamp and weighs the next deletion against it.
            .is_some_and(|v| {
                !is_tombstone(v)
                    && file_content_as_is(v) == content(&m)
                    && v.get("updated_at").and_then(Value::as_str) >= Some(stamp(&m))
            })
        {
            continue;
        }
        let text = serde_json::to_string_pretty(&record(&uid, &m))? + "\n";
        std::fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
        report.written += 1;
    }
    // A suggestion decided on another machine is decided here too.
    store.settle_suggestions()?;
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
        // `--quiet` git reports a conflict on stdout, not stderr.
        let said = [&out.stderr, &out.stdout]
            .iter()
            .map(|b| String::from_utf8_lossy(b).trim().to_string())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        bail!(
            "git {} failed: {}",
            args.join(" "),
            if said.is_empty() { "no message" } else { &said }
        )
    }
}

/// What the one remote of a repository without an upstream holds.
enum Lone {
    /// No branch yet: publish ours there.
    Empty(String),
    /// The branch to follow: `remote/branch`, the one HEAD is on.
    Branch(String),
    /// Could not be reached (offline): this run syncs the folder only.
    Unreachable(String),
}

/// The one remote of a repository without an upstream (a fresh clone of an
/// empty repository, or one made with `git init` and `git remote add`), and
/// what to do with it. When the remote's branch has another name than ours
/// (`main` there, `master` here), a repository with no commit yet moves
/// HEAD to the remote's; one with commits stops with a message, since
/// pushing ours would leave two branches that never meet.
fn lone_remote(dir: &Path) -> Result<Option<Lone>> {
    let Ok(remotes) = git(dir, &["remote"]) else {
        return Ok(None);
    };
    let mut names = remotes.lines();
    let Some(remote) = names.next().map(str::to_string) else {
        return Ok(None);
    };
    if names.next().is_some() {
        return Ok(None);
    }
    let Ok(branch) = git(dir, &["symbolic-ref", "--short", "HEAD"]) else {
        return Ok(None);
    };
    if let Err(e) = git(dir, &["fetch", "--quiet", &remote]) {
        return Ok(Some(Lone::Unreachable(format!("{e:#}"))));
    }
    let tip = |b: &str| format!("{remote}/{b}");
    let exists = |b: &str| git(dir, &["rev-parse", "--verify", "--quiet", &tip(b)]).is_ok();
    if exists(&branch) {
        return Ok(Some(Lone::Branch(tip(&branch))));
    }
    let theirs: Vec<String> = git(dir, &["ls-remote", "--heads", &remote])?
        .lines()
        .filter_map(|l| l.split_once("refs/heads/").map(|(_, b)| b.to_string()))
        .collect();
    if theirs.is_empty() {
        return Ok(Some(Lone::Empty(remote)));
    }
    // The remote's default branch, or its only one.
    let default = git(dir, &["ls-remote", "--symref", &remote, "HEAD"])
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("ref: refs/heads/"))
                .and_then(|l| l.split('\t').next())
                .map(str::to_string)
        })
        .filter(|b| theirs.contains(b))
        .or_else(|| (theirs.len() == 1).then(|| theirs[0].clone()));
    let born = git(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok();
    match default {
        Some(b) if !born && exists(&b) => {
            git(dir, &["symbolic-ref", "HEAD", &format!("refs/heads/{b}")])?;
            Ok(Some(Lone::Branch(tip(&b))))
        }
        Some(b) => bail!(
            "{remote} has branch {b} and this repository is on {branch}; pushing would \
             leave two branches that never meet. Rename this one (git -C {} branch -m {b}) \
             and sync again.",
            dir.display()
        ),
        None => bail!(
            "{remote} has branches {} but not {branch}; check out the one to sync with \
             and sync again.",
            theirs.join(", ")
        ),
    }
}

/// Start a branch with no commit at `tip` and bring its files into the
/// folder (files already here stay; they are named by uid).
fn start_at(dir: &Path, tip: &str) -> Result<()> {
    let branch = git(dir, &["symbolic-ref", "HEAD"])?;
    git(dir, &["update-ref", &branch, tip])?;
    git(dir, &["reset", "--quiet"])?;
    if git(dir, &["ls-tree", "--name-only", "HEAD", "memories"]).is_ok_and(|t| !t.is_empty()) {
        git(dir, &["checkout", "--quiet", "--", "memories"])?;
    }
    // The branch's other files (a README, other folders of a larger
    // repository) are in the index now but not on disk: write those that
    // are missing, and leave any file already here as it is.
    let top = git(dir, &["rev-parse", "--show-toplevel"])?;
    let top = Path::new(&top);
    let missing = git(top, &["ls-files", "--deleted", "-z"])?;
    let missing: Vec<&str> = missing.split('\0').filter(|f| !f.is_empty()).collect();
    for batch in batches(&missing, CMDLINE_BUDGET) {
        let mut args = vec!["checkout", "--quiet", "--"];
        args.extend(batch);
        git(top, &args)?;
    }
    Ok(())
}

/// How many characters of paths one git command line may carry: Windows
/// stops a command line at 32,767 characters, and a repository can hold
/// thousands of files.
const CMDLINE_BUDGET: usize = 8_000;

/// `paths` in runs whose lengths (with a separator each) stay within
/// `budget`; a single longer path is a run of its own.
fn batches<'a>(paths: &[&'a str], budget: usize) -> Vec<Vec<&'a str>> {
    let mut out: Vec<Vec<&'a str>> = Vec::new();
    let mut used = 0;
    for &p in paths {
        if out.is_empty() || used + p.len() + 1 > budget {
            out.push(Vec::new());
            used = 0;
        }
        out.last_mut().expect("pushed").push(p);
        used += p.len() + 1;
    }
    out
}

/// Merge `tip` into HEAD. Conflicts in memory files are settled by taking
/// the incoming file whole (or its deletion): this store still holds our
/// version, and the sync that follows weighs the two (last writer wins) and
/// writes the winner back. Hunk-level merging could mix two versions into
/// one record. Any other conflict aborts the merge; nothing is changed.
fn merge(dir: &Path, tip: &str) -> Result<Option<usize>> {
    let unrelated = git(dir, &["merge-base", "HEAD", tip]).is_err();
    let mut args = vec!["merge", "--no-edit", "--quiet"];
    if unrelated {
        // Two machines that started apart; files are named by uid, so
        // their histories merge safely.
        args.push("--allow-unrelated-histories");
    }
    args.push(tip);
    let Err(e) = git(dir, &args) else {
        return Ok(None);
    };
    // Paths from `dir`, which may be a folder inside a larger repository.
    let conflicted: Vec<String> = git(
        dir,
        &["diff", "--name-only", "--relative", "--diff-filter=U"],
    )
    .unwrap_or_default()
    .lines()
    .map(str::to_string)
    .collect();
    // Conflicts anywhere in the repository, named from its root: one
    // outside the sync folder is not ours to settle.
    let everywhere: Vec<String> = git(dir, &["diff", "--name-only", "--diff-filter=U"])
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    let ours = |f: &String| f.starts_with("memories/") && f.ends_with(".json");
    let settled = !conflicted.is_empty()
        && everywhere.len() == conflicted.len()
        && conflicted.iter().all(ours)
        && conflicted
            .iter()
            .try_for_each(|f| {
                let theirs = git(dir, &["ls-files", "-u", "--", f])?
                    .lines()
                    .any(|l| l.split_whitespace().nth(2) == Some("3"));
                if theirs {
                    git(dir, &["checkout", "--theirs", "--", f])?;
                    git(dir, &["add", "--", f])?;
                } else {
                    git(dir, &["rm", "--quiet", "--", f])?;
                }
                anyhow::Ok(())
            })
            .and_then(|()| git(dir, &["commit", "--no-edit", "--quiet"]))
            .is_ok();
    if settled {
        return Ok(Some(conflicted.len()));
    }
    let _ = git(dir, &["merge", "--abort"]);
    let files = if everywhere.is_empty() {
        String::new()
    } else {
        format!("\nConflicting files: {}", everywhere.join(", "))
    };
    let hint = if format!("{e:#}").contains("would be overwritten by merge") {
        "\nCommit or stash those changes in the repository first."
    } else {
        ""
    };
    bail!(
        "{e:#}{files}{hint}\nNothing was changed. Resolve it in {} and sync again.",
        dir.display()
    )
}

/// Sync through `dir`; when it is a git repository, pull first and commit
/// (and push) after.
pub fn sync(store: &Store, dir: &Path) -> Result<SyncReport> {
    // A folder of a repository that this first run creates is in it.
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let repo = git(dir, &["rev-parse", "--is-inside-work-tree"]).is_ok_and(|s| s == "true");
    let born = || git(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok();
    let mut upstream = repo && git(dir, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_ok();
    let mut steps = Vec::new();
    // Without an upstream but with one remote: follow its branch when it
    // has one (another machine synced first), else publish ours after the
    // commit. The upstream is set only once the merge went through, so a
    // failed one leaves the repository as it was.
    let mut publish_to = None;
    let mut follow = None;
    // Offline, the folder is still synced and committed; pull and push
    // wait for a run that reaches the remote.
    let mut offline = None;
    if repo && !upstream {
        match lone_remote(dir)? {
            Some(Lone::Empty(remote)) => publish_to = Some(remote),
            Some(Lone::Branch(tip)) => follow = Some(tip),
            Some(Lone::Unreachable(e)) => offline = Some(e),
            None => {}
        }
    }
    // Changes a failed commit left in the folder (a hook refused it, no
    // identity set) go in a commit of their own first; otherwise the merge
    // refuses to overwrite them on every run. They came from the store,
    // which still holds them.
    if repo && born() && dir.join("memories").is_dir() {
        git(dir, &["add", "--all", "--", "memories"])?;
        if git(dir, &["diff", "--cached", "--quiet", "--", "memories"]).is_err() {
            git(
                dir,
                &[
                    "commit",
                    "--quiet",
                    "-m",
                    "muistio sync: changes left by an earlier run",
                    "--",
                    "memories",
                ],
            )?;
            steps.push("committed what an earlier run left".to_string());
        }
    }
    let tip = match &follow {
        Some(tip) => Some(tip.clone()),
        None if upstream => match git(dir, &["fetch", "--quiet"]) {
            Ok(_) => Some("@{upstream}".to_string()),
            Err(e) => {
                offline = Some(format!("{e:#}"));
                None
            }
        },
        None => None,
    };
    if let Some(e) = &offline {
        steps.push(format!("remote not reached, not pulled or pushed ({e})"));
    }
    if let Some(tip) = &tip {
        if !born() {
            start_at(dir, tip)?;
        } else if let Some(n) = merge(dir, tip)? {
            steps.push(format!(
                "merged ({n} conflicting memory files: the later version is kept)"
            ));
        }
        if follow.is_some() {
            git(dir, &["branch", &format!("--set-upstream-to={tip}")])?;
            upstream = true;
            steps.push(format!("tracking {tip}"));
        }
        steps.push("pulled".to_string());
    }
    let mut report = sync_files(store, dir)?;
    if repo {
        git(dir, &["add", "--all", "--", "memories"])?;
        let staged = git(dir, &["diff", "--cached", "--quiet", "--", "memories"]).is_err();
        if staged {
            let message = format!(
                "muistio sync: {} written, {} created, {} updated, {} retired, {} deleted",
                report.written, report.created, report.updated, report.retired, report.deleted
            );
            git(
                dir,
                &["commit", "--quiet", "-m", &message, "--", "memories"],
            )?;
            steps.push("committed".to_string());
        }
        // Push whatever the upstream lacks, not only this run's commit: a
        // push rejected last time (another machine pushed first) left
        // commits that the pull above has now merged.
        if upstream && offline.is_none() {
            let ahead = git(dir, &["rev-list", "--count", "@{upstream}..HEAD"])?;
            if ahead != "0" {
                git(dir, &["push", "--quiet"])?;
                steps.push("pushed".to_string());
            }
        } else if let Some(remote) = publish_to
            && git(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok()
        {
            git(dir, &["push", "--quiet", "--set-upstream", &remote, "HEAD"])?;
            steps.push(format!("pushed to {remote}"));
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
        // B imported the same note on its own, later: same uid, no duplicate.
        std::thread::sleep(std::time::Duration::from_millis(5));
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
        // "Only on B", and the imported note: B wrote it later, and the
        // later stamp goes to the folder so both machines keep it.
        assert_eq!((r.created, r.written), (1, 2), "{r:?}");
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
        // A clone of the empty remote: the first sync publishes the branch.
        let clone_a = clone("a");
        let r = sync(&a, &clone_a).unwrap();
        assert_eq!(r.git, vec!["committed", "pushed to origin"]);
        let clones = [clone_a, clone("b")];

        // A third machine that made its own repository and only added the
        // remote: it follows the remote's branch and merges its history.
        let c = Store::open_in_memory().unwrap();
        gate::write(&c, &note("From C", None), Approval::Explicit).unwrap();
        let own = root.path().join("c");
        std::fs::create_dir_all(&own).unwrap();
        run(&own, &["init", "-q"]);
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgsign", "false"),
        ] {
            run(&own, &["config", k, v]);
        }
        let branch = String::from_utf8(
            Command::new("git")
                .arg("-C")
                .arg(&clones[0])
                .args(["symbolic-ref", "--short", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        run(&own, &["checkout", "-q", "-b", branch.trim()]);
        // C synced on its own first (a local history), then got the remote.
        assert_eq!(sync(&c, &own).unwrap().git, vec!["committed"]);
        run(&own, &["remote", "add", "origin", remote.to_str().unwrap()]);
        let r = sync(&c, &own).unwrap();
        assert_eq!(r.created, 1, "{r:?}");
        assert!(r.git.contains(&"pushed".to_string()), "{:?}", r.git);
        assert_eq!(sync(&a, &clones[0]).unwrap().created, 1, "A gets C's note");
        // D has a new repository with no commit yet.
        let d = Store::open_in_memory().unwrap();
        let fresh = root.path().join("d");
        std::fs::create_dir_all(&fresh).unwrap();
        run(&fresh, &["init", "-q"]);
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgsign", "false"),
        ] {
            run(&fresh, &["config", k, v]);
        }
        run(&fresh, &["checkout", "-q", "-b", branch.trim()]);
        run(
            &fresh,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        let r = sync(&d, &fresh).unwrap();
        assert_eq!(r.created, 2, "{r:?}");
        assert_eq!(titles(&d), titles(&a));
        let gone = c.list(&ListFilter::default()).unwrap()[0].id;
        c.delete(gone).unwrap();
        sync(&c, &own).unwrap();
        sync(&a, &clones[0]).unwrap();

        gate::write(&b, &note("From B", None), Approval::Explicit).unwrap();
        let r = sync(&b, &clones[1]).unwrap();
        assert_eq!(r.git, vec!["pulled", "committed", "pushed"]);
        let r = sync(&a, &clones[0]).unwrap();
        assert_eq!(r.created, 1);
        assert_eq!(titles(&a), titles(&b));
        let r = sync(&a, &clones[0]).unwrap();
        assert_eq!(r.git, vec!["pulled"], "nothing new to commit");

        // A memory file edited by hand on both sides: the merge takes the
        // incoming file and the store puts its own version back.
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
        let r = sync(&b, &clones[1]).unwrap();
        assert!(r.git[0].starts_with("merged (1 conflicting"), "{:?}", r.git);
        assert_eq!(titles(&b), before);
        let text = std::fs::read_to_string(clones[1].join("memories").join(&name)).unwrap();
        assert!(
            text.contains("\"uid\""),
            "the store wrote the memory back: {text}"
        );
        sync(&a, &clones[0]).unwrap();
        assert_eq!(titles(&a), before);

        // A conflict in any other file: the sync fails, leaves no half-done
        // merge, and changes nothing.
        std::fs::write(clones[1].join("notes.txt"), "B\n").unwrap();
        run(&clones[1], &["add", "notes.txt"]);
        run(&clones[1], &["commit", "-q", "-m", "by hand"]);
        sync(&a, &clones[0]).unwrap();
        std::fs::write(clones[0].join("notes.txt"), "A\n").unwrap();
        run(&clones[0], &["add", "notes.txt"]);
        run(&clones[0], &["commit", "-q", "-m", "by hand"]);
        run(&clones[0], &["push", "-q"]);
        let err = sync(&b, &clones[1]).unwrap_err().to_string();
        assert!(err.contains("Nothing was changed"), "{err}");
        assert!(err.contains("Conflicting files: notes.txt"), "{err}");
        assert!(
            !clones[1].join(".git").join("MERGE_HEAD").exists(),
            "merge left half done"
        );
        assert_eq!(titles(&b), before);

        // Commits a rejected push left behind are pushed by the next sync,
        // even one with nothing new to commit.
        run(&clones[1], &["reset", "-q", "--hard", "@{upstream}"]);
        sync(&b, &clones[1]).unwrap();
        std::fs::write(clones[1].join("memories").join("extra.txt"), "x\n").unwrap();
        run(&clones[1], &["add", "memories"]);
        run(&clones[1], &["commit", "-q", "-m", "left unpushed"]);
        let r = sync(&b, &clones[1]).unwrap();
        assert!(r.git.contains(&"pushed".to_string()), "{:?}", r.git);
    }

    /// A git repository of its own in `root/name` on `branch`, with an
    /// identity for commits.
    fn own_repo(root: &Path, name: &str, branch: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        run(&["init", "-q"]);
        run(&["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")]);
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgsign", "false"),
        ] {
            run(&["config", k, v]);
        }
        dir
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        git(dir, args).unwrap()
    }

    #[test]
    fn machines_that_imported_one_note_apart_meet_through_a_remote() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare"]).unwrap();
        let url = remote.to_str().unwrap();
        // The same imported note (one uid from its source key), a version
        // on each machine, each synced into its own repository first.
        let [e, f] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
        let key = Some("claude-memory:deploy.md");
        gate::write(&e, &note("Deploy", key), Approval::Explicit).unwrap();
        tick();
        let later = NewMemory {
            body: "the version written later".into(),
            ..note("Deploy", key)
        };
        gate::write(&f, &later, Approval::Explicit).unwrap();
        let (re, rf) = (
            own_repo(root.path(), "e", "main"),
            own_repo(root.path(), "f", "main"),
        );
        sync(&e, &re).unwrap();
        sync(&f, &rf).unwrap();
        git(&re, &["remote", "add", "origin", url]).unwrap();
        git(&rf, &["remote", "add", "origin", url]).unwrap();
        assert!(
            sync(&e, &re)
                .unwrap()
                .git
                .contains(&"pushed to origin".to_string())
        );
        // Unrelated histories with the same file on both: settled, then
        // every later sync works as usual.
        let r = sync(&f, &rf).unwrap();
        assert!(r.git.iter().any(|s| s.starts_with("merged")), "{:?}", r.git);
        for _ in 0..2 {
            sync(&f, &rf).unwrap();
            sync(&e, &re).unwrap();
        }
        for s in [&e, &f] {
            assert_eq!(only(s).body, "the version written later");
        }
    }

    #[test]
    fn a_branch_named_apart_from_the_remotes_is_not_pushed_beside_it() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare"]).unwrap();
        let url = remote.to_str().unwrap();
        let [g, h, k] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
        gate::write(&g, &note("From G", None), Approval::Explicit).unwrap();
        let rg = own_repo(root.path(), "g", "main");
        git(&rg, &["remote", "add", "origin", url]).unwrap();
        sync(&g, &rg).unwrap();
        // H has commits on `master`: it stops and says what to do.
        gate::write(&h, &note("From H", None), Approval::Explicit).unwrap();
        let rh = own_repo(root.path(), "h", "master");
        sync(&h, &rh).unwrap();
        git(&rh, &["remote", "add", "origin", url]).unwrap();
        let err = sync(&h, &rh).unwrap_err().to_string();
        assert!(err.contains("branch -m main"), "{err}");
        let heads = git_out(&rg, &["ls-remote", "--heads", "origin"]);
        assert!(!heads.contains("master"), "{heads}");
        assert!(git(&rh, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_err());
        // Renamed as told, it syncs.
        git(&rh, &["branch", "-m", "main"]).unwrap();
        sync(&h, &rh).unwrap();
        assert_eq!(titles(&h).len(), 2);
        // K has no commit yet: it moves to the remote's branch.
        let rk = own_repo(root.path(), "k", "master");
        git(&rk, &["remote", "add", "origin", url]).unwrap();
        sync(&k, &rk).unwrap();
        assert_eq!(git_out(&rk, &["symbolic-ref", "--short", "HEAD"]), "main");
        assert_eq!(titles(&k), titles(&h));
    }

    /// Edit the one memory in `store`, stamped now.
    fn edit_only(store: &Store, body: &str) {
        let m = only(store);
        let new = NewMemory {
            kind: m.kind,
            title: m.title.clone(),
            body: body.into(),
            project: m.project.clone(),
            anchors: Vec::new(),
            source_key: m.source_key.clone(),
            aliases: m.aliases.clone(),
        };
        store::update_memory(store.connection(), m.id, &new, store::Aliases::Replace).unwrap();
        store
            .connection()
            .execute(
                "UPDATE memory SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
                [],
            )
            .unwrap();
    }

    #[test]
    fn a_file_from_a_build_that_redacts_less_is_not_rewritten_back_and_forth() {
        let dir = tempfile::tempdir().unwrap();
        let a = Store::open_in_memory().unwrap();
        let new = NewMemory {
            body: "call it with Bearer 0123456789abcdefXYZ".into(),
            ..note("Api", None)
        };
        gate::write(&a, &new, Approval::Explicit).unwrap();
        sync_files(&a, dir.path()).unwrap();
        // An older build, which did not redact this token, wrote the file
        // with the raw text under the same stamp.
        let path = std::fs::read_dir(dir.path().join("memories"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[REDACTED:bearer-token]"));
        std::fs::write(
            &path,
            text.replace("[REDACTED:bearer-token]", "0123456789abcdefXYZ"),
        )
        .unwrap();
        // Our version is the same memory: nothing changes in the store, and
        // the file is redacted again once, then left alone.
        let r = sync_files(&a, dir.path()).unwrap();
        assert_eq!((r.updated, r.written), (0, 1));
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("0123456789abcdefXYZ")
        );
        quiet(&a, dir.path());
    }

    #[test]
    fn a_first_sync_into_a_clone_with_other_files_works() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare"]).unwrap();
        let url = remote.to_str().unwrap();
        // The remote's only commit is a README (made on its web page), on
        // its default branch, so the clone has a commit and an upstream.
        git(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]).unwrap();
        let seed = own_repo(root.path(), "seed", "main");
        std::fs::write(seed.join("README.md"), "notes\n").unwrap();
        git(&seed, &["add", "README.md"]).unwrap();
        git(&seed, &["commit", "-q", "-m", "init"]).unwrap();
        git(&seed, &["remote", "add", "origin", url]).unwrap();
        git(&seed, &["push", "-q", "-u", "origin", "main"]).unwrap();
        git(root.path(), &["clone", "-q", url, "clone"]).unwrap();
        let clone = root.path().join("clone");
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgsign", "false"),
        ] {
            git(&clone, &["config", k, v]).unwrap();
        }
        let a = Store::open_in_memory().unwrap();
        gate::write(&a, &note("First", None), Approval::Explicit).unwrap();
        let r = sync(&a, &clone).unwrap();
        assert!(r.git.contains(&"pushed".to_string()), "{:?}", r.git);
        // A repository made with `git init` and `remote add` gets the
        // branch's other files too, and is left clean.
        let b = Store::open_in_memory().unwrap();
        let own = own_repo(root.path(), "own", "master");
        git(&own, &["remote", "add", "origin", url]).unwrap();
        sync(&b, &own).unwrap();
        assert!(own.join("README.md").exists());
        assert_eq!(git_out(&own, &["status", "--porcelain"]), "");
        assert_eq!(titles(&b), titles(&a));
        // A folder of a clone that the first sync creates is in the clone.
        let c = Store::open_in_memory().unwrap();
        gate::write(&c, &note("From C", None), Approval::Explicit).unwrap();
        let r = sync(&c, &clone.join("mem")).unwrap();
        assert!(r.git.contains(&"pushed".to_string()), "{:?}", r.git);
    }

    #[test]
    fn paths_go_to_git_in_command_lines_of_bounded_length() {
        let names: Vec<String> = (0..5000).map(|i| format!("docs/file-{i:05}.md")).collect();
        let paths: Vec<&str> = names.iter().map(String::as_str).collect();
        let runs = batches(&paths, CMDLINE_BUDGET);
        assert!(runs.len() > 1);
        assert_eq!(runs.concat(), paths, "every path once, in order");
        for run in &runs {
            assert!(run.iter().map(|p| p.len() + 1).sum::<usize>() <= CMDLINE_BUDGET);
        }
        let long = "x".repeat(CMDLINE_BUDGET * 2);
        assert_eq!(batches(&[long.as_str(), "a"], CMDLINE_BUDGET).len(), 2);
        assert!(batches(&[], CMDLINE_BUDGET).is_empty());
    }

    #[test]
    fn a_refused_commit_or_an_offline_run_does_not_stop_later_syncs() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare"]).unwrap();
        let url = remote.to_str().unwrap();
        let [e, f] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
        gate::write(&e, &note("Shared", None), Approval::Explicit).unwrap();
        let (re, rf) = (
            own_repo(root.path(), "e", "main"),
            own_repo(root.path(), "f", "main"),
        );
        git(&re, &["remote", "add", "origin", url]).unwrap();
        git(&rf, &["remote", "add", "origin", url]).unwrap();
        sync(&e, &re).unwrap();
        sync(&f, &rf).unwrap();
        // F's commit is refused (a hook); E then changes the same memory.
        let hook = rf.join(".git").join("hooks").join("pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        tick();
        edit_only(&f, "edited on F");
        assert!(sync(&f, &rf).is_err());
        std::fs::remove_file(&hook).unwrap();
        tick();
        edit_only(&e, "edited on E, later");
        sync(&e, &re).unwrap();
        let r = sync(&f, &rf).unwrap();
        assert!(
            r.git
                .contains(&"committed what an earlier run left".to_string()),
            "{:?}",
            r.git
        );
        sync(&e, &re).unwrap();
        for s in [&e, &f] {
            assert_eq!(only(s).body, "edited on E, later");
        }
        // Offline: the folder is synced and committed; the next run that
        // reaches the remote pushes it.
        let away = root.path().join("remote.away");
        std::fs::rename(&remote, &away).unwrap();
        tick();
        edit_only(&f, "edited on F, offline");
        let r = sync(&f, &rf).unwrap();
        assert!(
            r.git.iter().any(|s| s.starts_with("remote not reached")),
            "{:?}",
            r.git
        );
        assert!(r.git.contains(&"committed".to_string()), "{:?}", r.git);
        std::fs::rename(&away, &remote).unwrap();
        assert!(sync(&f, &rf).unwrap().git.contains(&"pushed".to_string()));
        sync(&e, &re).unwrap();
        assert_eq!(only(&e).body, "edited on F, offline");
    }

    #[test]
    fn a_sync_folder_inside_a_larger_repository_settles_its_conflicts() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare"]).unwrap();
        let url = remote.to_str().unwrap();
        let [e, f] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
        gate::write(&e, &note("Shared", None), Approval::Explicit).unwrap();
        let (re, rf) = (
            own_repo(root.path(), "e", "main"),
            own_repo(root.path(), "f", "main"),
        );
        git(&re, &["remote", "add", "origin", url]).unwrap();
        git(&rf, &["remote", "add", "origin", url]).unwrap();
        let (se, sf) = (
            re.join("notes").join("muistio"),
            rf.join("notes").join("muistio"),
        );
        std::fs::create_dir_all(&se).unwrap();
        std::fs::create_dir_all(&sf).unwrap();
        sync(&e, &se).unwrap();
        sync(&f, &sf).unwrap();
        // The same memory file edited by hand on both sides.
        let name = std::fs::read_dir(se.join("memories"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name();
        for (dir, text) in [(&sf, "by hand on F\n"), (&se, "by hand on E\n")] {
            std::fs::write(dir.join("memories").join(&name), text).unwrap();
            git(dir, &["commit", "-q", "-am", "by hand"]).unwrap();
        }
        git(&se, &["push", "-q"]).unwrap();
        let r = sync(&f, &sf).unwrap();
        assert!(r.git.iter().any(|s| s.starts_with("merged")), "{:?}", r.git);
        sync(&e, &se).unwrap();
        for s in [&e, &f] {
            assert_eq!(only(s).body, "Shared, in full");
        }
        // A conflict outside the sync folder is named, and not settled.
        for (repo, text) in [(&rf, "F\n"), (&re, "E\n")] {
            std::fs::write(repo.join("code.txt"), text).unwrap();
            git(repo, &["add", "code.txt"]).unwrap();
            git(repo, &["commit", "-q", "-m", "code"]).unwrap();
        }
        git(&re, &["push", "-q"]).unwrap();
        let err = sync(&f, &sf).unwrap_err().to_string();
        assert!(err.contains("Conflicting files: code.txt"), "{err}");
        assert!(!rf.join(".git").join("MERGE_HEAD").exists());
    }

    fn json_files(dir: &Path) -> Vec<Value> {
        let mut v: Vec<Value> = std::fs::read_dir(dir.join("memories"))
            .unwrap()
            .map(|e| {
                serde_json::from_str(&std::fs::read_to_string(e.unwrap().path()).unwrap()).unwrap()
            })
            .collect();
        v.sort_by_key(|f| f["uid"].as_str().unwrap_or("").to_string());
        v
    }

    fn quiet(store: &Store, dir: &Path) {
        for _ in 0..2 {
            let r = sync_files(store, dir).unwrap();
            assert_eq!(
                (r.created, r.updated, r.retired, r.deleted, r.written),
                (0, 0, 0, 0, 0),
                "settled: {r:?}"
            );
        }
    }

    fn only(store: &Store) -> Memory {
        let all = store
            .list(&ListFilter {
                statuses: vec![Status::Active, Status::Suspect, Status::Retired],
                limit: 10,
                ..ListFilter::default()
            })
            .unwrap();
        assert_eq!(all.len(), 1, "{all:?}");
        all.into_iter().next().unwrap()
    }

    fn tick() {
        std::thread::sleep(std::time::Duration::from_millis(15));
    }

    #[test]
    fn a_note_written_on_two_machines_becomes_one_and_stays_in_step() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        gate::write(&a, &note("Same title", None), Approval::Explicit).unwrap();
        gate::write(&b, &note("Same title", None), Approval::Explicit).unwrap();
        for s in [&a, &b, &a, &b] {
            sync_files(s, dir.path()).unwrap();
        }
        assert_eq!(json_files(dir.path()).len(), 1, "one file for the pair");
        quiet(&a, dir.path());
        quiet(&b, dir.path());
        tick();
        a.retire(only(&a).id, Some("obsolete")).unwrap();
        sync_files(&a, dir.path()).unwrap();
        assert_eq!(sync_files(&b, dir.path()).unwrap().retired, 1);
        assert_eq!(only(&b).status, Status::Retired);
    }

    fn bodies(store: &Store) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = store
            .list(&ListFilter {
                statuses: vec![Status::Active, Status::Suspect, Status::Retired],
                limit: 100,
                ..ListFilter::default()
            })
            .unwrap()
            .into_iter()
            .map(|m| (m.body, m.status.as_str().to_string()))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn notes_that_share_only_a_title_stay_apart() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b, c, d] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
        let with = |title: &str, body: &str| NewMemory {
            body: body.into(),
            ..note(title, None)
        };
        let put = |s: &Store, title: &str, body: &str| {
            gate::write(s, &with(title, body), Approval::Explicit)
                .unwrap()
                .id()
        };
        // Two notes under one title on A; another on B.
        put(&a, "Deploy", "deploy with the script");
        put(&a, "Deploy", "deploy on Fridays never");
        put(&b, "Deploy", "deploy from the main branch");
        // A merge on C leaves the loser retired under the kept one's title;
        // D has its own active note under that title, and one identical to
        // the retired one.
        put(&c, "Run the linter", "run it before a commit");
        let loser = put(&c, "Run the linter", "run it in CI");
        c.retire(loser, Some("merged")).unwrap();
        put(&d, "Run the linter", "run it on save");
        put(&d, "Run the linter", "run it in CI");
        for s in [&a, &b, &c, &d, &a, &b, &c, &d] {
            sync_files(s, dir.path()).unwrap();
        }
        let want = vec![
            (
                "deploy from the main branch".to_string(),
                "active".to_string(),
            ),
            ("deploy on Fridays never".into(), "active".into()),
            ("deploy with the script".into(), "active".into()),
            ("run it before a commit".into(), "active".into()),
            ("run it in CI".into(), "active".into()),
            ("run it in CI".into(), "retired".into()),
            ("run it on save".into(), "active".into()),
        ];
        for s in [&a, &b, &c, &d] {
            assert_eq!(bodies(s), want);
            quiet(s, dir.path());
        }
        assert_eq!(json_files(dir.path()).len(), want.len());
    }

    #[test]
    fn a_note_written_again_after_an_edit_elsewhere_takes_the_edit() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b, c] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
        gate::write(&a, &note("Same", None), Approval::Explicit).unwrap();
        sync_files(&a, dir.path()).unwrap();
        // C takes A's note and edits it; B wrote the same note on its own.
        sync_files(&c, dir.path()).unwrap();
        tick();
        let edited = NewMemory {
            body: "edited on C".into(),
            ..note("Same", None)
        };
        store::update_memory(
            c.connection(),
            only(&c).id,
            &edited,
            store::Aliases::Replace,
        )
        .unwrap();
        c.connection()
            .execute(
                "UPDATE memory SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
                [],
            )
            .unwrap();
        sync_files(&c, dir.path()).unwrap();
        // B writes the first version again, after C's edit.
        tick();
        gate::write(&b, &note("Same", None), Approval::Explicit).unwrap();
        for s in [&b, &a, &c, &b, &a] {
            sync_files(s, dir.path()).unwrap();
        }
        for s in [&a, &b, &c] {
            assert_eq!(only(s).body, "edited on C");
            quiet(s, dir.path());
        }
    }

    #[test]
    fn a_change_to_a_note_written_on_two_machines_reaches_both() {
        for op in ["delete", "retire", "edit"] {
            for first_a in [true, false] {
                for change_on_a in [true, false] {
                    let dir = tempfile::tempdir().unwrap();
                    let [a, b] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
                    gate::write(&a, &note("Same", None), Approval::Explicit).unwrap();
                    gate::write(&b, &note("Same", None), Approval::Explicit).unwrap();
                    let (one, two) = if first_a { (&a, &b) } else { (&b, &a) };
                    sync_files(one, dir.path()).unwrap();
                    sync_files(two, dir.path()).unwrap();
                    assert_eq!(json_files(dir.path()).len(), 1, "one memory");
                    let (x, y) = if change_on_a { (&a, &b) } else { (&b, &a) };
                    tick();
                    let id = only(x).id;
                    match op {
                        "delete" => assert!(x.delete(id).unwrap()),
                        "retire" => {
                            x.retire(id, Some("obsolete")).unwrap();
                        }
                        _ => {
                            let edited = NewMemory {
                                body: "edited".into(),
                                ..note("Same", None)
                            };
                            store::update_memory(
                                x.connection(),
                                id,
                                &edited,
                                store::Aliases::Replace,
                            )
                            .unwrap();
                            x.connection()
                                .execute(
                                    "UPDATE memory SET updated_at = \
                                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
                                    [],
                                )
                                .unwrap();
                        }
                    }
                    for s in [x, y, x, y] {
                        sync_files(s, dir.path()).unwrap();
                    }
                    let case = format!("{op}, first_a {first_a}, on_a {change_on_a}");
                    for s in [&a, &b] {
                        match op {
                            "delete" => assert!(bodies(s).is_empty(), "{case}"),
                            "retire" => assert_eq!(only(s).status, Status::Retired, "{case}"),
                            _ => assert_eq!(only(s).body, "edited", "{case}"),
                        }
                        quiet(s, dir.path());
                    }
                }
            }
        }
    }

    #[test]
    fn a_copy_written_before_a_retirement_or_deletion_elsewhere_follows_it() {
        for retire in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let [a, b] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
            gate::write(&a, &note("Same", None), Approval::Explicit).unwrap();
            gate::write(&b, &note("Same", None), Approval::Explicit).unwrap();
            sync_files(&a, dir.path()).unwrap();
            tick();
            let id = only(&a).id;
            if retire {
                a.retire(id, Some("obsolete")).unwrap();
            } else {
                a.delete(id).unwrap();
            }
            sync_files(&a, dir.path()).unwrap();
            // B syncs for the first time only now.
            for s in [&b, &a, &b] {
                sync_files(s, dir.path()).unwrap();
            }
            for s in [&a, &b] {
                if retire {
                    assert_eq!(only(s).status, Status::Retired);
                } else {
                    assert!(bodies(s).is_empty());
                }
                quiet(s, dir.path());
            }
            // Written again after that: a new note.
            tick();
            gate::write(&b, &note("Same", None), Approval::Explicit).unwrap();
            for s in [&b, &a] {
                sync_files(s, dir.path()).unwrap();
            }
            let live = |s: &Store| s.list(&ListFilter::default()).unwrap().len();
            assert_eq!((live(&a), live(&b)), (1, 1));
        }
    }

    #[test]
    fn a_copy_edited_before_its_first_sync_keeps_the_edit() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
        gate::write(&a, &note("Same", None), Approval::Explicit).unwrap();
        sync_files(&a, dir.path()).unwrap();
        tick();
        let id = gate::write(&b, &note("Same", None), Approval::Explicit)
            .unwrap()
            .id();
        tick();
        gate::edit_aliases(&b, id, &["added on B".into()], &[], false).unwrap();
        for s in [&b, &a, &b] {
            sync_files(s, dir.path()).unwrap();
        }
        for s in [&a, &b] {
            assert!(only(s).aliases.contains(&"added on B".to_string()));
            quiet(s, dir.path());
        }
    }

    #[test]
    fn a_store_restored_from_an_export_is_the_same_memories_to_sync() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b, fresh] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
        for t in ["Kept", "Deleted", "Retired"] {
            gate::write(&a, &note(t, None), Approval::Explicit).unwrap();
        }
        sync_files(&a, dir.path()).unwrap();
        tick();
        let by = |s: &Store, t: &str| {
            s.list(&ListFilter::default())
                .unwrap()
                .into_iter()
                .find(|m| m.title == t)
                .unwrap()
                .id
        };
        // Edited after its first sync: its uid stays the first version's.
        let kept = by(&a, "Kept");
        let v2 = NewMemory {
            body: "second version".into(),
            ..note("Kept", None)
        };
        store::update_memory(a.connection(), kept, &v2, store::Aliases::Replace).unwrap();
        a.connection()
            .execute(
                "UPDATE memory SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
                [],
            )
            .unwrap();
        sync_files(&a, dir.path()).unwrap();
        sync_files(&b, dir.path()).unwrap();
        let export = transfer::export(&a, true).unwrap();
        tick();
        a.delete(by(&a, "Deleted")).unwrap();
        a.retire(by(&a, "Retired"), Some("obsolete")).unwrap();
        sync_files(&a, dir.path()).unwrap();
        // A's database is lost and restored from the export.
        transfer::restore(&fresh, &export, false).unwrap();
        for s in [&fresh, &b, &fresh, &b] {
            sync_files(s, dir.path()).unwrap();
        }
        let want = vec![
            ("Kept".to_string(), "active".to_string()),
            ("Retired".into(), "retired".into()),
        ];
        for s in [&fresh, &b] {
            assert_eq!(titles(s), want);
            quiet(s, dir.path());
        }
    }

    #[test]
    fn importing_an_old_note_does_not_beat_a_later_edit_from_another_machine() {
        let dir = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        std::fs::write(
            notes.path().join("rule.md"),
            "---\nname: rule\ndescription: Rule\n---\n\nbody one\n",
        )
        .unwrap();
        tick();
        let [a, b] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
        crate::import::import_dir(&a, notes.path(), None, false).unwrap();
        sync_files(&a, dir.path()).unwrap();
        tick();
        edit_only(&a, "edited on A");
        sync_files(&a, dir.path()).unwrap();
        // B has the same, older note file and imports it before its sync.
        crate::import::import_dir(&b, notes.path(), None, false).unwrap();
        for s in [&b, &a, &b] {
            sync_files(s, dir.path()).unwrap();
        }
        for s in [&a, &b] {
            assert_eq!(only(s).body, "edited on A");
        }
    }

    #[test]
    fn a_label_changed_in_the_index_reaches_the_other_machine() {
        let dir = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        std::fs::write(
            notes.path().join("rule.md"),
            "---\nname: rule\ndescription: Rule\n---\n\nbody\n",
        )
        .unwrap();
        let index = |label: &str| {
            std::fs::write(
                notes.path().join("MEMORY.md"),
                format!("- [{label}](rule.md)\n"),
            )
            .unwrap();
        };
        index("old label");
        let [a, b] = std::array::from_fn(|_| Store::open_in_memory().unwrap());
        for s in [&a, &b] {
            crate::import::import_dir(s, notes.path(), None, false).unwrap();
            sync_files(s, dir.path()).unwrap();
        }
        // Only the label changes: the note file keeps its old time.
        tick();
        index("new label");
        assert_eq!(
            crate::import::import_dir(&a, notes.path(), None, false)
                .unwrap()
                .updated,
            1
        );
        for s in [&a, &b, &a, &b] {
            sync_files(s, dir.path()).unwrap();
        }
        for s in [&a, &b] {
            assert!(
                only(s).aliases.contains(&"new label".to_string()),
                "{:?}",
                only(s).aliases
            );
        }
    }

    #[test]
    fn an_alias_removed_on_one_machine_is_removed_on_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let (c, d) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        gate::write(&c, &note("Rule", None), Approval::Explicit).unwrap();
        sync_files(&c, dir.path()).unwrap();
        sync_files(&d, dir.path()).unwrap();
        tick();
        store::set_aliases(c.connection(), only(&c).id, &["one".into()]).unwrap();
        tick();
        store::set_aliases(d.connection(), only(&d).id, &["two".into()]).unwrap();
        for s in [&d, &c, &d, &c] {
            sync_files(s, dir.path()).unwrap();
        }
        assert_eq!(
            only(&c).aliases,
            vec!["two".to_string()],
            "the later edit, whole"
        );
        assert_eq!(only(&d).aliases, vec!["two".to_string()]);
        quiet(&c, dir.path());
        quiet(&d, dir.path());
    }

    #[test]
    fn two_versions_with_one_stamp_settle_on_one() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        gate::write(&a, &note("Rule", None), Approval::Explicit).unwrap();
        sync_files(&a, dir.path()).unwrap();
        sync_files(&b, dir.path()).unwrap();
        for (s, body) in [(&a, "version a"), (&b, "version b")] {
            s.connection()
                .execute(
                    "UPDATE memory SET body = ?1, updated_at = '2030-01-01T00:00:00.000Z'",
                    [body],
                )
                .unwrap();
        }
        for s in [&a, &b, &a, &b] {
            sync_files(s, dir.path()).unwrap();
        }
        assert_eq!(only(&a).body, only(&b).body);
        quiet(&a, dir.path());
        quiet(&b, dir.path());
    }

    #[test]
    fn a_hard_delete_reaches_every_machine_and_is_not_undone() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        let id = gate::write(&a, &note("Secret plan", None), Approval::Explicit)
            .unwrap()
            .id();
        sync_files(&a, dir.path()).unwrap();
        sync_files(&b, dir.path()).unwrap();
        tick();
        a.delete(id).unwrap();
        let r = sync_files(&a, dir.path()).unwrap();
        assert_eq!(r.created, 0, "not brought back from its own file");
        let files = json_files(dir.path());
        assert_eq!(files.len(), 1);
        assert!(is_tombstone(&files[0]));
        assert!(
            !files[0].to_string().contains("Secret plan"),
            "no content left"
        );
        assert_eq!(sync_files(&b, dir.path()).unwrap().deleted, 1);
        assert_eq!(titles(&b), Vec::<(String, String)>::new());
        quiet(&a, dir.path());
        quiet(&b, dir.path());
    }

    #[test]
    fn an_edit_made_after_a_deletion_keeps_the_memory() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        let id = gate::write(&a, &note("Rule", None), Approval::Explicit)
            .unwrap()
            .id();
        sync_files(&a, dir.path()).unwrap();
        sync_files(&b, dir.path()).unwrap();
        tick();
        a.delete(id).unwrap();
        sync_files(&a, dir.path()).unwrap();
        tick();
        store::set_aliases(b.connection(), only(&b).id, &["kept".into()]).unwrap();
        assert_eq!(sync_files(&b, dir.path()).unwrap().deleted, 0);
        assert_eq!(sync_files(&a, dir.path()).unwrap().created, 1);
        assert_eq!(only(&a).aliases, vec!["kept".to_string()]);
        quiet(&a, dir.path());
        quiet(&b, dir.path());
    }

    #[test]
    fn a_file_from_a_clock_running_ahead_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let a = Store::open_in_memory().unwrap();
        gate::write(&a, &note("Rule", None), Approval::Explicit).unwrap();
        sync_files(&a, dir.path()).unwrap();
        assert!(sync_files(&a, dir.path()).unwrap().future.is_empty());
        let b = Store::open_in_memory().unwrap();
        gate::write(&b, &note("Other", None), Approval::Explicit).unwrap();
        b.connection()
            .execute(
                "UPDATE memory SET updated_at = '2999-01-01T00:00:00.000Z'",
                [],
            )
            .unwrap();
        sync_files(&b, dir.path()).unwrap();
        assert_eq!(sync_files(&a, dir.path()).unwrap().future.len(), 1);
    }

    /// Seeded random sequences of what people do on several machines. After
    /// every sequence the machines settle and must agree; four reviews each
    /// found a new order of operations, so this tries thousands of orders.
    #[test]
    fn random_operations_on_several_machines_settle_to_one_state() {
        let seeds: u64 = std::env::var("MUISTIO_PROPERTY_SEEDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(40);
        let first: u64 = std::env::var("MUISTIO_PROPERTY_FIRST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        // Seeds that once found something, always run: 272 and 1500 found
        // machines keeping different stamps for the same memory, so a later
        // deletion could hold on one and not the other.
        for seed in [2, 189, 272, 1500].into_iter().chain(first..first + seeds) {
            run_sequence(seed, 3, 40);
        }
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn uid_of(store: &Store, id: i64) -> Option<String> {
        store
            .connection()
            .query_row("SELECT uid FROM memory WHERE id = ?1", [id], |r| r.get(0))
            .unwrap()
    }

    fn everything(store: &Store) -> Vec<Memory> {
        store
            .list(&ListFilter {
                statuses: vec![Status::Active, Status::Suspect, Status::Retired],
                limit: 10_000,
                ..ListFilter::default()
            })
            .unwrap()
    }

    /// What two machines must agree on, uid included.
    /// uid, title, body, status and aliases.
    type Row = (Option<String>, String, String, String, Vec<String>);

    fn state(store: &Store) -> Vec<Row> {
        let mut v: Vec<_> = everything(store)
            .into_iter()
            .map(|m| {
                let mut aliases = m.aliases.clone();
                aliases.sort();
                (
                    uid_of(store, m.id),
                    m.title,
                    m.body,
                    m.status.as_str().to_string(),
                    aliases,
                )
            })
            .collect();
        v.sort();
        v
    }

    fn run_sequence(seed: u64, machines: usize, steps: usize) {
        let dir = tempfile::tempdir().unwrap();
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut stores: Vec<Store> = (0..machines)
            .map(|_| Store::open_in_memory().unwrap())
            .collect();
        let mut log: Vec<String> = Vec::new();
        let mut deleted: HashMap<String, String> = HashMap::new();
        let mut retired: Vec<String> = Vec::new();
        let titles = ["Alpha", "Beta", "Gamma"];
        let bodies = ["first text", "second text"];
        for _ in 0..steps {
            let m = rng.below(machines);
            let s = &stores[m];
            let live: Vec<Memory> = everything(s)
                .into_iter()
                .filter(|x| x.status != Status::Retired)
                .collect();
            let pick = |rng: &mut Rng| live[rng.below(live.len())].clone();
            match rng.below(9) {
                0 | 1 => {
                    let title = titles[rng.below(titles.len())];
                    let keyed = rng.below(4) == 0;
                    let new = NewMemory {
                        kind: Kind::Rule,
                        title: title.into(),
                        body: bodies[rng.below(bodies.len())].into(),
                        project: None,
                        anchors: Vec::new(),
                        source_key: keyed.then(|| format!("claude-memory:{title}.md")),
                        aliases: Vec::new(),
                    };
                    log.push(format!("{m}: write {title} keyed={keyed}"));
                    let _ = gate::write(s, &new, Approval::Explicit);
                }
                2 if !live.is_empty() => {
                    let x = pick(&mut rng);
                    let body = format!("edit {}", rng.below(1000));
                    log.push(format!("{m}: edit #{} -> {body}", x.id));
                    let new = NewMemory {
                        kind: x.kind,
                        title: x.title.clone(),
                        body,
                        project: x.project.clone(),
                        anchors: Vec::new(),
                        source_key: x.source_key.clone(),
                        aliases: x.aliases.clone(),
                    };
                    store::update_memory(s.connection(), x.id, &new, store::Aliases::Replace)
                        .unwrap();
                    s.connection()
                        .execute(
                            "UPDATE memory SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
                            [x.id],
                        )
                        .unwrap();
                }
                3 if !live.is_empty() => {
                    let x = pick(&mut rng);
                    let alias = format!("a{}", rng.below(5));
                    log.push(format!("{m}: alias #{} +{alias}", x.id));
                    gate::edit_aliases(s, x.id, &[alias], &[], false).unwrap();
                }
                4 if !live.is_empty() => {
                    let x = pick(&mut rng);
                    log.push(format!("{m}: retire #{}", x.id));
                    s.retire(x.id, Some("obsolete")).unwrap();
                    if let Some(u) = uid_of(s, x.id) {
                        retired.push(u);
                    }
                }
                5 if !live.is_empty() => {
                    let x = pick(&mut rng);
                    log.push(format!("{m}: delete #{}", x.id));
                    let uid =
                        uid_of(s, x.id).or_else(|| x.source_key.as_deref().map(uid_for_source));
                    s.delete(x.id).unwrap();
                    // The deletion of this memory, with its time (a
                    // hand-written memory never synced has no uid to record).
                    if let Some(u) = uid
                        && let Some(at) = s.deleted_uids().unwrap().remove(&u)
                    {
                        // Deleted: whatever is written later is a new note.
                        retired.retain(|r| *r != u);
                        let latest = deleted.entry(u).or_default();
                        if at > *latest {
                            *latest = at;
                        }
                    }
                }
                6 => {
                    // Wipe this machine and restore it from its own export,
                    // taken right after a sync.
                    log.push(format!("{m}: sync, export, restore"));
                    sync_files(s, dir.path()).unwrap();
                    let doc = crate::transfer::export(s, true).unwrap();
                    let fresh = Store::open_in_memory().unwrap();
                    crate::transfer::restore(&fresh, &doc, false).unwrap();
                    stores[m] = fresh;
                }
                _ => {
                    log.push(format!("{m}: sync"));
                    sync_files(s, dir.path()).unwrap();
                }
            }
            tick_ms();
            if std::env::var_os("MUISTIO_PROPERTY_TRACE").is_some() {
                eprintln!("after {}", log.last().map_or("", String::as_str));
                for (i, s) in stores.iter().enumerate() {
                    for m in everything(s) {
                        let at: (String, Option<String>) = s
                            .connection()
                            .query_row(
                                "SELECT created_at, updated_at FROM memory WHERE id = ?1",
                                [m.id],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .unwrap();
                        eprintln!(
                            "  m{i} #{} {:?} {} {:?} {} {at:?}",
                            m.id,
                            uid_of(s, m.id),
                            m.title,
                            m.body,
                            m.status.as_str()
                        );
                    }
                    eprintln!("  m{i} deleted {:?}", s.deleted_uids().unwrap());
                }
            }
        }
        let trail = || format!("seed {seed}:\n{}", log.join("\n"));
        for _ in 0..3 {
            for s in &stores {
                sync_files(s, dir.path()).unwrap_or_else(|e| panic!("{e:#}\n{}", trail()));
            }
        }
        for (i, s) in stores.iter().enumerate() {
            let r = sync_files(s, dir.path()).unwrap();
            assert_eq!(
                (r.created, r.updated, r.retired, r.deleted, r.written),
                (0, 0, 0, 0, 0),
                "machine {i} not settled: {r:?}\n{}",
                trail()
            );
        }
        let first = state(&stores[0]);
        for (i, s) in stores.iter().enumerate().skip(1) {
            assert_eq!(state(s), first, "machine {i} differs from 0\n{}", trail());
        }
        for (uid, title, _, status, _) in &first {
            let Some(uid) = uid else { continue };
            // A tombstone deletes a memory everywhere unless it was changed
            // after the deletion (README).
            if let Some(at) = deleted.get(uid) {
                let stamp: String = stores[0]
                    .connection()
                    .query_row(
                        "SELECT coalesce(updated_at, created_at) FROM memory WHERE uid = ?1",
                        [uid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(
                    stamp > *at,
                    "deleted {title} ({uid}) at {at} is back, last changed {stamp}\n{}",
                    trail()
                );
            }
            if retired.contains(uid) {
                assert_eq!(
                    status,
                    "retired",
                    "retired {title} ({uid}) is active\n{}",
                    trail()
                );
            }
        }
    }

    fn tick_ms() {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}
