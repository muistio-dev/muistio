//! The one path by which memories are written.
//!
//! ```text
//!   explicit remember (CLI, MCP, import) ──────────────┐
//!                                                      ├─▶ write() ─▶ memory
//!   suggestion source ─▶ suggest() ─▶ [user approves] ─┘
//! ```
//!
//! v1 writes a memory only on purpose: an explicit `remember` (origin
//! `manual`), or a suggested lesson that the user approved with
//! `muistio approve` (origin `approved_suggestion`). There is deliberately no
//! [`Approval`] variant that yields origin `auto`: anything not explicitly
//! asked for must enter through [`suggest`] and wait for approval. Opt-in
//! automatic capture can later be added as another suggestion source without
//! touching the schema, search or injection.
//!
//! Every path also passes title, body and aliases through
//! [`crate::redact::scrub`]: `<private>` blocks and credentials never reach
//! the database.

use anyhow::{Result, bail, ensure};
use rusqlite::{OptionalExtension, params};

use crate::model::{Kind, NewMemory, Origin, Status, SuggestionStatus};
use crate::store::{self, Store};

/// Longest title accepted, in characters.
pub const MAX_TITLE_CHARS: usize = 300;
/// Longest body accepted, in characters. Generous on purpose: the body is
/// what `search` and `show` see; injection only ever uses a short excerpt, so
/// the token budget does not depend on this limit.
pub const MAX_BODY_CHARS: usize = 200_000;

/// Why a write is allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    /// The user (or Claude on the user's behalf, via MCP `remember`) asked for
    /// this memory explicitly. Imports count too: the user chose the files.
    Explicit,
    /// The user approved this pending suggestion.
    Suggestion(i64),
}

impl Approval {
    fn origin(self) -> Origin {
        match self {
            Approval::Explicit => Origin::Manual,
            Approval::Suggestion(_) => Origin::ApprovedSuggestion,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Created(i64),
    /// A memory with the same `source_key` existed and its content changed.
    Updated(i64),
    /// A memory with the same `source_key` existed with identical content.
    Unchanged(i64),
}

impl WriteOutcome {
    pub fn id(self) -> i64 {
        match self {
            WriteOutcome::Created(id) | WriteOutcome::Updated(id) | WriteOutcome::Unchanged(id) => {
                id
            }
        }
    }
}

/// The memory with the same `source_key`, and whether its content equals `new`.
fn existing_by_key(conn: &rusqlite::Connection, new: &NewMemory) -> Result<Option<(i64, bool)>> {
    let Some(key) = &new.source_key else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT id, kind, title, body, project, aliases FROM memory WHERE source_key = ?1",
            [key],
            |r| {
                let stored = store::split_aliases(&r.get::<_, String>(5)?);
                let has_aliases = new.aliases.iter().all(|a| {
                    let a = a
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .to_lowercase();
                    a.is_empty() || stored.iter().any(|s| s.to_lowercase() == a)
                });
                let same = r.get::<_, Kind>(1)? == new.kind
                    && r.get::<_, String>(2)? == new.title
                    && r.get::<_, String>(3)? == new.body
                    && r.get::<_, Option<String>>(4)? == new.project
                    && has_aliases;
                Ok((r.get::<_, i64>(0)?, same))
            },
        )
        .optional()?)
}

/// What [`write`] would do, without writing. `Created(0)` means "would be
/// created". Used by `muistio import --dry-run`.
pub fn preview(store: &Store, new: &NewMemory) -> Result<WriteOutcome> {
    let new = &sanitize(new);
    validate(new)?;
    Ok(match existing_by_key(store.connection(), new)? {
        Some((id, true)) => WriteOutcome::Unchanged(id),
        Some((id, false)) => WriteOutcome::Updated(id),
        None => WriteOutcome::Created(0),
    })
}

/// Most aliases per memory, and longest alias in characters.
pub const MAX_ALIASES: usize = 32;
pub const MAX_ALIAS_CHARS: usize = 100;

fn validate_aliases(aliases: &[String]) -> Result<()> {
    ensure!(
        aliases.len() <= MAX_ALIASES,
        "at most {MAX_ALIASES} aliases per memory"
    );
    for a in aliases {
        ensure!(
            a.chars().count() <= MAX_ALIAS_CHARS,
            "alias longer than {MAX_ALIAS_CHARS} characters"
        );
    }
    Ok(())
}

/// Memories not retired with the same kind, title and project as `new`
/// would get: a second note under one title is usually the first one
/// written again, so `remember` points at them (`muistio merge`).
pub fn namesakes(store: &Store, new: &NewMemory) -> Result<Vec<i64>> {
    let clean = sanitize(new);
    let mut stmt = store.connection().prepare(
        "SELECT id FROM memory WHERE kind = ?1 AND title = ?2 AND project IS ?3 \
         AND status != 'retired' ORDER BY id",
    )?;
    let ids = stmt
        .query_map(params![clean.kind, clean.title, clean.project], |r| {
            r.get(0)
        })?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids)
}

/// `new` with private blocks and secrets removed from title, body and
/// aliases. A title left empty by a private block falls back to the body.
pub fn sanitize(new: &NewMemory) -> NewMemory {
    let mut out = new.clone();
    out.title = crate::redact::scrub(&new.title).text.trim().to_string();
    out.body = crate::redact::scrub(&new.body).text;
    if out.title.is_empty() && !new.title.trim().is_empty() {
        out.title = crate::inject::clip(out.body.trim(), 120);
    }
    out.aliases = new
        .aliases
        .iter()
        .map(|a| crate::redact::scrub(a).text.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    out
}

fn validate(new: &NewMemory) -> Result<()> {
    validate_aliases(&new.aliases)?;
    ensure!(!new.title.trim().is_empty(), "a memory needs a title");
    ensure!(
        new.title.chars().count() <= MAX_TITLE_CHARS,
        "title is longer than {MAX_TITLE_CHARS} characters"
    );
    ensure!(
        new.body.chars().count() <= MAX_BODY_CHARS,
        "body is longer than {MAX_BODY_CHARS} characters"
    );
    Ok(())
}

/// Write a memory. Every memory in the database got there through this
/// function. With a `source_key`, writing again updates the existing memory
/// instead of adding a duplicate (a retired one stays retired).
pub fn write(store: &Store, new: &NewMemory, approval: Approval) -> Result<WriteOutcome> {
    let new = &sanitize(new);
    validate(new)?;
    let tx = store.write_tx()?;
    if let Approval::Suggestion(sid) = approval {
        let status: Option<SuggestionStatus> = tx
            .query_row("SELECT status FROM suggestion WHERE id = ?1", [sid], |r| {
                r.get(0)
            })
            .optional()?;
        match status {
            None => bail!("no suggestion #{sid}"),
            Some(SuggestionStatus::Pending) => {}
            Some(other) => bail!("suggestion #{sid} is already {other}"),
        }
    }

    let existing = existing_by_key(&tx, new)?;

    let outcome = match existing {
        Some((id, true)) => WriteOutcome::Unchanged(id),
        Some((id, false)) => {
            store::update_memory(&tx, id, new, store::Aliases::Keep)?;
            WriteOutcome::Updated(id)
        }
        None => WriteOutcome::Created(store::insert_memory(&tx, new, approval.origin())?),
    };

    if let Approval::Suggestion(sid) = approval {
        tx.execute(
            "UPDATE suggestion SET status = 'approved', memory_id = ?2, \
             decided_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
            params![sid, outcome.id()],
        )?;
    }
    tx.commit()?;
    Ok(outcome)
}

/// Change a memory's aliases: drop all of them (`clear`), drop `remove`
/// (case-insensitive), then add `add`. Returns the aliases afterwards.
pub fn edit_aliases(
    store: &Store,
    id: i64,
    add: &[String],
    remove: &[String],
    clear: bool,
) -> Result<Vec<String>> {
    let Some(m) = store.get(id)? else {
        bail!("no memory #{id}");
    };
    let mut aliases = m.aliases;
    if clear {
        aliases.clear();
    }
    let gone: Vec<String> = remove.iter().map(|a| a.trim().to_lowercase()).collect();
    aliases.retain(|a| !gone.contains(&a.to_lowercase()));
    for a in add {
        let a = crate::redact::scrub(a).text;
        let a = a.split_whitespace().collect::<Vec<_>>().join(" ");
        if !a.is_empty() && !aliases.iter().any(|x| x.to_lowercase() == a.to_lowercase()) {
            aliases.push(a);
        }
    }
    validate_aliases(&aliases)?;
    store::set_aliases(store.connection(), id, &aliases)?;
    Ok(aliases)
}

/// Merge memories into `keep`: each one's anchors and aliases (and its title,
/// as an alias, when short enough) move to `keep`, it is retired with
/// `merged into "<keep's title>"` (a title, not a number: the reason syncs
/// to machines where the number names another memory), and `keep` records that it `supersedes` it. `keep`'s
/// title and body are not changed. All or nothing.
pub fn merge(store: &Store, keep: i64, others: &[i64]) -> Result<()> {
    ensure!(!others.is_empty(), "nothing to merge");
    ensure!(!others.contains(&keep), "cannot merge #{keep} into itself");
    let tx = store.write_tx()?;
    let Some(target) = store.get(keep)? else {
        bail!("no memory #{keep}");
    };
    ensure!(target.status != Status::Retired, "#{keep} is retired");
    let mut aliases = target.aliases.clone();
    let mut push = |a: &str| {
        let a = a.split_whitespace().collect::<Vec<_>>().join(" ");
        if !a.is_empty()
            && a.chars().count() <= MAX_ALIAS_CHARS
            && a.to_lowercase() != target.title.to_lowercase()
            && !aliases.iter().any(|x| x.to_lowercase() == a.to_lowercase())
        {
            aliases.push(a);
        }
    };
    for &id in others {
        let Some(m) = store.get(id)? else {
            bail!("no memory #{id}");
        };
        ensure!(m.status != Status::Retired, "#{id} is already retired");
        push(&m.title);
        for a in &m.aliases {
            push(a);
        }
        store::copy_anchors(&tx, id, keep)?;
        store::insert_link(&tx, keep, id, "supersedes")?;
        tx.execute(
            "UPDATE memory SET status = 'retired', status_reason = ?2, \
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
            params![id, merged_reason(&target.title)],
        )?;
    }
    aliases.truncate(MAX_ALIASES);
    store::set_aliases(&tx, keep, &aliases)?;
    tx.commit()?;
    Ok(())
}

/// Why a memory merged into one titled `title` was retired.
pub fn merged_reason(title: &str) -> String {
    let short: String = title.chars().take(80).collect();
    let cut = if short.len() < title.len() { "…" } else { "" };
    format!("merged into \"{short}{cut}\"")
}

/// Memories (any status) and suggestions whose stored text still holds a
/// private block or a secret, e.g. written before redaction existed.
pub fn unscrubbed(store: &Store) -> Result<(Vec<i64>, Vec<i64>)> {
    let conn = store.connection();
    let mut memories = Vec::new();
    let mut stmt = conn.prepare("SELECT id, title, body, aliases FROM memory ORDER BY id")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (id, t, b, a) = row?;
        if [t, b, a].iter().any(|x| crate::redact::needs_scrub(x)) {
            memories.push(id);
        }
    }
    let mut suggestions = Vec::new();
    let mut stmt = conn.prepare("SELECT id, title, body FROM suggestion ORDER BY id")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (id, t, b) = row?;
        if crate::redact::needs_scrub(&t) || crate::redact::needs_scrub(&b) {
            suggestions.push(id);
        }
    }
    Ok((memories, suggestions))
}

/// Rewrite the text of every memory and suggestion [`unscrubbed`] finds,
/// in place and in one transaction. Returns how many of each changed.
pub fn scrub_stored(store: &Store) -> Result<(usize, usize)> {
    let (memories, suggestions) = unscrubbed(store)?;
    let tx = store.write_tx()?;
    for &id in &memories {
        let m = store.get(id)?.expect("listed above");
        let clean = sanitize(&NewMemory {
            kind: m.kind,
            title: m.title,
            body: m.body,
            project: m.project,
            anchors: Vec::new(),
            source_key: None,
            aliases: m.aliases,
        });
        store::replace_text(&tx, id, &clean.title, &clean.body, &clean.aliases)?;
    }
    for &id in &suggestions {
        let (t, b): (String, String) = tx.query_row(
            "SELECT title, body FROM suggestion WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.execute(
            "UPDATE suggestion SET title = ?2, body = ?3 WHERE id = ?1",
            params![
                id,
                crate::redact::scrub(&t).text,
                crate::redact::scrub(&b).text
            ],
        )?;
    }
    tx.commit()?;
    Ok((memories.len(), suggestions.len()))
}

/// Propose a memory without writing it. Returns the suggestion id, or `None`
/// if the same text was already suggested (including rejected ones).
pub fn suggest(store: &Store, new: &NewMemory, session_id: Option<&str>) -> Result<Option<i64>> {
    let new = &sanitize(new);
    validate(new)?;
    store.insert_suggestion(
        new.kind,
        &new.title,
        &new.body,
        new.project.as_deref(),
        session_id,
        new.source_key.as_deref(),
    )
}

/// What the user may change while approving a suggestion.
#[derive(Clone, Debug, Default)]
pub struct ApproveEdits {
    pub kind: Option<Kind>,
    pub title: Option<String>,
}

/// Turn a pending suggestion into a memory. This is the approval gate's only
/// door; it is exposed on the CLI (`muistio approve`) and deliberately not
/// over MCP, so the model cannot approve its own suggestions.
pub fn approve(store: &Store, suggestion_id: i64, edits: ApproveEdits) -> Result<i64> {
    let Some(s) = store.suggestion(suggestion_id)? else {
        bail!("no suggestion #{suggestion_id}");
    };
    let new = NewMemory {
        kind: edits.kind.unwrap_or(s.kind),
        title: edits.title.unwrap_or(s.title),
        body: s.body,
        project: s.project,
        anchors: Vec::new(),
        // Offered from another tool's record: the memory keeps its key, so
        // an import here or on a machine it syncs to finds it already here.
        source_key: s.source_key,
        aliases: Vec::new(),
    };
    Ok(write(store, &new, Approval::Suggestion(suggestion_id))?.id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Origin;

    fn mem(title: &str) -> NewMemory {
        NewMemory {
            kind: Kind::Rule,
            title: title.into(),
            body: "body".into(),
            project: None,
            anchors: Vec::new(),
            source_key: None,
            aliases: Vec::new(),
        }
    }

    #[test]
    fn every_write_path_stores_secrets_and_private_text_redacted() {
        let store = Store::open_in_memory().unwrap();
        let key = format!("sk-ant-{}", "api03-AbCdEf0123456789xyz");
        let mut new = mem(&format!("deploy key {key}"));
        new.body = "PASSWORD=hunter2pw <private>my home address</private> done".to_string();
        new.aliases = vec![format!("alias {key}")];
        let id = write(&store, &new, Approval::Explicit).unwrap().id();
        let m = store.get(id).unwrap().unwrap();
        assert_eq!(m.title, "deploy key [REDACTED:anthropic-key]");
        assert_eq!(m.body, "PASSWORD=[REDACTED:secret]  done");
        assert_eq!(
            m.aliases,
            vec!["alias [REDACTED:anthropic-key]".to_string()]
        );

        let sid = suggest(&store, &mem(&format!("lesson {key}")), Some("s"))
            .unwrap()
            .unwrap();
        assert_eq!(
            store.suggestion(sid).unwrap().unwrap().title,
            "lesson [REDACTED:anthropic-key]"
        );

        let aliases = edit_aliases(&store, id, &[format!("x {key}")], &[], true).unwrap();
        assert_eq!(aliases, vec!["x [REDACTED:anthropic-key]".to_string()]);

        let mut private_title = mem("<private>who</private>");
        private_title.body = "Rule text".into();
        let id = write(&store, &private_title, Approval::Explicit)
            .unwrap()
            .id();
        assert_eq!(store.get(id).unwrap().unwrap().title, "Rule text");
        assert!(unscrubbed(&store).unwrap().0.is_empty());
    }

    #[test]
    fn scrub_rewrites_what_was_stored_before_redaction() {
        let store = Store::open_in_memory().unwrap();
        let id = write(&store, &mem("clean"), Approval::Explicit)
            .unwrap()
            .id();
        let key = format!("ghp_{}", "0123456789abcdefghijABCDEFGHIJ0123");
        // Simulate an old row: bypass the gate.
        store
            .connection()
            .execute(
                "UPDATE memory SET body = ?2 WHERE id = ?1",
                params![id, format!("token {key}")],
            )
            .unwrap();
        assert_eq!(unscrubbed(&store).unwrap(), (vec![id], vec![]));
        assert_eq!(scrub_stored(&store).unwrap(), (1, 0));
        assert_eq!(
            store.get(id).unwrap().unwrap().body,
            "token [REDACTED:github-token]"
        );
        assert_eq!(unscrubbed(&store).unwrap(), (vec![], vec![]));
    }

    #[test]
    fn explicit_write_is_manual() {
        let store = Store::open_in_memory().unwrap();
        let id = write(&store, &mem("t"), Approval::Explicit).unwrap().id();
        let m = store.get(id).unwrap().unwrap();
        assert_eq!(m.origin, Origin::Manual);
        assert_eq!(m.status, Status::Active);
    }

    #[test]
    fn empty_or_huge_titles_are_rejected() {
        let store = Store::open_in_memory().unwrap();
        assert!(write(&store, &mem("  "), Approval::Explicit).is_err());
        let long = "x".repeat(MAX_TITLE_CHARS + 1);
        assert!(write(&store, &mem(&long), Approval::Explicit).is_err());
    }

    #[test]
    fn suggestion_is_not_a_memory_until_approved() {
        let store = Store::open_in_memory().unwrap();
        let sid = suggest(&store, &mem("lesson"), Some("s1"))
            .unwrap()
            .unwrap();
        assert_eq!(store.doctor().unwrap().memory_count, 0);
        let id = approve(&store, sid, ApproveEdits::default()).unwrap();
        let m = store.get(id).unwrap().unwrap();
        assert_eq!(m.origin, Origin::ApprovedSuggestion);
        let s = store.suggestion(sid).unwrap().unwrap();
        assert_eq!(s.status, SuggestionStatus::Approved);
        assert_eq!(s.memory_id, Some(id));
        // Approving twice fails and writes nothing more.
        assert!(approve(&store, sid, ApproveEdits::default()).is_err());
        assert_eq!(store.doctor().unwrap().memory_count, 1);
    }

    #[test]
    fn rejected_suggestions_cannot_be_approved_or_resuggested() {
        let store = Store::open_in_memory().unwrap();
        let sid = suggest(&store, &mem("x"), None).unwrap().unwrap();
        assert!(store.reject_suggestion(sid).unwrap());
        assert!(approve(&store, sid, ApproveEdits::default()).is_err());
        assert_eq!(suggest(&store, &mem("x"), None).unwrap(), None);
        assert_eq!(store.doctor().unwrap().memory_count, 0);
    }

    #[test]
    fn approving_a_missing_suggestion_fails() {
        let store = Store::open_in_memory().unwrap();
        assert!(approve(&store, 42, ApproveEdits::default()).is_err());
    }

    #[test]
    fn a_second_note_under_one_title_is_pointed_out() {
        let store = Store::open_in_memory().unwrap();
        assert!(
            namesakes(&store, &mem("Run the linter"))
                .unwrap()
                .is_empty()
        );
        let first = write(&store, &mem("Run the linter"), Approval::Explicit)
            .unwrap()
            .id();
        let other = mem("Run the formatter");
        assert!(namesakes(&store, &other).unwrap().is_empty());
        assert_eq!(
            namesakes(&store, &mem("Run the linter")).unwrap(),
            vec![first]
        );
        store.retire(first, None).unwrap();
        assert!(
            namesakes(&store, &mem("Run the linter"))
                .unwrap()
                .is_empty(),
            "a retired namesake is not in the way"
        );
        let note = crate::commands::namesake_note(9, &[first]).unwrap();
        assert!(note.contains(&format!("muistio merge {first} 9")), "{note}");
        assert_eq!(crate::commands::namesake_note(9, &[]), None);
    }

    #[test]
    fn source_key_makes_writes_idempotent() {
        let store = Store::open_in_memory().unwrap();
        let mut m = mem("t");
        m.source_key = Some("k".into());
        let a = write(&store, &m, Approval::Explicit).unwrap();
        assert!(matches!(a, WriteOutcome::Created(_)));
        let b = write(&store, &m, Approval::Explicit).unwrap();
        assert_eq!(b, WriteOutcome::Unchanged(a.id()));
        m.body = "changed".into();
        let c = write(&store, &m, Approval::Explicit).unwrap();
        assert_eq!(c, WriteOutcome::Updated(a.id()));
        assert_eq!(store.doctor().unwrap().memory_count, 1);
        assert_eq!(store.get(a.id()).unwrap().unwrap().body, "changed");
    }

    #[test]
    fn aliases_are_edited_deduplicated_and_kept_by_imports() {
        let store = Store::open_in_memory().unwrap();
        let mut m = mem("t");
        m.source_key = Some("k".into());
        m.aliases = vec!["ALV".into()];
        let id = write(&store, &m, Approval::Explicit).unwrap().id();
        let got = edit_aliases(&store, id, &["kdv".into(), "alv".into()], &[], false).unwrap();
        assert_eq!(got, vec!["ALV", "kdv"]);
        let got = edit_aliases(&store, id, &[], &["Alv".into()], false).unwrap();
        assert_eq!(got, vec!["kdv"]);
        // Re-importing with new content but no aliases keeps them.
        m.body = "changed".into();
        m.aliases = Vec::new();
        write(&store, &m, Approval::Explicit).unwrap();
        assert_eq!(store.get(id).unwrap().unwrap().aliases, vec!["kdv"]);
        assert!(edit_aliases(&store, id, &[], &[], true).unwrap().is_empty());
        let many: Vec<String> = (0..=MAX_ALIASES).map(|i| format!("a{i}")).collect();
        assert!(edit_aliases(&store, id, &many, &[], false).is_err());
        assert!(edit_aliases(&store, 999, &[], &[], false).is_err());
    }

    #[test]
    fn preview_predicts_write_without_writing() {
        let store = Store::open_in_memory().unwrap();
        let mut m = mem("t");
        m.source_key = Some("k".into());
        assert_eq!(preview(&store, &m).unwrap(), WriteOutcome::Created(0));
        assert_eq!(store.doctor().unwrap().memory_count, 0);
        let id = write(&store, &m, Approval::Explicit).unwrap().id();
        assert_eq!(preview(&store, &m).unwrap(), WriteOutcome::Unchanged(id));
        m.title = "t2".into();
        assert_eq!(preview(&store, &m).unwrap(), WriteOutcome::Updated(id));
        assert!(preview(&store, &mem("")).is_err());
    }
}
