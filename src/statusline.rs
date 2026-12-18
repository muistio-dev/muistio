//! `muistio statusline`: one short line for Claude Code's status line.
//!
//! Claude Code runs the configured command with the session as JSON on
//! stdin and shows its stdout. The line says what Muistio did in this
//! session (subagents included): memories shown, memories used, files
//! edited, and lessons waiting for approval. Like the hooks it never fails
//! loudly: on any error it prints nothing.

use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;
use rusqlite::params;
use serde::Deserialize;

use crate::paths;
use crate::store::Store;

#[derive(Debug, Default, Deserialize)]
struct Input {
    session_id: Option<String>,
}

/// What one session (and its subagents) saw and did.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SessionStats {
    pub shown: i64,
    pub used: i64,
    pub files: i64,
    pub pending: i64,
}

/// Rows of `session` itself or of a context key `session/<agent>`: a range
/// on the index, since '0' is the character after '/'.
const SESSION_ROWS: &str =
    "(session_id = ?1 OR (session_id >= ?1 || '/' AND session_id < ?1 || '0'))";

pub fn stats(store: &Store, session: &str) -> Result<SessionStats> {
    let conn = store.connection();
    let (shown, used): (i64, i64) = conn.query_row(
        &format!(
            "SELECT count(DISTINCT memory_id), count(DISTINCT CASE WHEN used = 1 THEN memory_id END) \
             FROM injection_log WHERE {SESSION_ROWS}"
        ),
        params![session],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let files: i64 = conn.query_row(
        "SELECT count(*) FROM work_file WHERE session_id = ?1",
        params![session],
        |r| r.get(0),
    )?;
    let pending: i64 = conn.query_row(
        "SELECT count(*) FROM suggestion WHERE status = 'pending'",
        [],
        |r| r.get(0),
    )?;
    Ok(SessionStats {
        shown,
        used,
        files,
        pending,
    })
}

/// `muistio 12 shown · 3 used · 4 files · 1 to review`; parts that are zero
/// are left out, except "shown".
pub fn render(s: &SessionStats) -> String {
    let mut parts = vec![format!("muistio {} shown", s.shown)];
    if s.used > 0 {
        parts.push(format!("{} used", s.used));
    }
    if s.files > 0 {
        parts.push(format!(
            "{} file{}",
            s.files,
            if s.files == 1 { "" } else { "s" }
        ));
    }
    if s.pending > 0 {
        parts.push(format!("{} to review", s.pending));
    }
    parts.join(" · ")
}

fn run(db: Option<&Path>, stdin: &mut dyn Read) -> Result<Option<String>> {
    let mut raw = String::new();
    stdin.take(1 << 20).read_to_string(&mut raw)?;
    let input: Input = serde_json::from_str(&raw).unwrap_or_default();
    let db_path = paths::database_path(db)?;
    if !db_path.exists() {
        return Ok(None);
    }
    let store = Store::open_for_hook(&db_path)?;
    let Some(session) = input.session_id.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(render(&stats(&store, &session)?)))
}

/// Entry point: always exits 0; errors go to the log file.
pub fn main(db: Option<&Path>, stdin: &mut dyn Read, out: &mut dyn Write) -> ExitCode {
    match run(db, stdin) {
        Ok(Some(line)) => {
            let _ = writeln!(out, "{line}");
        }
        Ok(None) => {}
        Err(e) => paths::log_line(&format!("statusline: {e:#}")),
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_the_session_and_its_subagents_but_not_other_sessions() {
        let store = Store::open_in_memory().unwrap();
        for i in 1..=5 {
            let new = crate::model::NewMemory {
                kind: crate::model::Kind::Fact,
                title: format!("Fact {i}"),
                body: String::new(),
                project: None,
                anchors: Vec::new(),
                source_key: None,
                aliases: Vec::new(),
            };
            crate::gate::write(&store, &new, crate::gate::Approval::Explicit).unwrap();
        }
        store
            .log_injection("s1", "SessionStart", &[(1, 5), (2, 5)])
            .unwrap();
        store
            .log_injection("s1/agent-a", "PreToolUse", &[(2, 5), (3, 5)])
            .unwrap();
        // Same prefix, different session: not counted.
        store
            .log_injection("s10", "SessionStart", &[(4, 5)])
            .unwrap();
        store
            .log_injection("s1x", "SessionStart", &[(5, 5)])
            .unwrap();
        store
            .connection()
            .execute(
                "UPDATE injection_log SET used = 1 WHERE memory_id IN (3, 4)",
                [],
            )
            .unwrap();
        let s = stats(&store, "s1").unwrap();
        assert_eq!((s.shown, s.used, s.files), (3, 1, 0));
        assert_eq!(render(&s), "muistio 3 shown · 1 used");
        assert_eq!(
            render(&SessionStats {
                shown: 0,
                used: 0,
                files: 1,
                pending: 2
            }),
            "muistio 0 shown · 1 file · 2 to review"
        );
    }

    #[test]
    fn bad_input_prints_nothing_and_never_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        let mut out = Vec::new();
        let _ = main(Some(&db), &mut "not json".as_bytes(), &mut out);
        assert!(out.is_empty());
        Store::open(&db).unwrap();
        let _ = main(Some(&db), &mut r#"{"session_id":"s"}"#.as_bytes(), &mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "muistio 0 shown\n");
    }
}
