//! `muistio import-claude-mem`: bring durable observations over from a
//! claude-mem database (`~/.claude-mem/claude-mem.db`).
//!
//! claude-mem records an observation for nearly every tool call (tens of
//! thousands in a few months); most describe one moment of one session.
//! Importing them all would bury the memories the owner chose to keep, so
//! by default only the durable types are taken (`decision`, `gotcha`), and
//! they arrive as *events*: searchable (`muistio search`, MCP `search`), never
//! part of the session-start set, and ranked below rules, decisions and
//! facts the owner wrote. `--types` and `--kind` change that.
//!
//! The source database is opened read-only and never changed. Each memory
//! gets the source key `claude-mem:obs:<id>`, so running the import again
//! adds only new observations. The project is the git root of the session's
//! working directory, as Muistio's own hooks would have recorded it. Text
//! goes through the gate, so private blocks and secrets are removed.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::gate::{self, Approval, MAX_BODY_CHARS, MAX_TITLE_CHARS, WriteOutcome};
use crate::inject::clip;
use crate::model::{Kind, NewMemory};
use crate::paths::detect_project;
use crate::store::Store;

pub const SOURCE_PREFIX: &str = "claude-mem:obs:";
pub const DEFAULT_TYPES: &[&str] = &["decision", "gotcha"];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub created: usize,
    pub unchanged: usize,
    /// Deleted here with `forget --hard`: left out.
    pub forgotten: usize,
    pub skipped: usize,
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

/// Import observations of `types` from the claude-mem database at `source`.
/// `limit` caps how many are read (newest first); 0 means all.
pub fn import(
    store: &Store,
    source: &Path,
    types: &[String],
    kind: Kind,
    limit: usize,
    dry_run: bool,
) -> Result<Report> {
    let src = Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("cannot open {} read-only", source.display()))?;
    let placeholders = (1..=types.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT o.id, o.type, o.title, o.subtitle, o.narrative, o.facts, o.text, s.cwd \
         FROM observations o LEFT JOIN sdk_sessions s ON s.memory_session_id = o.memory_session_id \
         WHERE o.type IN ({placeholders}) ORDER BY o.id DESC{}",
        if limit > 0 {
            format!(" LIMIT {limit}")
        } else {
            String::new()
        }
    );
    let mut stmt = src
        .prepare(&sql)
        .context("not a claude-mem database (no observations table)")?;
    let rows = stmt.query_map(rusqlite::params_from_iter(types), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
        ))
    })?;
    let mut report = Report::default();
    let mut projects: std::collections::HashMap<String, String> = Default::default();
    // Oldest first, so ids in Muistio follow claude-mem's order.
    let mut all: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
    all.reverse();
    for (id, obs_type, title, subtitle, narrative, facts, text, cwd) in all {
        let mut title = title.unwrap_or_default().trim().to_string();
        if let Some(sub) = subtitle.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            title = format!("{title}: {sub}");
        }
        let body = body_of(narrative.as_deref(), facts.as_deref(), text.as_deref());
        if title.is_empty() {
            title = clip(&body, 120);
        }
        if title.is_empty() {
            report.skipped += 1;
            continue;
        }
        let project = cwd.filter(|c| !c.is_empty()).map(|c| {
            projects
                .entry(c.clone())
                .or_insert_with(|| detect_project(Path::new(&c)))
                .clone()
        });
        let new = NewMemory {
            kind,
            title: clip(&title, MAX_TITLE_CHARS),
            // Cut by characters only: `clip` would also fold the line breaks.
            body: body.chars().take(MAX_BODY_CHARS).collect(),
            project,
            anchors: Vec::new(),
            source_key: Some(format!("{SOURCE_PREFIX}{id}")),
            aliases: vec![format!("claude-mem {obs_type}")],
        };
        // An observation never changes: one deleted with `forget --hard`
        // stays deleted.
        if store
            .deleted_source(new.source_key.as_deref().unwrap_or(""))?
            .is_some()
        {
            report.forgotten += 1;
            continue;
        }
        let outcome = if dry_run {
            gate::preview(store, &new)
        } else {
            gate::write(store, &new, Approval::Explicit)
        };
        match outcome {
            Ok(WriteOutcome::Created(_)) => report.created += 1,
            Ok(_) => report.unchanged += 1,
            Err(_) => report.skipped += 1,
        }
    }
    Ok(report)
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

        let dry = import(&store, &src, &types, Kind::Event, 0, true).unwrap();
        assert_eq!((dry.created, dry.unchanged, dry.skipped), (3, 0, 0));
        assert_eq!(store.doctor().unwrap().memory_count, 0);

        let r = import(&store, &src, &types, Kind::Event, 0, false).unwrap();
        assert_eq!((r.created, r.unchanged, r.skipped), (3, 0, 0));
        let again = import(&store, &src, &types, Kind::Event, 0, false).unwrap();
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
        assert_eq!(d.source_key.as_deref(), Some("claude-mem:obs:2"));
        assert_eq!(
            d.project.as_deref(),
            Some(detect_project(Path::new("/work/app")).as_str())
        );
        assert_eq!(d.aliases, vec!["claude-mem decision".to_string()]);
        assert!(by_title("Token in env").body.contains("[REDACTED:secret]"));
        let orphan = by_title("Only text here");
        assert_eq!(orphan.project, None, "no session: global");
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
        let err = import(&store, &other, &["decision".into()], Kind::Event, 0, false).unwrap_err();
        assert!(
            format!("{err:#}").contains("not a claude-mem database"),
            "{err:#}"
        );
    }
}
