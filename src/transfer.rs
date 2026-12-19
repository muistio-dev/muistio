//! `muistio export` / `muistio restore`: memories as portable JSON.
//!
//! The database is one SQLite file, so a byte-for-byte backup is a file
//! copy. This format is for moving memories between machines or tools, for
//! reviewing them as text, and for keeping a copy in git:
//!
//! ```json
//! { "format": "muistio-export", "version": 1, "exported_at": "…",
//!   "memories": [ { "kind": "rule", "title": "…", "body": "…",
//!                   "project": null, "status": "active", "status_reason": null,
//!                   "source_key": null, "aliases": [], "created_at": "…",
//!                   "anchors": [ { "kind": "file_span", "target": "…", "path": "…",
//!                                  "line_start": 1, "line_end": 3,
//!                                  "fingerprint": "…", "state": "ok" } ] } ] }
//! ```
//!
//! Restoring writes through [`crate::gate`] (so redaction applies), one
//! memory at a time, and is idempotent (an interrupted restore can be run
//! again): a memory with the same `source_key`, or else the same kind,
//! title and project, is left as it is. Suspect and retired memories keep
//! their status. File sizes and mtimes are not carried over, so the next
//! check reads each anchored file once on the new machine.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::gate::{self, Approval, WriteOutcome};
use crate::model::{AnchorKind, AnchorState, Kind, NewAnchor, NewMemory, Status};
use crate::redact::scrub;
use crate::store::{ListFilter, Store};

pub const FORMAT: &str = "muistio-export";
pub const VERSION: i64 = 1;

/// Every memory (active and suspect; retired too with `include_retired`),
/// oldest first, with private text and secrets removed.
pub fn export(store: &Store, include_retired: bool) -> Result<Value> {
    let mut statuses = vec![Status::Active, Status::Suspect];
    if include_retired {
        statuses.push(Status::Retired);
    }
    let mut memories = store.list(&ListFilter {
        statuses,
        limit: usize::MAX >> 1,
        ..ListFilter::default()
    })?;
    memories.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    // The sync uid and times go along, so a store restored from the export
    // and synced again is the same memories, not copies of them, and older
    // than what changed since on other machines.
    let uids: std::collections::HashMap<i64, String> = {
        let mut stmt = store
            .connection()
            .prepare("SELECT id, uid FROM memory WHERE uid IS NOT NULL")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let out: Vec<Value> = memories
        .iter()
        .map(|m| {
            let anchors: Vec<Value> = m
                .anchors
                .iter()
                .map(|a| {
                    json!({
                        "kind": a.kind.as_str(),
                        "target": a.target,
                        "path": a.path,
                        "line_start": a.line_start,
                        "line_end": a.line_end,
                        "fingerprint": a.fingerprint,
                        "state": a.state.as_str(),
                        "reason": a.reason,
                    })
                })
                .collect();
            json!({
                "kind": m.kind.as_str(),
                "title": scrub(&m.title).text,
                "body": scrub(&m.body).text,
                "project": m.project,
                "status": m.status.as_str(),
                "status_reason": m.status_reason,
                "source_key": m.source_key,
                "aliases": m.aliases.iter().map(|a| scrub(a).text).collect::<Vec<_>>(),
                "created_at": m.created_at,
                "updated_at": m.updated_at,
                "uid": uids.get(&m.id),
                "anchors": anchors,
            })
        })
        .collect();
    Ok(json!({
        "format": FORMAT,
        "version": VERSION,
        "exported_at": store
            .connection()
            .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')", [], |r| r.get::<_, String>(0))?,
        "memories": out,
    }))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub created: usize,
    pub unchanged: usize,
    /// Entries that could not be read, with the reason.
    pub skipped: Vec<(usize, String)>,
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn parse_anchor(a: &Value) -> Result<NewAnchor> {
    let kind: AnchorKind = text(a, "kind")
        .context("anchor without kind")?
        .parse()
        .map_err(anyhow::Error::msg)?;
    let state: AnchorState = text(a, "state")
        .unwrap_or_else(|| "ok".into())
        .parse()
        .map_err(anyhow::Error::msg)?;
    let line = |k: &str| a.get(k).and_then(Value::as_u64).map(|n| n as u32);
    Ok(NewAnchor {
        kind,
        target: text(a, "target").context("anchor without target")?,
        path: text(a, "path"),
        line_start: line("line_start"),
        line_end: line("line_end"),
        fingerprint: text(a, "fingerprint").unwrap_or_default(),
        file_size: None,
        file_mtime: None,
        state,
        reason: text(a, "reason"),
    })
}

pub(crate) fn parse_memory(v: &Value) -> Result<(NewMemory, Status, Option<String>)> {
    let kind: Kind = text(v, "kind")
        .context("no kind")?
        .parse()
        .map_err(anyhow::Error::msg)?;
    let status: Status = text(v, "status")
        .unwrap_or_else(|| "active".into())
        .parse()
        .map_err(anyhow::Error::msg)?;
    let anchors = v
        .get("anchors")
        .and_then(Value::as_array)
        .map(|l| l.iter().map(parse_anchor).collect::<Result<Vec<_>>>())
        .transpose()?
        .unwrap_or_default();
    let aliases = v
        .get("aliases")
        .and_then(Value::as_array)
        .map(|l| {
            l.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let title = text(v, "title").context("no title")?;
    Ok((
        NewMemory {
            kind,
            body: text(v, "body").unwrap_or_else(|| title.clone()),
            title,
            project: text(v, "project"),
            anchors,
            source_key: text(v, "source_key"),
            aliases,
        },
        status,
        text(v, "status_reason"),
    ))
}

/// Whether a memory equal for restore purposes exists among those with an
/// id up to `max_id`: same `source_key`, or (without one) the same kind,
/// title and project, in any status.
fn exists_up_to(store: &Store, new: &NewMemory, max_id: i64) -> Result<bool> {
    let conn = store.connection();
    let n: i64 = match &new.source_key {
        Some(key) => conn.query_row(
            "SELECT count(*) FROM memory WHERE source_key = ?1 AND id <= ?2",
            rusqlite::params![key, max_id],
            |r| r.get(0),
        )?,
        None => {
            let clean = gate::sanitize(new);
            conn.query_row(
                "SELECT count(*) FROM memory \
                 WHERE kind = ?1 AND title = ?2 AND project IS ?3 AND id <= ?4",
                rusqlite::params![clean.kind, clean.title, clean.project, max_id],
                |r| r.get(0),
            )?
        }
    };
    Ok(n > 0)
}

/// Restore an export. With `dry_run` nothing is written; the report says
/// what would happen.
pub fn restore(store: &Store, doc: &Value, dry_run: bool) -> Result<RestoreReport> {
    ensure!(
        doc.get("format").and_then(Value::as_str) == Some(FORMAT),
        "not a Muistio export (format is not \"{FORMAT}\")"
    );
    let version = doc.get("version").and_then(Value::as_i64).unwrap_or(0);
    if version != VERSION {
        bail!("export version {version} is not supported (this Muistio reads {VERSION})");
    }
    let list = doc
        .get("memories")
        .and_then(Value::as_array)
        .context("export has no memories list")?;
    // Entries of one export are distinct memories, even two with the same
    // kind, title and project (`merge` leaves the retired one's title as it
    // was). Only memories that were here before this restore make an entry
    // "already present", so a dry run counts what the real run does and
    // neither drops the second of such a pair.
    let before: i64 =
        store
            .connection()
            .query_row("SELECT coalesce(max(id), 0) FROM memory", [], |r| r.get(0))?;
    let mut report = RestoreReport::default();
    for (i, v) in list.iter().enumerate() {
        let (new, status, reason) = match parse_memory(v) {
            Ok(p) => p,
            Err(e) => {
                report.skipped.push((i, format!("{e:#}")));
                continue;
            }
        };
        let uid = v.get("uid").and_then(Value::as_str);
        let uid_here = match uid {
            Some(u) => store.connection().query_row(
                "SELECT EXISTS(SELECT 1 FROM memory WHERE uid = ?1)",
                [u],
                |r| r.get::<_, bool>(0),
            )?,
            None => false,
        };
        if uid_here || exists_up_to(store, &new, before)? {
            report.unchanged += 1;
            continue;
        }
        if dry_run {
            report.created += 1;
            continue;
        }
        let id = match gate::write(store, &new, Approval::Explicit) {
            Ok(WriteOutcome::Created(id)) => id,
            Ok(_) => {
                report.unchanged += 1;
                continue;
            }
            Err(e) => {
                report.skipped.push((i, format!("{e:#}")));
                continue;
            }
        };
        match status {
            Status::Active => {}
            Status::Retired => {
                store.retire(id, reason.as_deref())?;
            }
            other => store.set_status(id, other, reason.as_deref())?,
        }
        // Its times, and its uid unless deleted here for good since.
        let deleted = match uid {
            Some(u) => store.connection().query_row(
                "SELECT EXISTS(SELECT 1 FROM deleted_uid WHERE uid = ?1)",
                [u],
                |r| r.get::<_, bool>(0),
            )?,
            None => false,
        };
        store.connection().execute(
            "UPDATE memory SET created_at = coalesce(?2, created_at), \
             updated_at = CASE WHEN ?6 THEN ?3 ELSE updated_at END, \
             uid = CASE WHEN ?5 THEN uid ELSE ?4 END WHERE id = ?1",
            rusqlite::params![
                id,
                v.get("created_at").and_then(Value::as_str),
                v.get("updated_at").and_then(Value::as_str),
                uid,
                deleted || uid.is_none(),
                v.get("updated_at").is_some(),
            ],
        )?;
        report.created += 1;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anchor::resolve;

    fn add(store: &Store, kind: Kind, title: &str, project: Option<&str>) -> i64 {
        let new = NewMemory {
            kind,
            title: title.into(),
            body: format!("{title} body"),
            project: project.map(str::to_string),
            anchors: Vec::new(),
            source_key: None,
            aliases: vec!["alias".into()],
        };
        gate::write(store, &new, Approval::Explicit).unwrap().id()
    }

    #[test]
    fn export_then_restore_round_trips_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("r.rs"), "a\nb\n").unwrap();
        let src = Store::open_in_memory().unwrap();
        let rule = add(&src, Kind::Rule, "Never force-push", None);
        let fact = add(&src, Kind::Fact, "Rates file", Some("/p"));
        let anchored = NewMemory {
            kind: Kind::Decision,
            title: "Anchored".into(),
            body: "b".into(),
            project: None,
            anchors: vec![resolve("r.rs:1-2", dir.path()).unwrap()],
            source_key: Some("claude-memory:x.md".into()),
            aliases: Vec::new(),
        };
        let anchored = gate::write(&src, &anchored, Approval::Explicit)
            .unwrap()
            .id();
        src.set_status(fact, Status::Suspect, Some("changed"))
            .unwrap();
        let gone = add(&src, Kind::Fact, "Old", None);
        src.retire(gone, Some("obsolete")).unwrap();

        let doc = export(&src, true).unwrap();
        assert_eq!(doc["memories"].as_array().unwrap().len(), 4);
        assert_eq!(
            export(&src, false).unwrap()["memories"]
                .as_array()
                .unwrap()
                .len(),
            3
        );

        let dst = Store::open_in_memory().unwrap();
        let dry = restore(&dst, &doc, true).unwrap();
        assert_eq!((dry.created, dry.unchanged), (4, 0));
        assert_eq!(
            dst.doctor().unwrap().memory_count,
            0,
            "dry run writes nothing"
        );
        let r = restore(&dst, &doc, false).unwrap();
        assert_eq!((r.created, r.unchanged, r.skipped.len()), (4, 0, 0));
        let again = restore(&dst, &doc, false).unwrap();
        assert_eq!((again.created, again.unchanged), (0, 4), "idempotent");

        // Same content back, with ids of the new store.
        let back = export(&dst, true).unwrap();
        let strip = |d: &Value| -> Vec<Value> {
            d["memories"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| {
                    let mut m = m.clone();
                    m.as_object_mut().unwrap().remove("created_at");
                    m
                })
                .collect()
        };
        assert_eq!(strip(&back), strip(&doc));
        let _ = (rule, anchored);
    }

    #[test]
    fn a_retired_namesake_is_restored_and_a_dry_run_counts_the_same() {
        let src = Store::open_in_memory().unwrap();
        add(&src, Kind::Rule, "Run the linter", None);
        let old = add(&src, Kind::Rule, "Run the linter", None);
        src.retire(old, Some("merged")).unwrap();
        let doc = export(&src, true).unwrap();

        let dst = Store::open_in_memory().unwrap();
        let dry = restore(&dst, &doc, true).unwrap();
        let real = restore(&dst, &doc, false).unwrap();
        assert_eq!((dry.created, dry.unchanged), (2, 0));
        assert_eq!(real, dry, "the dry run says what the real run does");
        let retired: i64 = dst
            .connection()
            .query_row(
                "SELECT count(*) FROM memory WHERE status = 'retired'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(retired, 1, "the retired one came back retired");
        let again = restore(&dst, &doc, false).unwrap();
        assert_eq!((again.created, again.unchanged), (0, 2));
    }

    #[test]
    fn restore_rejects_other_formats_and_skips_bad_entries() {
        let store = Store::open_in_memory().unwrap();
        assert!(restore(&store, &json!({"memories": []}), false).is_err());
        assert!(
            restore(
                &store,
                &json!({"format": FORMAT, "version": 2, "memories": []}),
                false
            )
            .is_err()
        );
        let doc = json!({"format": FORMAT, "version": 1, "memories": [
            {"kind": "lesson", "title": "x"},
            {"kind": "rule"},
            {"kind": "rule", "title": "Fine", "body": "PASSWORD=Tr0ub4dor&3"}
        ]});
        let r = restore(&store, &doc, false).unwrap();
        assert_eq!(r.created, 1);
        assert_eq!(
            r.skipped.iter().map(|s| s.0).collect::<Vec<_>>(),
            vec![0, 1]
        );
        let m = store.list(&ListFilter::default()).unwrap().pop().unwrap();
        assert_eq!(
            m.body, "PASSWORD=[REDACTED:secret]",
            "restore goes through the gate"
        );
    }
}
