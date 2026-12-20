//! `muistio import-claude-mem` (and `muistio migrate`): bring durable
//! observations over from a claude-mem database (`~/.claude-mem/claude-mem.db`).
//!
//! claude-mem records an observation for nearly every tool call (tens of
//! thousands in a few months); most describe one moment of one session.
//! Importing them all would bury the memories the owner chose to keep, so
//! by default only the durable types are taken (`decision`, `gotcha`), and
//! they arrive as *events*: searchable (`muistio search`, MCP `search`), never
//! part of the session-start set, and ranked below rules, decisions and
//! facts the owner wrote. `--types` and `--kind` change that.
//!
//! The first time, a few of them (the newest with the most to say) go to the
//! approval queue instead, as decisions and rules: the owner approves the
//! ones worth keeping (`muistio serve`, `muistio approve`), and a rejected
//! one is not imported later either.
//!
//! The source database is opened read-only and never changed. Each memory's
//! source key is `claude-mem:<hash of the observation's text>`, so running
//! the import again adds only new observations, and two machines that
//! import from their own claude-mem databases never take two observations
//! for one (row ids are local to a database). The project is the git
//! repository of the files the observation touched, or else of the
//! session's working directory; a session started outside any repository
//! gives a global memory. Text goes through the gate, so private blocks and
//! secrets are removed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::gate::{self, Approval, MAX_BODY_CHARS, MAX_TITLE_CHARS, WriteOutcome};
use crate::inject::clip;
use crate::model::{Kind, NewMemory};
use crate::paths::detect_project;
use crate::store::Store;

pub const SOURCE_PREFIX: &str = "claude-mem:";
pub const DEFAULT_TYPES: &[&str] = &["decision", "gotcha"];
/// The session id the approval-queue suggestions of a migration carry.
pub const QUEUE_SESSION: &str = "claude-mem-migration";
/// An observation needs this much text to be offered in the queue.
const QUEUE_MIN_BODY: usize = 200;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub created: usize,
    pub unchanged: usize,
    /// Deleted here with `forget --hard`: left out.
    pub forgotten: usize,
    pub skipped: usize,
    /// Put in the approval queue by this run.
    pub queued: usize,
    /// Left out because a suggestion holds it (waiting, approved or
    /// rejected).
    pub in_queue: usize,
    /// The same text recorded more than once in claude-mem: taken once.
    pub repeated: usize,
    /// Memories this run writes (or would), by project; "" is global.
    pub projects: BTreeMap<String, usize>,
}

/// An observation's type as SQL: a model sometimes wrote markup after it
/// (`decision</parameter>`), which is cut off.
const TYPE_SQL: &str = "trim(CASE WHEN instr(o.type, '<') > 0 \
     THEN substr(o.type, 1, instr(o.type, '<') - 1) ELSE o.type END)";

/// Every observation type in the database, with its count, most first.
pub fn census(source: &Path) -> Result<Vec<(String, usize)>> {
    let src = open(source)?;
    let mut stmt = src
        .prepare(&format!(
            "SELECT {TYPE_SQL} AS t, count(*) FROM observations o GROUP BY t ORDER BY 2 DESC, 1"
        ))
        .context("not a claude-mem database (no observations table)")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            r.get::<_, i64>(1)? as usize,
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn open(source: &Path) -> Result<Connection> {
    Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("cannot open {} read-only", source.display()))
}

/// Body text from an observation: the narrative, then its facts (a JSON
/// list of strings in claude-mem) as bullets.
fn body_of(narrative: Option<&str>, facts: Option<&str>, text: Option<&str>) -> String {
    let mut body = narrative.unwrap_or("").trim().to_string();
    let facts: Vec<String> = facts
        .and_then(|f| serde_json::from_str::<Value>(f).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect();
    if !facts.is_empty() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(
            &facts
                .iter()
                .map(|f| format!("- {f}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if body.is_empty() {
        body = text.unwrap_or("").trim().to_string();
    }
    body
}

/// Paths in a claude-mem file list: a JSON array of strings, or nothing.
fn paths_of(list: Option<&str>) -> Vec<String> {
    list.and_then(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .filter(|s| !s.trim().is_empty())
        .collect()
}

/// The nearest git repository at or above `path` (its root, and its
/// project key), or `None` outside any. Answers are kept per directory:
/// thousands of observations name the same few.
fn repo_of(path: &Path, cache: &mut Cache) -> Option<(PathBuf, String)> {
    // Only an absolute path names a place: anything else would be read
    // from the folder the command runs in.
    if !path.is_absolute() {
        return None;
    }
    let start = if path.is_dir() { path } else { path.parent()? };
    if let Some(known) = cache.get(start) {
        return known.clone();
    }
    let found = start
        .ancestors()
        .find(|d| d.join(".git").exists())
        .map(|root| (root.to_path_buf(), detect_project(root)));
    cache.insert(start.to_path_buf(), found.clone());
    found
}

type Cache = HashMap<PathBuf, Option<(PathBuf, String)>>;

/// The repositories a session touched by absolute path: where its relative
/// paths (`docs/plan.md`, written from a session started elsewhere) live.
fn session_repos(paths: &[PathBuf], cache: &mut Cache) -> Vec<(PathBuf, String)> {
    let mut repos: Vec<(PathBuf, String)> = Vec::new();
    for p in paths {
        if let Some(repo) = repo_of(p, cache)
            && !repos.contains(&repo)
        {
            repos.push(repo);
        }
    }
    repos
}

/// A path as claude-mem stored it, read for this system: on Windows, a
/// Git Bash path (`/c/Users/x`) names drive C.
fn native(path: &str) -> PathBuf {
    let b = path.as_bytes();
    if cfg!(windows) && b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
        return PathBuf::from(format!("{}:{}", b[1] as char, &path[2..]));
    }
    PathBuf::from(path)
}

/// Whether `path` is relative to some folder: no drive and no root (a
/// rooted path that is not absolute, like `\x` on Windows, is neither
/// relative nor absolute, and names no repository).
fn relative(path: &Path) -> bool {
    !path.has_root() && !matches!(path.components().next(), Some(Component::Prefix(_)))
}

/// The one repository of `repos` that holds `relative`, or failing that
/// the one that holds its first folder; `None` when none or several do.
fn holder(relative: &Path, repos: &[(PathBuf, String)]) -> Option<String> {
    let relative: PathBuf = relative
        .components()
        .skip_while(|c| matches!(c, Component::CurDir))
        .collect();
    let relative = relative.as_path();
    let Some(Component::Normal(first)) = relative.components().next() else {
        return None;
    };
    let only = |test: &dyn Fn(&Path) -> bool| {
        let mut found = repos.iter().filter(|(root, _)| test(root));
        let one = found.next()?;
        found.next().is_none().then(|| one.1.clone())
    };
    let whole = repos.iter().any(|(root, _)| root.join(relative).exists());
    if whole {
        only(&|root| root.join(relative).exists())
    } else {
        only(&|root| root.join(first).exists())
    }
}

struct Observation {
    obs_type: String,
    title: String,
    body: String,
    key: String,
    project: Option<String>,
    /// When claude-mem recorded it, in Muistio's time format.
    at: Option<String>,
}

fn has_column(src: &Connection, table: &str, column: &str) -> bool {
    src.prepare(&format!("SELECT {column} FROM {table} LIMIT 0"))
        .is_ok()
}

/// Read the observations of `types`, oldest first. `limit` keeps the newest
/// that many (0: all).
fn read(source: &Path, types: &[String], limit: usize) -> Result<Vec<Observation>> {
    let src = open(source)?;
    let placeholders = (1..=types.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(",");
    // Older claude-mem databases lack some of these: read what is there.
    let column = |table: &str, column: &str, sql: &'static str| {
        if has_column(&src, table, column) {
            sql
        } else {
            "NULL"
        }
    };
    let files_modified = column("observations", "files_modified", "o.files_modified");
    let session = column("observations", "memory_session_id", "o.memory_session_id");
    let recorded = column(
        "observations",
        "created_at_epoch",
        "strftime('%Y-%m-%dT%H:%M:%fZ', o.created_at_epoch / 1000.0, 'unixepoch')",
    );
    let with_sessions =
        session != "NULL" && has_column(&src, "sdk_sessions", "memory_session_id, cwd");
    let (cwd, join) = if with_sessions {
        (
            "s.cwd",
            "LEFT JOIN sdk_sessions s ON s.memory_session_id = o.memory_session_id",
        )
    } else {
        ("NULL", "")
    };
    let sql = format!(
        "SELECT o.id, {TYPE_SQL}, o.title, o.subtitle, o.narrative, o.facts, o.text, {cwd}, \
         {files_modified}, {session}, {recorded} FROM observations o {join} \
         WHERE {TYPE_SQL} IN ({placeholders}) ORDER BY o.id DESC{}",
        if limit > 0 {
            format!(" LIMIT {limit}")
        } else {
            String::new()
        }
    );
    let mut stmt = src
        .prepare(&sql)
        .context("not a claude-mem database (no observations table)")?;
    type Row = (
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = stmt
        .query_map(rusqlite::params_from_iter(types), |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    // The file lists in one pass: each observation's own, and the absolute
    // paths each session touched (any type), for its relative ones.
    let wanted: HashSet<i64> = rows.iter().map(|r| r.0).collect();
    let mut listed: HashMap<i64, Vec<String>> = HashMap::new();
    let mut touched: HashMap<String, Vec<PathBuf>> = HashMap::new();
    if has_column(&src, "observation_files", "observation_id, path") {
        let mut stmt = src.prepare(&format!(
            "SELECT f.observation_id, {session}, f.path FROM observation_files f \
             JOIN observations o ON o.id = f.observation_id WHERE f.path IS NOT NULL"
        ))?;
        let mut q = stmt.query([])?;
        let mut seen: HashSet<(String, PathBuf)> = HashSet::new();
        while let Some(r) = q.next()? {
            let (id, session, path): (i64, Option<String>, String) =
                (r.get(0)?, r.get(1)?, r.get(2)?);
            let p = native(&path);
            if let Some(session) = session
                && !relative(&p)
                && seen.insert((session.clone(), p.clone()))
            {
                touched.entry(session).or_default().push(p);
            }
            if wanted.contains(&id) {
                listed.entry(id).or_default().push(path);
            }
        }
    }
    let mut cache: Cache = HashMap::new();
    let mut sessions: HashMap<String, Vec<(PathBuf, String)>> = HashMap::new();
    let mut out = Vec::with_capacity(rows.len());
    // Oldest first, so ids in Muistio follow claude-mem's order.
    for (id, obs_type, title, subtitle, narrative, facts, text, cwd, modified, session, at) in
        rows.into_iter().rev()
    {
        let key = format!(
            "{SOURCE_PREFIX}{}",
            crate::sync::hash_hex(
                [
                    obs_type.as_str(),
                    title.as_deref().unwrap_or(""),
                    subtitle.as_deref().unwrap_or(""),
                    narrative.as_deref().unwrap_or(""),
                    facts.as_deref().unwrap_or(""),
                    text.as_deref().unwrap_or(""),
                ]
                .join("\u{1f}")
                .as_bytes()
            )
        );
        let mut title = title.unwrap_or_default().trim().to_string();
        if let Some(sub) = subtitle.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            title = format!("{title}: {sub}");
        }
        let body = body_of(narrative.as_deref(), facts.as_deref(), text.as_deref());
        if title.is_empty() {
            title = clip(&body, 120);
        }
        let mut files = paths_of(modified.as_deref());
        files.extend(listed.remove(&id).unwrap_or_default());
        let cwd = cwd.filter(|c| !c.trim().is_empty()).map(PathBuf::from);
        let files: Vec<PathBuf> = files.iter().map(|f| native(f)).collect();
        // An absolute path names its repository; a relative one is looked
        // up in the session's working directory, then in the repositories
        // the session touched by absolute path.
        let mut project = files
            .iter()
            .filter_map(|f| match (&cwd, relative(f)) {
                (Some(c), true) => Some(c.join(f)),
                (None, true) => None,
                _ => Some(f.clone()),
            })
            .find_map(|f| repo_of(&f, &mut cache).map(|r| r.1));
        if project.is_none()
            && let Some(session) = session.as_deref()
            && files.iter().any(|f| relative(f))
        {
            if !sessions.contains_key(session) {
                let repos = session_repos(
                    touched.get(session).map_or(&[][..], Vec::as_slice),
                    &mut cache,
                );
                sessions.insert(session.to_string(), repos);
            }
            let repos = &sessions[session];
            project = files
                .iter()
                .filter(|f| relative(f))
                .find_map(|f| holder(f, repos));
        }
        let project = project.or_else(|| {
            cwd.as_deref()
                .and_then(|c| repo_of(c, &mut cache).map(|r| r.1))
        });
        out.push(Observation {
            obs_type,
            title,
            body,
            key,
            project,
            at,
        });
    }
    Ok(out)
}

/// The kind an observation of this type gets in the approval queue.
fn queue_kind(obs_type: &str) -> Kind {
    if obs_type == "decision" {
        Kind::Decision
    } else {
        Kind::Rule
    }
}

/// Import observations of `types` from the claude-mem database at `source`.
/// `limit` caps how many are read (newest first); 0 means all. On the first
/// run (no suggestion of an earlier migration exists), the newest `queue`
/// observations with enough text go to the approval queue instead.
pub fn import(
    store: &Store,
    source: &Path,
    types: &[String],
    kind: Kind,
    limit: usize,
    queue: usize,
    dry_run: bool,
) -> Result<Report> {
    let mut all = read(source, types, limit)?;
    let mut report = Report::default();
    // The same text recorded twice is one observation.
    let mut keys = HashSet::new();
    all.retain(|o| {
        let first = keys.insert(o.key.clone());
        report.repeated += usize::from(!first);
        first
    });
    let memory = |o: &Observation| NewMemory {
        kind,
        title: clip(&o.title, MAX_TITLE_CHARS),
        // Cut by characters only: `clip` would also fold the line breaks.
        body: o.body.chars().take(MAX_BODY_CHARS).collect(),
        project: o.project.clone(),
        anchors: Vec::new(),
        source_key: Some(o.key.clone()),
        aliases: vec![format!("claude-mem {}", o.obs_type)],
    };
    // Already decided here: in the store (imported, approved, or synced in
    // from a machine that did either), deleted for good (or rejected, here
    // or on a synced machine), or offered in the queue before.
    let settled = |o: &Observation| -> Result<Option<Settled>> {
        Ok(if store.deleted_source(&o.key)?.is_some() {
            Some(Settled::Deleted)
        } else if store.has_source(&o.key)? {
            Some(Settled::Here)
        } else if store.suggested_body(&gate::sanitize(&memory(o)).body)? {
            Some(Settled::Offered)
        } else {
            None
        })
    };
    let mut to_queue: HashSet<usize> = HashSet::new();
    let mut bodies = HashSet::new();
    if queue > 0 && !store.suggested_in_session(QUEUE_SESSION)? {
        let mut titles = HashSet::new();
        for (i, o) in all.iter().enumerate().rev() {
            if to_queue.len() == queue {
                break;
            }
            // Two picks with one body would be one suggestion: the queue
            // keys suggestions by their text.
            if !o.title.is_empty()
                && o.body.chars().count() >= QUEUE_MIN_BODY
                && settled(o)?.is_none()
                && titles.insert(crate::lexicon::fold(&o.title))
                && bodies.insert(crate::store::text_key(&gate::sanitize(&memory(o)).body))
            {
                to_queue.insert(i);
            }
        }
    }
    for (i, o) in all.iter().enumerate() {
        if o.title.is_empty() {
            report.skipped += 1;
            continue;
        }
        // An observation never changes (its key is its text): one already
        // here is left as it is, even approved and edited since.
        // (The queue picks were checked above; nothing has written since.)
        match settled(o)? {
            Some(Settled::Deleted) => {
                report.forgotten += 1;
                continue;
            }
            Some(Settled::Here) => {
                report.unchanged += 1;
                continue;
            }
            Some(Settled::Offered) => {
                report.in_queue += 1;
                continue;
            }
            None => {}
        }
        let new = memory(o);
        // Another observation with this text is offered by this run: the
        // queue holds it once (a dry run counts it as the run would).
        if !to_queue.contains(&i)
            && bodies.contains(&crate::store::text_key(&gate::sanitize(&new).body))
        {
            report.in_queue += 1;
            continue;
        }
        if to_queue.contains(&i) {
            // The suggestion keeps the observation's key: approved, the
            // memory takes it; rejected, the key is kept as deleted.
            let offer = NewMemory {
                kind: queue_kind(&o.obs_type),
                aliases: Vec::new(),
                ..new
            };
            let fresh = if dry_run {
                gate::preview(store, &offer).is_ok()
            } else {
                gate::suggest(store, &offer, Some(QUEUE_SESSION))?.is_some()
            };
            if fresh {
                report.queued += 1;
                *report
                    .projects
                    .entry(o.project.clone().unwrap_or_default())
                    .or_default() += 1;
            } else {
                report.skipped += 1;
            }
            continue;
        }
        let outcome = if dry_run {
            gate::preview(store, &new)
        } else {
            gate::write(store, &new, Approval::Explicit)
        };
        match outcome {
            Ok(WriteOutcome::Created(id)) => {
                // An event happened when claude-mem recorded it. Dated so, an
                // import never outranks what the owner decided meanwhile on
                // another machine (sync keeps the later of two records).
                if !dry_run && let Some(at) = &o.at {
                    store.backdate(id, at)?;
                }
                report.created += 1;
                *report
                    .projects
                    .entry(o.project.clone().unwrap_or_default())
                    .or_default() += 1;
            }
            Ok(_) => report.unchanged += 1,
            Err(_) => report.skipped += 1,
        }
    }
    Ok(report)
}

/// Why an observation is not brought in again.
enum Settled {
    Deleted,
    Here,
    Offered,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_claude_mem(path: &Path) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE sdk_sessions (memory_session_id TEXT, cwd TEXT);
             CREATE TABLE observations (id INTEGER PRIMARY KEY, memory_session_id TEXT, type TEXT,
               title TEXT, subtitle TEXT, narrative TEXT, facts TEXT, text TEXT);
             INSERT INTO sdk_sessions VALUES ('m1', '/work/app');
             INSERT INTO observations VALUES
               (1, 'm1', 'discovery', 'Read a file', NULL, 'n', NULL, NULL),
               (2, 'm1', 'decision', 'Use one rates file', 'single source', 'Because two drifted.',
                '[\"rates.rs holds every VAT rate\", \"\"]', NULL),
               (3, 'm1', 'gotcha', 'Token in env', NULL, 'PASSWORD=Tr0ub4dor&3 was pasted', NULL, NULL),
               (4, 'mX', 'decision', '', NULL, NULL, NULL, 'Only text here');",
        )
        .unwrap();
    }

    #[test]
    fn imports_durable_types_as_events_once_and_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("claude-mem.db");
        fake_claude_mem(&src);
        let before = std::fs::read(&src).unwrap();
        let store = Store::open_in_memory().unwrap();
        let types: Vec<String> = DEFAULT_TYPES.iter().map(|s| s.to_string()).collect();

        let dry = import(&store, &src, &types, Kind::Event, 0, 0, true).unwrap();
        assert_eq!((dry.created, dry.unchanged, dry.skipped), (3, 0, 0));
        assert_eq!(store.doctor().unwrap().memory_count, 0);

        let r = import(&store, &src, &types, Kind::Event, 0, 0, false).unwrap();
        assert_eq!((r.created, r.unchanged, r.skipped), (3, 0, 0));
        let again = import(&store, &src, &types, Kind::Event, 0, 0, false).unwrap();
        assert_eq!((again.created, again.unchanged), (0, 3), "idempotent");
        assert_eq!(std::fs::read(&src).unwrap(), before, "source untouched");

        let all = store.list(&crate::store::ListFilter::default()).unwrap();
        let by_title = |t: &str| all.iter().find(|m| m.title.starts_with(t)).unwrap();
        let d = by_title("Use one rates file");
        assert_eq!(d.title, "Use one rates file: single source");
        assert_eq!(
            d.body,
            "Because two drifted.\n\n- rates.rs holds every VAT rate"
        );
        assert_eq!(d.kind, Kind::Event);
        assert!(
            d.source_key.as_deref().unwrap().starts_with(SOURCE_PREFIX),
            "{:?}",
            d.source_key
        );
        // `/work/app` is no git repository: a session there gives no project.
        assert_eq!(d.project, None);
        assert_eq!(d.aliases, vec!["claude-mem decision".to_string()]);
        assert!(by_title("Token in env").body.contains("[REDACTED:secret]"));
        let orphan = by_title("Only text here");
        assert_eq!(orphan.project, None, "no session: global");
        assert_eq!(census(&src).unwrap()[0], ("decision".to_string(), 2));
        assert!(
            !all.iter().any(|m| m.title == "Read a file"),
            "discovery is not durable"
        );
    }

    #[test]
    fn a_database_that_is_not_claude_mem_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("x.db");
        Connection::open(&other)
            .unwrap()
            .execute_batch("CREATE TABLE t (a);")
            .unwrap();
        let store = Store::open_in_memory().unwrap();
        let err = import(
            &store,
            &other,
            &["decision".into()],
            Kind::Event,
            0,
            0,
            false,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("not a claude-mem database"),
            "{err:#}"
        );
    }

    /// A claude-mem database of the newer shape: file lists per observation.
    fn newer_claude_mem(path: &Path, rows: &[(i64, &str, &str, &str, &str)]) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE sdk_sessions (memory_session_id TEXT, cwd TEXT);
             CREATE TABLE observations (id INTEGER PRIMARY KEY, memory_session_id TEXT, type TEXT,
               title TEXT, subtitle TEXT, narrative TEXT, facts TEXT, text TEXT, files_modified TEXT,
               created_at_epoch INTEGER DEFAULT 1700000000000);
             CREATE TABLE observation_files (path TEXT, observation_id INTEGER);",
        )
        .unwrap();
        for (id, session, obs_type, title, narrative) in rows {
            c.execute(
                "INSERT INTO observations (id, memory_session_id, type, title, subtitle, narrative, facts, text, files_modified) VALUES (?1, ?2, ?3, ?4, NULL, ?5, NULL, NULL, NULL)",
                rusqlite::params![id, session, obs_type, title, narrative],
            )
            .unwrap();
        }
    }

    fn types() -> Vec<String> {
        DEFAULT_TYPES.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn two_machines_with_the_same_row_ids_keep_both_observations() {
        // Row ids are local to one claude-mem database: two machines' row 1
        // are different observations, and sync must not take one for the
        // other.
        let dir = tempfile::tempdir().unwrap();
        let (a_src, b_src) = (dir.path().join("a.db"), dir.path().join("b.db"));
        newer_claude_mem(
            &a_src,
            &[(1, "s", "decision", "Use Postgres for the ledger", "n")],
        );
        newer_claude_mem(
            &b_src,
            &[(1, "s", "decision", "Deploys wait for Monday", "n")],
        );
        let (a, b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        import(&a, &a_src, &types(), Kind::Event, 0, 0, false).unwrap();
        import(&b, &b_src, &types(), Kind::Event, 0, 0, false).unwrap();
        let folder = dir.path().join("sync");
        for _ in 0..2 {
            crate::sync::sync(&a, &folder).unwrap();
            crate::sync::sync(&b, &folder).unwrap();
        }
        for store in [&a, &b] {
            let mut titles: Vec<String> = store
                .list(&crate::store::ListFilter::default())
                .unwrap()
                .into_iter()
                .map(|m| m.title)
                .collect();
            titles.sort();
            assert_eq!(
                titles,
                ["Deploys wait for Monday", "Use Postgres for the ledger"]
            );
        }
        // The same observation imported on both is one memory.
        let c = Store::open_in_memory().unwrap();
        import(&c, &a_src, &types(), Kind::Event, 0, 0, false).unwrap();
        let key = |s: &Store| {
            s.list(&crate::store::ListFilter::default())
                .unwrap()
                .into_iter()
                .find(|m| m.title == "Use Postgres for the ledger")
                .unwrap()
                .source_key
        };
        assert_eq!(key(&c), key(&a));
    }

    #[test]
    fn the_project_comes_from_the_repository_of_the_files_touched() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("work").join("shop");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let src = dir.path().join("cm.db");
        newer_claude_mem(
            &src,
            &[
                (1, "s", "decision", "Prices in cents", "n"),
                (2, "s", "decision", "Listed file only", "n"),
                (3, "s", "decision", "Nothing touched", "n"),
            ],
        );
        let c = Connection::open(&src).unwrap();
        // The session ran in the home folder, which is no repository.
        c.execute(
            "INSERT INTO sdk_sessions VALUES ('s', ?1)",
            [home.to_string_lossy()],
        )
        .unwrap();
        let file = repo.join("src").join("price.rs");
        c.execute(
            "UPDATE observations SET files_modified = ?1 WHERE id = 1",
            [serde_json::json!([file.to_string_lossy()]).to_string()],
        )
        .unwrap();
        // A file that no longer exists still names its repository.
        c.execute(
            "INSERT INTO observation_files VALUES (?1, 2)",
            [repo.join("gone.rs").to_string_lossy()],
        )
        .unwrap();
        drop(c);
        let store = Store::open_in_memory().unwrap();
        let r = import(&store, &src, &types(), Kind::Event, 0, 0, false).unwrap();
        let shop = detect_project(&repo);
        assert_eq!(r.projects.get(&shop), Some(&2), "{:?}", r.projects);
        assert_eq!(r.projects.get(""), Some(&1));
        let all = store.list(&crate::store::ListFilter::default()).unwrap();
        let project = |t: &str| all.iter().find(|m| m.title == t).unwrap().project.clone();
        assert_eq!(project("Prices in cents").as_deref(), Some(shop.as_str()));
        assert_eq!(project("Listed file only").as_deref(), Some(shop.as_str()));
        assert_eq!(project("Nothing touched"), None, "home folder: global");
    }

    #[test]
    fn the_first_migration_offers_a_few_for_approval_and_never_imports_them_twice() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cm.db");
        let long = "Because the totals drifted when two files held rates. ".repeat(5);
        newer_claude_mem(
            &src,
            &[
                (1, "s", "decision", "Oldest long decision", &long),
                (2, "s", "gotcha", "Short gotcha", "too short to offer"),
                (
                    3,
                    "s",
                    "decision",
                    "Middle long decision",
                    &format!("{long} middle"),
                ),
                (
                    4,
                    "s",
                    "gotcha",
                    "Newest long gotcha",
                    &format!("{long} newest"),
                ),
            ],
        );
        let store = Store::open_in_memory().unwrap();
        let dry = import(&store, &src, &types(), Kind::Event, 0, 2, true).unwrap();
        assert_eq!((dry.queued, dry.created), (2, 2));
        assert!(
            store
                .suggestions(crate::model::SuggestionStatus::Pending)
                .unwrap()
                .is_empty()
        );

        let r = import(&store, &src, &types(), Kind::Event, 0, 2, false).unwrap();
        assert_eq!((r.queued, r.created), (2, 2), "{r:?}");
        let pending = store
            .suggestions(crate::model::SuggestionStatus::Pending)
            .unwrap();
        let mut offered: Vec<(String, Kind)> =
            pending.iter().map(|s| (s.title.clone(), s.kind)).collect();
        offered.sort();
        assert_eq!(
            offered,
            [
                ("Middle long decision".to_string(), Kind::Decision),
                ("Newest long gotcha".to_string(), Kind::Rule)
            ]
        );
        let events: Vec<String> = store
            .list(&crate::store::ListFilter::default())
            .unwrap()
            .into_iter()
            .map(|m| m.title)
            .collect();
        assert!(
            !events
                .iter()
                .any(|t| t.contains("Middle") || t.contains("Newest"))
        );

        // One approved, one rejected: neither comes back as an event, and
        // no second batch is offered.
        let approve = pending
            .iter()
            .find(|s| s.kind == Kind::Decision)
            .unwrap()
            .id;
        let reject = pending.iter().find(|s| s.kind == Kind::Rule).unwrap().id;
        gate::approve(&store, approve, gate::ApproveEdits::default()).unwrap();
        store.reject_suggestion(reject).unwrap();
        let again = import(&store, &src, &types(), Kind::Event, 0, 2, false).unwrap();
        // The approved one is a memory with the observation's key now; the
        // rejected one's key is kept as deleted.
        assert_eq!(
            (
                again.queued,
                again.created,
                again.unchanged,
                again.forgotten
            ),
            (0, 0, 3, 1),
            "{again:?}"
        );
    }

    #[test]
    fn a_relative_path_is_found_in_the_repository_its_session_worked_in() {
        let dir = tempfile::tempdir().unwrap();
        let shop = dir.path().join("shop");
        let blog = dir.path().join("blog");
        for repo in [&shop, &blog] {
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            std::fs::create_dir_all(repo.join("docs")).unwrap();
        }
        std::fs::create_dir_all(shop.join("packages")).unwrap();
        let src = dir.path().join("cm.db");
        newer_claude_mem(
            &src,
            &[
                (1, "one", "discovery", "Read the shop config", "n"),
                (2, "one", "decision", "Packages share one lint config", "n"),
                (3, "two", "discovery", "Read both", "n"),
                (4, "two", "decision", "Docs are written in English", "n"),
            ],
        );
        let c = Connection::open(&src).unwrap();
        let add = |path: String, id: i64| {
            c.execute(
                "INSERT INTO observation_files VALUES (?1, ?2)",
                rusqlite::params![path, id],
            )
            .unwrap();
        };
        // Session one touched only the shop by absolute path.
        add(shop.join("app.rs").to_string_lossy().to_string(), 1);
        add("packages/lint.json".into(), 2);
        // Session two touched both, and both have a docs folder.
        add(shop.join("x.rs").to_string_lossy().to_string(), 3);
        add(blog.join("y.md").to_string_lossy().to_string(), 3);
        add("docs/style.md".into(), 4);
        // A file only the blog has decides between the two.
        std::fs::write(blog.join("docs").join("zebra-guide.md"), "x").unwrap();
        c.execute(
            "INSERT INTO observations (id, memory_session_id, type, title, subtitle, narrative, facts, text, files_modified) VALUES (5, 'two', 'decision', 'Voice guide is short', NULL, 'n', NULL, NULL, NULL)",
            [],
        )
        .unwrap();
        add("docs/zebra-guide.md".into(), 5);
        drop(c);
        let store = Store::open_in_memory().unwrap();
        import(&store, &src, &types(), Kind::Event, 0, 0, false).unwrap();
        let all = store.list(&crate::store::ListFilter::default()).unwrap();
        let project = |t: &str| all.iter().find(|m| m.title == t).unwrap().project.clone();
        assert_eq!(
            project("Packages share one lint config").as_deref(),
            Some(detect_project(&shop).as_str())
        );
        assert_eq!(
            project("Docs are written in English"),
            None,
            "two repositories hold docs: no guess"
        );
        assert_eq!(
            project("Voice guide is short").as_deref(),
            Some(detect_project(&blog).as_str())
        );
    }

    fn long(text: &str) -> String {
        format!(
            "{text}. {}",
            "The reasoning is written out at length here. ".repeat(6)
        )
    }

    fn titles(store: &Store) -> Vec<(String, Kind)> {
        let mut all: Vec<(String, Kind)> = store
            .list(&crate::store::ListFilter::default())
            .unwrap()
            .into_iter()
            .map(|m| (m.title, m.kind))
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    #[test]
    fn an_approval_or_rejection_on_one_machine_holds_on_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cm.db");
        newer_claude_mem(
            &src,
            &[
                (
                    1,
                    "s",
                    "decision",
                    "Keep the ledger in Postgres",
                    &long("keep"),
                ),
                (2, "s", "decision", "Ship on Fridays", &long("ship")),
            ],
        );
        let a = Store::open_in_memory().unwrap();
        import(&a, &src, &types(), Kind::Event, 0, 2, false).unwrap();
        let pending = a
            .suggestions(crate::model::SuggestionStatus::Pending)
            .unwrap();
        assert_eq!(pending.len(), 2);
        for s in &pending {
            if s.title == "Keep the ledger in Postgres" {
                gate::approve(&a, s.id, gate::ApproveEdits::default()).unwrap();
            } else {
                assert!(a.reject_suggestion(s.id).unwrap());
            }
        }
        let folder = dir.path().join("sync");
        let (b, c) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        for _ in 0..2 {
            for s in [&a, &b, &c] {
                crate::sync::sync(s, &folder).unwrap();
            }
        }
        // B migrates from the same observations: nothing is offered again,
        // and the rejected one does not come in as an event.
        let r = import(&b, &src, &types(), Kind::Event, 0, 2, false).unwrap();
        assert_eq!(
            (r.queued, r.created, r.unchanged, r.forgotten),
            (0, 0, 1, 1)
        );
        // C imports without the queue: the same.
        let r = import(&c, &src, &types(), Kind::Event, 0, 0, false).unwrap();
        assert_eq!((r.created, r.unchanged, r.forgotten), (0, 1, 1));
        for s in [&a, &b, &c] {
            crate::sync::sync(s, &folder).unwrap();
        }
        for s in [&a, &b, &c] {
            assert_eq!(
                titles(s),
                [("Keep the ledger in Postgres".to_string(), Kind::Decision)]
            );
        }
        // A rerun on A leaves the approved memory as the owner made it.
        let r = import(&a, &src, &types(), Kind::Event, 0, 0, false).unwrap();
        assert_eq!((r.created, r.unchanged), (0, 1));
        assert_eq!(titles(&a)[0].1, Kind::Decision);
    }

    #[test]
    fn a_dry_run_counts_what_the_run_does_when_a_text_was_offered_already() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cm.db");
        let body = long("same words");
        newer_claude_mem(
            &src,
            &[
                (1, "s", "decision", "Old title for it", &body),
                (2, "s", "decision", "Newer title for it", &body),
                (3, "s", "decision", "A different choice", &long("other")),
                (4, "s", "decision", "Hook saw this too", &long("hook")),
            ],
        );
        let store = Store::open_in_memory().unwrap();
        // A hook offered the fourth one's text earlier.
        let hook = gate::sanitize(&NewMemory {
            kind: Kind::Rule,
            title: "x".into(),
            body: long("hook"),
            project: None,
            anchors: Vec::new(),
            source_key: None,
            aliases: Vec::new(),
        });
        gate::suggest(&store, &hook, Some("a session"))
            .unwrap()
            .unwrap();
        let dry = import(&store, &src, &types(), Kind::Event, 0, 5, true).unwrap();
        let done = import(&store, &src, &types(), Kind::Event, 0, 5, false).unwrap();
        let counts = |r: &Report| (r.queued, r.created, r.in_queue, r.skipped);
        assert_eq!(counts(&dry), counts(&done));
        assert_eq!(counts(&done), (2, 0, 2, 0));
        let total = done.queued + done.created + done.in_queue + done.skipped + done.unchanged;
        assert_eq!(total, 4, "every observation is counted somewhere");
    }

    #[test]
    fn a_missing_path_or_sessions_table_is_read_around() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cm.db");
        let c = Connection::open(&src).unwrap();
        c.execute_batch(
            "CREATE TABLE observations (id INTEGER PRIMARY KEY, memory_session_id TEXT, type TEXT,
               title TEXT, subtitle TEXT, narrative TEXT, facts TEXT, text TEXT, files_modified TEXT);
             CREATE TABLE observation_files (path TEXT, observation_id INTEGER);
             INSERT INTO observations VALUES (1, 's', 'decision', 'Pin the toolchain', NULL, 'n', NULL, NULL, 'not json');
             INSERT INTO observation_files VALUES (NULL, 1);",
        )
        .unwrap();
        drop(c);
        let store = Store::open_in_memory().unwrap();
        let r = import(&store, &src, &types(), Kind::Event, 0, 0, false).unwrap();
        assert_eq!(r.created, 1);
    }

    #[test]
    fn paths_from_git_bash_and_rooted_paths_are_not_relative() {
        assert!(relative(Path::new("docs/plan.md")));
        assert!(!relative(Path::new("/docs/plan.md")));
        assert!(relative(Path::new("./docs")));
        assert!(relative(Path::new("../docs")));
        if cfg!(windows) {
            assert_eq!(native("/c/Users/x"), PathBuf::from("c:/Users/x"));
            assert!(!relative(Path::new(r"\docs")));
            assert!(holder(Path::new(r"\x"), &[(PathBuf::from("C:/r"), "r".into())]).is_none());
        } else {
            assert_eq!(native("/c/Users/x"), PathBuf::from("/c/Users/x"));
        }
    }

    #[test]
    fn where_the_command_runs_does_not_decide_a_project() {
        // Tests run in this crate's folder, inside a git repository: a path
        // relative to nothing must not be read against it.
        assert!(Path::new(".git").exists() || Path::new("../.git").exists());
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cm.db");
        newer_claude_mem(&src, &[(1, "s", "decision", "Keep one lint config", "n")]);
        let c = Connection::open(&src).unwrap();
        c.execute(
            "INSERT INTO observation_files VALUES ('./src/lib.rs', 1)",
            [],
        )
        .unwrap();
        // A session directory that names no folder either.
        c.execute("INSERT INTO sdk_sessions VALUES ('s', '.')", [])
            .unwrap();
        drop(c);
        let store = Store::open_in_memory().unwrap();
        import(&store, &src, &types(), Kind::Event, 0, 0, false).unwrap();
        let all = store.list(&crate::store::ListFilter::default()).unwrap();
        assert_eq!(all[0].project, None);
    }

    #[test]
    fn a_decision_holds_against_an_import_made_before_the_sync_arrived() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cm.db");
        newer_claude_mem(
            &src,
            &[
                (
                    1,
                    "s",
                    "decision",
                    "Keep the ledger in Postgres",
                    &long("keep"),
                ),
                (2, "s", "decision", "Ship on Fridays", &long("ship")),
            ],
        );
        let (a, c) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        // A decides; then C, knowing nothing of it, imports both as events
        // (later than A's decisions).
        import(&a, &src, &types(), Kind::Event, 0, 2, false).unwrap();
        for s in a
            .suggestions(crate::model::SuggestionStatus::Pending)
            .unwrap()
        {
            if s.title == "Keep the ledger in Postgres" {
                gate::approve(&a, s.id, gate::ApproveEdits::default()).unwrap();
            } else {
                assert!(a.reject_suggestion(s.id).unwrap());
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        import(&c, &src, &types(), Kind::Event, 0, 0, false).unwrap();
        let folder = dir.path().join("sync");
        for _ in 0..2 {
            for s in [&c, &a] {
                crate::sync::sync(s, &folder).unwrap();
            }
        }
        for s in [&a, &c] {
            assert_eq!(
                titles(s),
                [("Keep the ledger in Postgres".to_string(), Kind::Decision)]
            );
        }
    }

    #[test]
    fn a_suggestion_decided_on_another_machine_stops_waiting_here() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cm.db");
        newer_claude_mem(
            &src,
            &[
                (
                    1,
                    "s",
                    "decision",
                    "Keep the ledger in Postgres",
                    &long("keep"),
                ),
                (2, "s", "decision", "Ship on Fridays", &long("ship")),
            ],
        );
        let (a, b) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        // Both machines migrate before either syncs: both offer the two.
        import(&a, &src, &types(), Kind::Event, 0, 2, false).unwrap();
        import(&b, &src, &types(), Kind::Event, 0, 2, false).unwrap();
        let pending = |s: &Store| {
            s.suggestions(crate::model::SuggestionStatus::Pending)
                .unwrap()
        };
        for s in pending(&a) {
            if s.title == "Keep the ledger in Postgres" {
                gate::approve(&a, s.id, gate::ApproveEdits::default()).unwrap();
            } else {
                assert!(a.reject_suggestion(s.id).unwrap());
            }
        }
        let folder = dir.path().join("sync");
        for _ in 0..2 {
            for s in [&a, &b] {
                crate::sync::sync(s, &folder).unwrap();
            }
        }
        assert!(pending(&b).is_empty());
        let rejected = b
            .suggestions(crate::model::SuggestionStatus::Rejected)
            .unwrap();
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].title, "Ship on Fridays");
        assert_eq!(
            titles(&b),
            [("Keep the ledger in Postgres".to_string(), Kind::Decision)]
        );
    }

    #[test]
    fn an_event_imported_elsewhere_does_not_approve_a_suggestion_here() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cm.db");
        newer_claude_mem(
            &src,
            &[(
                1,
                "s",
                "decision",
                "Keep the ledger in Postgres",
                &long("keep"),
            )],
        );
        let (a, c) = (
            Store::open_in_memory().unwrap(),
            Store::open_in_memory().unwrap(),
        );
        import(&a, &src, &types(), Kind::Event, 0, 1, false).unwrap();
        import(&c, &src, &types(), Kind::Event, 0, 0, false).unwrap();
        let folder = dir.path().join("sync");
        for _ in 0..2 {
            for s in [&a, &c] {
                crate::sync::sync(s, &folder).unwrap();
            }
        }
        let pending = a
            .suggestions(crate::model::SuggestionStatus::Pending)
            .unwrap();
        assert_eq!(pending.len(), 1, "nobody approved it");
        // Approving it turns the synced event into the decision.
        gate::approve(&a, pending[0].id, gate::ApproveEdits::default()).unwrap();
        assert_eq!(
            titles(&a),
            [("Keep the ledger in Postgres".to_string(), Kind::Decision)]
        );
    }

    #[test]
    fn the_key_of_an_observation_is_pinned() {
        // A change of the key is a change of every imported memory's uid:
        // it needs a migration, never an edit here. The row id, claude-mem's
        // content hash and its sync columns are not part of it.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cm.db");
        newer_claude_mem(
            &src,
            &[(77, "s", "decision", "Pin the toolchain", "Builds drifted.")],
        );
        let keys = |src: &Path| -> Vec<String> {
            read(src, &types(), 0)
                .unwrap()
                .into_iter()
                .map(|o| o.key)
                .collect()
        };
        let pinned = keys(&src);
        assert_eq!(pinned, [PINNED_KEY]);
        let other = dir.path().join("other.db");
        newer_claude_mem(
            &other,
            &[(1, "t", "decision", "Pin the toolchain", "Builds drifted.")],
        );
        assert_eq!(
            keys(&other),
            pinned,
            "row id and session are not part of the key"
        );
    }

    const PINNED_KEY: &str = "claude-mem:24cc08c599b488fa66317a4595e9cb63";

    #[test]
    fn an_observation_edited_in_claude_mem_comes_in_as_new_and_the_old_stays() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cm.db");
        newer_claude_mem(
            &src,
            &[(
                1,
                "s",
                "decision",
                "Keep the ledger in Postgres",
                &long("keep"),
            )],
        );
        let store = Store::open_in_memory().unwrap();
        import(&store, &src, &types(), Kind::Event, 0, 1, false).unwrap();
        let s = store
            .suggestions(crate::model::SuggestionStatus::Pending)
            .unwrap()
            .remove(0);
        let id = gate::approve(
            &store,
            s.id,
            gate::ApproveEdits {
                title: Some("Ledger lives in Postgres".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let before = store.get(id).unwrap().unwrap();
        // claude-mem's cloud sync rewrites the narrative.
        Connection::open(&src)
            .unwrap()
            .execute(
                "UPDATE observations SET narrative = 'Rewritten by sync.' WHERE id = 1",
                [],
            )
            .unwrap();
        let r = import(&store, &src, &types(), Kind::Event, 0, 1, false).unwrap();
        assert_eq!((r.created, r.queued), (1, 0));
        let after = store.get(id).unwrap().unwrap();
        assert_eq!(
            (&after.title, &after.body, &after.source_key, after.kind),
            (
                &before.title,
                &before.body,
                &before.source_key,
                Kind::Decision
            )
        );
    }
}
