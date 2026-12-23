use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use crate::model::{
    Anchor, AnchorState, Kind, Memory, NewAnchor, NewMemory, Origin, Scope, Status, Suggestion,
    SuggestionStatus,
};

/// Ordered schema migrations. Each entry runs once; the index + 1 is the
/// version recorded in `PRAGMA user_version`. Never edit a shipped entry:
/// append a new one.
const MIGRATIONS: &[&str] = &[
    // v1: the phase 1 data model.
    r#"
    CREATE TABLE memory (
        id          INTEGER PRIMARY KEY,
        kind        TEXT NOT NULL CHECK (kind IN ('rule', 'fact', 'event', 'decision')),
        -- How the memory was written. v1 writes only on purpose; 'auto' is
        -- reserved so automatic capture can be added later without a
        -- migration, behind an approval gate.
        origin      TEXT NOT NULL CHECK (origin IN ('manual', 'approved_suggestion', 'auto')),
        title       TEXT NOT NULL,
        body        TEXT NOT NULL,
        project     TEXT,
        status      TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'suspect', 'retired')),
        confidence  REAL NOT NULL DEFAULT 1.0,
        created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        last_used_at TEXT
    );

    CREATE TABLE anchor (
        id          INTEGER PRIMARY KEY,
        memory_id   INTEGER NOT NULL REFERENCES memory(id) ON DELETE CASCADE,
        kind        TEXT NOT NULL CHECK (kind IN ('file_span', 'commit', 'url', 'symbol')),
        target      TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        verified_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    );
    CREATE INDEX anchor_memory ON anchor(memory_id);

    CREATE TABLE link (
        from_id  INTEGER NOT NULL REFERENCES memory(id) ON DELETE CASCADE,
        to_id    INTEGER NOT NULL REFERENCES memory(id) ON DELETE CASCADE,
        relation TEXT NOT NULL CHECK (relation IN ('supersedes', 'contradicts', 'relates')),
        PRIMARY KEY (from_id, to_id, relation)
    );

    CREATE TABLE injection_log (
        id         INTEGER PRIMARY KEY,
        memory_id  INTEGER NOT NULL REFERENCES memory(id) ON DELETE CASCADE,
        session_id TEXT NOT NULL,
        hook       TEXT NOT NULL,
        tokens     INTEGER NOT NULL,
        used       INTEGER,
        at         TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    );

    CREATE VIRTUAL TABLE memory_fts USING fts5(
        title, body, content='memory', content_rowid='id', tokenize='unicode61 remove_diacritics 2'
    );
    CREATE TRIGGER memory_ai AFTER INSERT ON memory BEGIN
        INSERT INTO memory_fts(rowid, title, body) VALUES (new.id, new.title, new.body);
    END;
    CREATE TRIGGER memory_ad AFTER DELETE ON memory BEGIN
        INSERT INTO memory_fts(memory_fts, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
    END;
    CREATE TRIGGER memory_au AFTER UPDATE OF title, body ON memory BEGIN
        INSERT INTO memory_fts(memory_fts, rowid, title, body) VALUES ('delete', old.id, old.title, old.body);
        INSERT INTO memory_fts(rowid, title, body) VALUES (new.id, new.title, new.body);
    END;
    "#,
    // v2: lifecycle columns, anchor check state, pending suggestions.
    r#"
    ALTER TABLE memory ADD COLUMN updated_at TEXT;
    ALTER TABLE memory ADD COLUMN status_reason TEXT;
    ALTER TABLE memory ADD COLUMN source_key TEXT;
    CREATE UNIQUE INDEX memory_source_key ON memory(source_key) WHERE source_key IS NOT NULL;
    CREATE INDEX memory_project_status ON memory(project, status);

    -- file_span / symbol: normalized file path; commit: repository root.
    ALTER TABLE anchor ADD COLUMN path TEXT;
    ALTER TABLE anchor ADD COLUMN line_start INTEGER;
    ALTER TABLE anchor ADD COLUMN line_end INTEGER;
    -- Size and mtime (ns) seen when the fingerprint was last computed: if both
    -- are unchanged the file is not read again.
    ALTER TABLE anchor ADD COLUMN file_size INTEGER;
    ALTER TABLE anchor ADD COLUMN file_mtime INTEGER;
    ALTER TABLE anchor ADD COLUMN state TEXT NOT NULL DEFAULT 'ok'
        CHECK (state IN ('ok', 'changed', 'missing', 'unverifiable', 'error'));
    ALTER TABLE anchor ADD COLUMN reason TEXT;
    ALTER TABLE anchor ADD COLUMN checked_at TEXT;
    CREATE INDEX anchor_path ON anchor(path);

    -- A lesson Muistio proposes. It is NOT a memory until the user approves it.
    CREATE TABLE suggestion (
        id          INTEGER PRIMARY KEY,
        kind        TEXT NOT NULL CHECK (kind IN ('rule', 'fact', 'event', 'decision')),
        title       TEXT NOT NULL,
        body        TEXT NOT NULL,
        project     TEXT,
        session_id  TEXT,
        text_key    TEXT NOT NULL UNIQUE,
        status      TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'approved', 'rejected')),
        memory_id   INTEGER REFERENCES memory(id) ON DELETE SET NULL,
        created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        decided_at  TEXT
    );
    CREATE INDEX injection_session ON injection_log(session_id);
    "#,
    // v3: aliases, indexed with the title and body.
    r#"
    ALTER TABLE memory ADD COLUMN aliases TEXT NOT NULL DEFAULT '';
    DROP TRIGGER memory_ai;
    DROP TRIGGER memory_ad;
    DROP TRIGGER memory_au;
    DROP TABLE memory_fts;
    CREATE VIRTUAL TABLE memory_fts USING fts5(
        title, body, aliases, content='memory', content_rowid='id',
        tokenize='unicode61 remove_diacritics 2'
    );
    CREATE TRIGGER memory_ai AFTER INSERT ON memory BEGIN
        INSERT INTO memory_fts(rowid, title, body, aliases) VALUES (new.id, new.title, new.body, new.aliases);
    END;
    CREATE TRIGGER memory_ad AFTER DELETE ON memory BEGIN
        INSERT INTO memory_fts(memory_fts, rowid, title, body, aliases)
        VALUES ('delete', old.id, old.title, old.body, old.aliases);
    END;
    CREATE TRIGGER memory_au AFTER UPDATE OF title, body, aliases ON memory BEGIN
        INSERT INTO memory_fts(memory_fts, rowid, title, body, aliases)
        VALUES ('delete', old.id, old.title, old.body, old.aliases);
        INSERT INTO memory_fts(rowid, title, body, aliases) VALUES (new.id, new.title, new.body, new.aliases);
    END;
    INSERT INTO memory_fts(memory_fts) VALUES ('rebuild');
    "#,
    // v4: a covering index for the hooks. Bodies are often longer than a
    // page, and SQLite stores the columns after `body` (status, project,
    // created_at, aliases) behind it in overflow pages: reading a memory's
    // status walked its whole body. Hooks read kind, status, scope, age,
    // size, title and aliases only, through `memory_hot` (queries name it
    // with INDEXED BY).
    r#"
    ALTER TABLE memory ADD COLUMN size INTEGER NOT NULL DEFAULT 0;
    UPDATE memory SET size = length(title) + length(body);
    CREATE TRIGGER memory_size_ai AFTER INSERT ON memory BEGIN
        UPDATE memory SET size = length(new.title) + length(new.body) WHERE id = new.id;
    END;
    CREATE TRIGGER memory_size_au AFTER UPDATE OF title, body ON memory BEGIN
        UPDATE memory SET size = length(new.title) + length(new.body) WHERE id = new.id;
    END;
    CREATE INDEX memory_hot
        ON memory (id, status, project, kind, created_at, updated_at, size, title, aliases);
    "#,
    // v5: usage. `injection_log.used` is set when a memory injected earlier
    // in a session turns out relevant to a later prompt or file there.
    r#"
    CREATE INDEX injection_used ON injection_log(memory_id, session_id) WHERE used = 1;
    "#,
    // v6: the owner's order. `index_pos` is a memory's place among the
    // links of the auto-memory index (MEMORY.md) it was imported from, 0
    // first; NULL when it is not linked there. Session start follows it.
    r#"
    ALTER TABLE memory ADD COLUMN index_pos INTEGER;
    DROP INDEX memory_hot;
    CREATE INDEX memory_hot
        ON memory (id, status, project, kind, created_at, updated_at, size, title, aliases, index_pos);
    "#,
    // v7: context resets. After a compaction or /clear the model no longer
    // has what was injected before; injections up to `after_id` then stop
    // counting as "already in context" for that session.
    r#"
    CREATE TABLE context_reset (
        session_id TEXT NOT NULL,
        after_id   INTEGER NOT NULL,
        at         TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    );
    CREATE INDEX context_reset_session ON context_reset(session_id);
    "#,
    // v8: the work log (see `worklog`): files each session wrote, and the
    // commits that touched them.
    r#"
    CREATE TABLE work_file (
        session_id      TEXT NOT NULL,
        session_project TEXT NOT NULL,
        project         TEXT NOT NULL,
        path            TEXT NOT NULL,
        shown           TEXT NOT NULL,
        tool            TEXT NOT NULL,
        edits           INTEGER NOT NULL DEFAULT 1,
        first_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        last_at         TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        PRIMARY KEY (session_id, path)
    );
    CREATE INDEX work_file_project ON work_file(project, last_at);
    CREATE INDEX work_file_session_project ON work_file(session_project, last_at);
    CREATE TABLE work_commit (
        session_id TEXT NOT NULL,
        repo       TEXT NOT NULL,
        sha        TEXT NOT NULL,
        subject    TEXT NOT NULL,
        PRIMARY KEY (session_id, repo, sha)
    );
    CREATE TABLE work_session (
        session_id   TEXT PRIMARY KEY,
        refreshed_at TEXT NOT NULL
    );
    "#,
    // v9: a machine-independent id for `sync` (filled by `sync::ensure_uids`).
    r#"
    ALTER TABLE memory ADD COLUMN uid TEXT;
    CREATE UNIQUE INDEX memory_uid ON memory(uid);
    "#,
    // v10: Chinese and Japanese are indexed as overlapping character pairs
    // (see `cjk`). The triggers pass every column through
    // `muistio_index_text`, which `Store` registers on each connection, and
    // the index is filled again the same way. Text in other scripts is
    // indexed exactly as before. Never use the FTS 'rebuild' command from
    // here on: it reads the columns raw and would undo the pairs.
    r#"
    DROP TRIGGER memory_ai;
    DROP TRIGGER memory_ad;
    DROP TRIGGER memory_au;
    CREATE TRIGGER memory_ai AFTER INSERT ON memory BEGIN
        INSERT INTO memory_fts(rowid, title, body, aliases) VALUES (new.id,
            muistio_index_text(new.title), muistio_index_text(new.body),
            muistio_index_text(new.aliases));
    END;
    CREATE TRIGGER memory_ad AFTER DELETE ON memory BEGIN
        INSERT INTO memory_fts(memory_fts, rowid, title, body, aliases) VALUES ('delete', old.id,
            muistio_index_text(old.title), muistio_index_text(old.body),
            muistio_index_text(old.aliases));
    END;
    CREATE TRIGGER memory_au AFTER UPDATE OF title, body, aliases ON memory BEGIN
        INSERT INTO memory_fts(memory_fts, rowid, title, body, aliases) VALUES ('delete', old.id,
            muistio_index_text(old.title), muistio_index_text(old.body),
            muistio_index_text(old.aliases));
        INSERT INTO memory_fts(rowid, title, body, aliases) VALUES (new.id,
            muistio_index_text(new.title), muistio_index_text(new.body),
            muistio_index_text(new.aliases));
    END;
    INSERT INTO memory_fts(memory_fts) VALUES ('delete-all');
    INSERT INTO memory_fts(rowid, title, body, aliases)
        SELECT id, muistio_index_text(title), muistio_index_text(body), muistio_index_text(aliases)
        FROM memory;
    "#,
    // v11: `size` counts a Han character as 3.5 and a kana as 1.5 (see
    // `cjk::ranking_len`, registered as `muistio_size`), so Chinese and
    // Japanese notes no longer look short beside notes in other languages.
    // Only `size` changes: no other trigger fires on it.
    r#"
    DROP TRIGGER memory_size_ai;
    DROP TRIGGER memory_size_au;
    CREATE TRIGGER memory_size_ai AFTER INSERT ON memory BEGIN
        UPDATE memory SET size = muistio_size(new.title) + muistio_size(new.body) WHERE id = new.id;
    END;
    CREATE TRIGGER memory_size_au AFTER UPDATE OF title, body ON memory BEGIN
        UPDATE memory SET size = muistio_size(new.title) + muistio_size(new.body) WHERE id = new.id;
    END;
    UPDATE memory SET size = muistio_size(title) + muistio_size(body);
    "#,
    // v12: `memory_hot` no longer repeats title and aliases. No query read
    // them through it (they read the table row), and they were most of its
    // size: about 270 bytes a memory.
    r#"
    DROP INDEX memory_hot;
    CREATE INDEX memory_hot
        ON memory (id, status, project, kind, created_at, updated_at, size, index_pos);
    "#,
    // v13: the injection log is kept for [`LOG_KEEP_DAYS`] (see
    // `prune_log`); what older sessions add to each memory's figures is
    // kept here, so usage, the panel and doctor read the same as before.
    r#"
    CREATE TABLE injection_summary (
        memory_id     INTEGER PRIMARY KEY REFERENCES memory(id) ON DELETE CASCADE,
        injected      INTEGER NOT NULL,
        used_sessions INTEGER NOT NULL,
        last_at       TEXT NOT NULL
    );
    CREATE TABLE housekeeping (
        name    TEXT PRIMARY KEY,
        done_at REAL NOT NULL
    );
    "#,
    // v14: `muistio_index_text` blanks out `[REDACTED:<kind>]` placeholders
    // (see `redact::searchable`), so the index is filled again the same way.
    r#"
    INSERT INTO memory_fts(memory_fts) VALUES ('delete-all');
    INSERT INTO memory_fts(rowid, title, body, aliases)
        SELECT id, muistio_index_text(title), muistio_index_text(body), muistio_index_text(aliases)
        FROM memory;
    "#, // v15: what `sync` needs to keep machines in step. `deleted_uid`: the
    // uids of memories deleted for good (`forget --hard`, or a deletion that
    // arrived by sync), filled by a trigger so no delete path can miss it;
    // sync writes a tombstone for each, and never brings one back.
    // `source_hash`: the note file a memory was last imported from, so an
    // import of an unchanged note leaves a newer edit (made here or synced
    // in) alone; kept with a deletion, so an import of the note it was
    // deleted with does not bring it back.
    r#"
    ALTER TABLE memory ADD COLUMN source_hash TEXT;
    CREATE TABLE deleted_uid (
        uid         TEXT PRIMARY KEY,
        deleted_at  TEXT NOT NULL,
        source_hash TEXT
    );
    CREATE TRIGGER memory_deleted_uid AFTER DELETE ON memory WHEN old.uid IS NOT NULL BEGIN
        INSERT OR REPLACE INTO deleted_uid (uid, deleted_at, source_hash)
            VALUES (old.uid, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), old.source_hash);
    END;
    -- A uid in use is alive: a deletion that arrived earlier no longer
    -- holds once a newer copy of the memory is written here.
    CREATE TRIGGER memory_uid_alive_insert AFTER INSERT ON memory WHEN new.uid IS NOT NULL BEGIN
        DELETE FROM deleted_uid WHERE uid = new.uid;
    END;
    CREATE TRIGGER memory_uid_alive_update AFTER UPDATE OF uid ON memory WHEN new.uid IS NOT NULL BEGIN
        DELETE FROM deleted_uid WHERE uid = new.uid;
    END;
    "#,
    // v16: the index triggers call `muistio_index_text_v2`. Every build
    // since v10 registered `muistio_index_text`, each with its own idea of
    // what to index (v14 blanked placeholders), so a process opened before
    // an upgrade kept writing the index its own way and nothing noticed. A
    // name no older build has makes such a process's write fail instead.
    // When what the function returns changes, it gets a new name and a
    // migration like this one (a test pins its output).
    r#"
    DROP TRIGGER memory_ai;
    DROP TRIGGER memory_ad;
    DROP TRIGGER memory_au;
    CREATE TRIGGER memory_ai AFTER INSERT ON memory BEGIN
        INSERT INTO memory_fts(rowid, title, body, aliases) VALUES (new.id,
            muistio_index_text_v2(new.title), muistio_index_text_v2(new.body),
            muistio_index_text_v2(new.aliases));
    END;
    CREATE TRIGGER memory_ad AFTER DELETE ON memory BEGIN
        INSERT INTO memory_fts(memory_fts, rowid, title, body, aliases) VALUES ('delete', old.id,
            muistio_index_text_v2(old.title), muistio_index_text_v2(old.body),
            muistio_index_text_v2(old.aliases));
    END;
    CREATE TRIGGER memory_au AFTER UPDATE OF title, body, aliases ON memory BEGIN
        INSERT INTO memory_fts(memory_fts, rowid, title, body, aliases) VALUES ('delete', old.id,
            muistio_index_text_v2(old.title), muistio_index_text_v2(old.body),
            muistio_index_text_v2(old.aliases));
        INSERT INTO memory_fts(rowid, title, body, aliases) VALUES (new.id,
            muistio_index_text_v2(new.title), muistio_index_text_v2(new.body),
            muistio_index_text_v2(new.aliases));
    END;
    INSERT INTO memory_fts(memory_fts) VALUES ('delete-all');
    INSERT INTO memory_fts(rowid, title, body, aliases)
        SELECT id, muistio_index_text_v2(title), muistio_index_text_v2(body),
            muistio_index_text_v2(aliases)
        FROM memory;
    "#,
    // v17: a suggestion offered from another tool's record (a claude-mem
    // observation) keeps that record's source key. Approved, the memory
    // gets it, so an import on a machine it syncs to finds it there;
    // rejected, the key's uid is kept as deleted, so sync carries the "no"
    // and no import brings the record back.
    r#"
    ALTER TABLE suggestion ADD COLUMN source_key TEXT;
    "#,
    // v18: a pair doctor listed that someone checked and kept as two
    // memories (`muistio keep-both`). `fingerprint` is a hash of both
    // memories' titles and bodies at that moment: an edit of either brings
    // the pair back, since what was checked is no longer what is there.
    // Local to this store; sync does not carry it.
    r#"
    CREATE TABLE doctor_kept (
        a           INTEGER NOT NULL REFERENCES memory(id) ON DELETE CASCADE,
        b           INTEGER NOT NULL REFERENCES memory(id) ON DELETE CASCADE,
        fingerprint TEXT NOT NULL,
        kept_at     TEXT NOT NULL,
        PRIMARY KEY (a, b),
        CHECK (a < b)
    );
    "#,
];

/// Sessions whose last injection is older than this many days are folded
/// into `injection_summary` and leave the injection log.
/// The schema version this build knows.
pub fn build_schema() -> usize {
    MIGRATIONS.len()
}

pub const LOG_KEEP_DAYS: f64 = 90.0;

/// The `source_hash` of a memory with a source key that came by sync and
/// was not imported here since.
pub const SYNCED: &str = "synced";

/// The base session of a context key (`session` or `session/agent`).
const BASE_SESSION: &str = "CASE WHEN instr(session_id, '/') > 0 \
     THEN substr(session_id, 1, instr(session_id, '/') - 1) ELSE session_id END";

/// Migrations (1-based versions) that rewrite most of the store: v10 and
/// v14 fill the index again, v11 rewrites every row, v12 rebuilds an index. Upgrading
/// an existing store through one of them leaves its old pages free, often
/// a quarter of the file or more, so the upgrade ends with a VACUUM.
const REWRITING: &[usize] = &[10, 11, 12, 14, 16];

pub struct Store {
    conn: Connection,
}

pub struct DoctorReport {
    pub schema_version: usize,
    pub memory_count: i64,
    pub fts5: bool,
}

/// Filter for [`Store::list`].
#[derive(Clone, Debug)]
pub struct ListFilter {
    pub scope: Scope,
    pub kind: Option<Kind>,
    /// Empty means active and suspect.
    pub statuses: Vec<Status>,
    pub limit: usize,
}

impl Default for ListFilter {
    fn default() -> Self {
        Self {
            scope: Scope::All,
            kind: None,
            statuses: Vec::new(),
            limit: 100,
        }
    }
}

/// The current time as a Julian day number, the unit SQLite's `julianday()`
/// uses. Passing it in keeps ranking deterministic in tests.
pub fn julian_now() -> f64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    secs / 86_400.0 + 2_440_587.5
}

const MEMORY_COLS: &str = "m.id, m.kind, m.origin, m.title, m.body, m.project, m.status, \
     m.status_reason, m.confidence, m.created_at, m.updated_at, m.source_key, m.aliases";

/// Aliases are stored one per line.
pub(crate) fn join_aliases(aliases: &[String]) -> String {
    aliases
        .iter()
        .map(|a| a.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|a| !a.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn split_aliases(stored: &str) -> Vec<String> {
    stored
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect()
}

fn memory_from_row(r: &Row<'_>) -> rusqlite::Result<Memory> {
    Ok(Memory {
        id: r.get(0)?,
        kind: r.get(1)?,
        origin: r.get(2)?,
        title: r.get(3)?,
        body: r.get(4)?,
        project: r.get(5)?,
        status: r.get(6)?,
        status_reason: r.get(7)?,
        confidence: r.get(8)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
        source_key: r.get(11)?,
        aliases: split_aliases(&r.get::<_, String>(12)?),
        anchors: Vec::new(),
    })
}

const ANCHOR_COLS: &str = "id, memory_id, kind, target, path, line_start, line_end, fingerprint, \
     file_size, file_mtime, state, reason, checked_at, verified_at";

fn anchor_from_row(r: &Row<'_>) -> rusqlite::Result<Anchor> {
    Ok(Anchor {
        id: r.get(0)?,
        memory_id: r.get(1)?,
        kind: r.get(2)?,
        target: r.get(3)?,
        path: r.get(4)?,
        line_start: r.get(5)?,
        line_end: r.get(6)?,
        fingerprint: r.get(7)?,
        file_size: r.get(8)?,
        file_mtime: r.get(9)?,
        state: r.get(10)?,
        reason: r.get(11)?,
        checked_at: r.get(12)?,
        verified_at: r.get(13)?,
    })
}

const SUGGESTION_COLS: &str =
    "id, kind, title, body, project, session_id, status, memory_id, created_at, source_key";

fn suggestion_from_row(r: &Row<'_>) -> rusqlite::Result<Suggestion> {
    Ok(Suggestion {
        id: r.get(0)?,
        kind: r.get(1)?,
        title: r.get(2)?,
        body: r.get(3)?,
        project: r.get(4)?,
        session_id: r.get(5)?,
        status: r.get(6)?,
        memory_id: r.get(7)?,
        created_at: r.get(8)?,
        source_key: r.get(9)?,
    })
}

/// SQL fragment (starting with ` AND`) restricting `m.project` to `scope`.
pub(crate) fn scope_sql(scope: &Scope, params: &mut Vec<Value>) -> String {
    match scope {
        Scope::All => String::new(),
        Scope::Global => " AND m.project IS NULL".to_string(),
        Scope::Project(p) => {
            params.push(Value::Text(p.clone()));
            format!(" AND (m.project IS NULL OR m.project = ?{})", params.len())
        }
    }
}

/// Keep the `-wal` file when the last connection closes. Hooks open and close
/// the database once per process; without this every call recreates the WAL
/// and shared-memory files, which costs several milliseconds on Windows.
/// Best effort: on failure SQLite simply keeps its default.
fn persist_wal(conn: &Connection) {
    let mut on: std::os::raw::c_int = 1;
    // SAFETY: `handle()` is the live connection owned by `conn`; the file
    // control reads one int through the pointer, which outlives the call.
    unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_PERSIST_WAL,
            (&raw mut on).cast(),
        );
    }
}

/// Switch the store to WAL (a no-op when it already is, as every store
/// Muistio created is). Two connections switching a store at once (a new
/// store opened by a hook and the MCP server together) make SQLite answer
/// one of them `SQLITE_BUSY` at once, without its busy handler, to avoid a
/// deadlock; that one tries again for up to two seconds.
fn set_wal(conn: &Connection) -> rusqlite::Result<()> {
    let mut tries = 0;
    loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0)) {
            Ok(_) => return Ok(()),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy && tries < 40 =>
            {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
}

/// What the index holds for `text` (`muistio_index_text_v2`).
fn index_text(text: &str) -> String {
    let text = crate::redact::searchable(text);
    crate::cjk::index_text(&text).into_owned()
}

const NOW_SQL: &str = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";

/// Whether this process is upgrading a store, or waiting for another
/// process that is.
static UPGRADING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// See [`UPGRADING`]. A hook past its time limit does not give up then.
pub fn upgrading() -> bool {
    UPGRADING.load(std::sync::atomic::Ordering::SeqCst)
}

/// How long one hook may wait for other processes' writes, in all, and how
/// long it has. Shared with the hook's watchdog thread, which reports it.
#[derive(Default)]
pub struct LockWait {
    budget_ms: std::sync::atomic::AtomicU64,
    waited_ms: std::sync::atomic::AtomicU64,
    gave_up: std::sync::atomic::AtomicBool,
}

impl LockWait {
    /// Milliseconds waited so far, and whether the budget ran out and the
    /// hook went on without the lock.
    pub fn waited(&self) -> (u64, bool) {
        use std::sync::atomic::Ordering::SeqCst;
        (self.waited_ms.load(SeqCst), self.gave_up.load(SeqCst))
    }
}

thread_local! {
    static LOCK_WAIT: std::cell::RefCell<std::sync::Arc<LockWait>> =
        std::cell::RefCell::new(std::sync::Arc::new(LockWait::default()));
}

/// Give the hook on this thread `ms` in all to wait for the store's write
/// lock, across every statement and every connection it opens with
/// [`Store::open_for_hook`]; 0 goes back to the usual wait per statement.
/// Returns the counters, new for this hook.
///
/// SQLite's own timeout is per statement. A hook makes several small writes
/// (what it showed, what was used, the work log), so while another process
/// held the lock each of them waited the full timeout in turn, and a hook
/// that should take milliseconds ran past the time its agent allows and
/// lost its answer. None of those writes is worth that: once the budget is
/// spent, every later write fails at once and the hook still answers.
pub fn set_lock_wait_budget(ms: u64) -> std::sync::Arc<LockWait> {
    let fresh = std::sync::Arc::new(LockWait {
        budget_ms: std::sync::atomic::AtomicU64::new(ms),
        ..LockWait::default()
    });
    LOCK_WAIT.with(|w| *w.borrow_mut() = fresh.clone());
    fresh
}

/// SQLite's busy handler for a hook: wait a little more, within the budget.
fn wait_within_budget(_tries: i32) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    const STEP_MS: u64 = 20;
    LOCK_WAIT.with(|w| {
        let state = w.borrow();
        let (budget, waited) = (state.budget_ms.load(SeqCst), state.waited_ms.load(SeqCst));
        if waited >= budget {
            state.gave_up.store(true, SeqCst);
            return false;
        }
        let step = STEP_MS.min(budget - waited);
        std::thread::sleep(std::time::Duration::from_millis(step));
        state.waited_ms.store(waited + step, SeqCst);
        true
    })
}

impl Store {
    /// Open (creating if needed) the database and bring its schema up to date.
    pub fn open(path: &Path) -> Result<Self> {
        crate::paths::log_beside(path);
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let conn =
            Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        Self::from_connection(conn).map_err(|e| damaged_hint(e, path))
    }

    /// Open for a hook: like [`Store::open`], but closing does not
    /// checkpoint the WAL into the database file. That checkpoint fsyncs
    /// the database, which on Windows cost 7 to 20 ms per hook process, and
    /// the empty WAL it leaves makes the next hook's first commit pay for a
    /// fresh WAL header too. Committed data is safe either way (it is in the
    /// WAL); SQLite still checkpoints when the WAL reaches 1 000 pages, and
    /// any other muistio command checkpoints when it closes.
    pub fn open_for_hook(path: &Path) -> Result<Self> {
        let store = Self::open(path)?;
        if LOCK_WAIT.with(|w| {
            w.borrow()
                .budget_ms
                .load(std::sync::atomic::Ordering::SeqCst)
        }) > 0
        {
            // Replaces the per-statement timeout set on every connection.
            store.conn.busy_handler(Some(wait_within_budget))?;
        }
        store.conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    /// An in-memory copy of the database at `path`, which is opened read-only
    /// and never changed. Used by `muistio eval`, whose hook runs write to the
    /// injection log and may move memories to suspect.
    pub fn open_copy(path: &Path) -> Result<Self> {
        anyhow::ensure!(path.exists(), "no database at {}", path.display());
        let src = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let mut dst = Connection::open_in_memory()?;
        rusqlite::backup::Backup::new(&src, &mut dst)?
            .run_to_completion(1024, std::time::Duration::ZERO, None)
            .with_context(|| format!("cannot copy {}", path.display()))?;
        drop(src);
        Self::from_connection(dst)
    }

    fn from_connection(mut conn: Connection) -> Result<Self> {
        // synchronous=NORMAL is durable across application crashes in WAL mode
        // and saves an fsync per hook call. mmap: every hook is a new process
        // with a cold page cache, and a search reads many FTS pages; mapped
        // reads skip a system call per page (about 40% of a search on a
        // store of 6 000 memories, measured on Windows).
        conn.execute_batch("PRAGMA busy_timeout = 2000;")?;
        set_wal(&conn).context("cannot set up the database connection")?;
        conn.execute_batch(
            "PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; \
             PRAGMA journal_size_limit = 0; PRAGMA mmap_size = 268435456;",
        )
        .context("cannot set up the database connection")?;
        persist_wal(&conn);
        // `muistio_index_text` only for migrations v10 and v14, which call it
        // before v16 renames it (see v16).
        for name in ["muistio_index_text", "muistio_index_text_v2"] {
            conn.create_scalar_function(
                name,
                1,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8
                    | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
                |ctx| {
                    let text: String = ctx.get::<Option<String>>(0)?.unwrap_or_default();
                    Ok(index_text(&text))
                },
            )?;
        }
        // The schema this build knows; see `guard_writes`.
        conn.create_scalar_function(
            "muistio_build_schema",
            0,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |_| Ok(MIGRATIONS.len() as i64),
        )?;
        conn.create_scalar_function(
            "muistio_size",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                let text: String = ctx.get::<Option<String>>(0)?.unwrap_or_default();
                Ok(crate::cjk::ranking_len(&text))
            },
        )?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    pub fn schema_version(&self) -> Result<usize> {
        let v: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        Ok(v as usize)
    }

    pub fn doctor(&self) -> Result<DoctorReport> {
        let memory_count = self
            .conn
            .query_row("SELECT count(*) FROM memory", [], |r| r.get(0))?;
        let fts5 = self
            .conn
            .query_row(
                "SELECT count(*) FROM memory_fts WHERE memory_fts MATCH 'x'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .is_ok();
        Ok(DoctorReport {
            schema_version: self.schema_version()?,
            memory_count,
            fts5,
        })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// A write transaction, started with `BEGIN IMMEDIATE`: it takes the
    /// write lock up front, waiting out the busy timeout. A deferred
    /// transaction that reads first and then writes asks for the lock
    /// midway, and SQLite answers that upgrade with SQLITE_BUSY at once,
    /// without waiting (it could deadlock otherwise), so concurrent
    /// `remember`s failed in a few hundred milliseconds. Every write
    /// transaction goes through here; a test keeps it that way.
    ///
    /// A long-lived process (the MCP server) keeps its connection open
    /// while a newer muistio upgrades the database; it would then write
    /// rows the way an older schema wanted. So every write checks the
    /// schema first and stops with a message instead.
    pub fn write_tx(&self) -> Result<rusqlite::Transaction<'_>> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let v: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            v as usize <= MIGRATIONS.len(),
            "a newer muistio upgraded the database to schema v{v} (this one knows v{}); \
             restart this Claude Code session",
            MIGRATIONS.len()
        );
        Ok(tx)
    }

    /// One memory with its anchors, retired ones included.
    pub fn get(&self, id: i64) -> Result<Option<Memory>> {
        Ok(self.get_many(&[id])?.pop())
    }

    /// Memories by id, in the order given; unknown ids are skipped.
    pub fn get_many(&self, ids: &[i64]) -> Result<Vec<Memory>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let sql = format!("SELECT {MEMORY_COLS} FROM memory m WHERE m.id IN ({list})");
        let mut stmt = self.conn.prepare(&sql)?;
        let mut by_id: HashMap<i64, Memory> = stmt
            .query_map([], memory_from_row)?
            .map(|m| m.map(|m| (m.id, m)))
            .collect::<rusqlite::Result<_>>()?;
        let mut anchors = self.anchors_for(ids)?;
        Ok(ids
            .iter()
            .filter_map(|id| {
                let mut m = by_id.remove(id)?;
                m.anchors = anchors.remove(id).unwrap_or_default();
                Some(m)
            })
            .collect())
    }

    /// Ids of the memories written around `id` in `scope`, oldest first:
    /// up to `before` written before it, `id` itself, up to `after` written
    /// after it. Active and suspect memories only (and `id` in any state).
    /// Empty when `id` does not exist.
    pub fn timeline(
        &self,
        id: i64,
        scope: &Scope,
        before: usize,
        after: usize,
    ) -> Result<Vec<i64>> {
        let Some(at): Option<String> = self
            .conn
            .query_row("SELECT created_at FROM memory WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?
        else {
            return Ok(Vec::new());
        };
        let side = |cmp: &str, order: &str, n: usize| -> Result<Vec<i64>> {
            let mut params: Vec<Value> = vec![Value::Text(at.clone()), Value::Integer(id)];
            let sql = format!(
                "SELECT m.id FROM memory m WHERE m.status IN ('active', 'suspect') \
                 AND (m.created_at, m.id) {cmp} (?1, ?2){} \
                 ORDER BY m.created_at {order}, m.id {order} LIMIT {n}",
                scope_sql(scope, &mut params)
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let ids = stmt
                .query_map(rusqlite::params_from_iter(params), |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            Ok(ids)
        };
        let mut out = side("<", "DESC", before)?;
        out.reverse();
        out.push(id);
        out.extend(side(">", "ASC", after)?);
        Ok(out)
    }

    /// Memories matching `filter`, newest first, with anchors.
    pub fn list(&self, filter: &ListFilter) -> Result<Vec<Memory>> {
        let mut params: Vec<Value> = Vec::new();
        let mut sql = format!("SELECT {MEMORY_COLS} FROM memory m WHERE 1=1");
        sql.push_str(&scope_sql(&filter.scope, &mut params));
        if let Some(kind) = filter.kind {
            params.push(Value::Text(kind.as_str().into()));
            sql.push_str(&format!(" AND m.kind = ?{}", params.len()));
        }
        let statuses: Vec<Status> = if filter.statuses.is_empty() {
            vec![Status::Active, Status::Suspect]
        } else {
            filter.statuses.clone()
        };
        let quoted = statuses
            .iter()
            .map(|s| format!("'{}'", s.as_str()))
            .collect::<Vec<_>>()
            .join(",");
        sql.push_str(&format!(" AND m.status IN ({quoted})"));
        params.push(Value::Integer(filter.limit as i64));
        sql.push_str(&format!(" ORDER BY m.id DESC LIMIT ?{}", params.len()));
        let mut stmt = self.conn.prepare(&sql)?;
        let mut out: Vec<Memory> = stmt
            .query_map(params_from_iter(params), memory_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        let ids: Vec<i64> = out.iter().map(|m| m.id).collect();
        let mut anchors = self.anchors_for(&ids)?;
        for m in &mut out {
            m.anchors = anchors.remove(&m.id).unwrap_or_default();
        }
        Ok(out)
    }

    /// Anchors of the given memories, keyed by memory id, in id order.
    pub fn anchors_for(&self, memory_ids: &[i64]) -> Result<HashMap<i64, Vec<Anchor>>> {
        let mut out: HashMap<i64, Vec<Anchor>> = HashMap::new();
        if memory_ids.is_empty() {
            return Ok(out);
        }
        let list = memory_ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let sql =
            format!("SELECT {ANCHOR_COLS} FROM anchor WHERE memory_id IN ({list}) ORDER BY id");
        let mut stmt = self.conn.prepare(&sql)?;
        for a in stmt.query_map([], anchor_from_row)? {
            let a = a?;
            out.entry(a.memory_id).or_default().push(a);
        }
        Ok(out)
    }

    /// Soft delete: the memory stays in the database (and in `show`) but is
    /// never searched or injected again. Returns false if no such active or
    /// suspect memory exists.
    pub fn retire(&self, id: i64, reason: Option<&str>) -> Result<bool> {
        let n = self.conn.execute(
            &format!(
                "UPDATE memory SET status = 'retired', status_reason = ?2, updated_at = {NOW_SQL} \
                 WHERE id = ?1 AND status != 'retired'"
            ),
            params![id, reason.unwrap_or("forgotten")],
        )?;
        Ok(n == 1)
    }

    /// Record that the pair `a`, `b` was checked and both stay (see
    /// `doctor_kept`). `fingerprint` is [`crate::doctor::fingerprint`] of
    /// the pair as it is now; keeping it again refreshes it.
    pub fn keep_pair(&self, a: i64, b: i64, fingerprint: &str) -> Result<()> {
        let (a, b) = (a.min(b), a.max(b));
        self.conn.execute(
            &format!(
                "INSERT INTO doctor_kept (a, b, fingerprint, kept_at) VALUES (?1, ?2, ?3, {NOW_SQL}) \
                 ON CONFLICT (a, b) DO UPDATE SET fingerprint = excluded.fingerprint, \
                 kept_at = excluded.kept_at"
            ),
            params![a, b, fingerprint],
        )?;
        Ok(())
    }

    /// Undo [`Store::keep_pair`]. Returns false if the pair was not kept.
    pub fn unkeep_pair(&self, a: i64, b: i64) -> Result<bool> {
        let n = self.conn.execute(
            "DELETE FROM doctor_kept WHERE a = ?1 AND b = ?2",
            params![a.min(b), a.max(b)],
        )?;
        Ok(n == 1)
    }

    /// Every kept pair: (a, b, fingerprint, kept_at), with a < b.
    pub fn kept_pairs(&self) -> Result<Vec<(i64, i64, String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT a, b, fingerprint, kept_at FROM doctor_kept ORDER BY a, b")?;
        let out = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(out)
    }

    /// Links from `id`: (relation, other id), ordered.
    pub fn links_from(&self, id: i64) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT relation, to_id FROM link WHERE from_id = ?1 ORDER BY relation, to_id",
        )?;
        let out = stmt
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(out)
    }

    /// Uids of memories deleted for good, with when (see migration v15).
    pub fn deleted_uids(&self) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT uid, deleted_at FROM deleted_uid")?;
        let uids = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(uids)
    }

    /// Record that the memory with `uid` was deleted at `at`. With `latest`,
    /// an earlier record keeps a later time it already has.
    pub fn record_deleted(&self, uid: &str, at: &str, latest: bool) -> Result<()> {
        let keep = if latest {
            "max(deleted_at, excluded.deleted_at)"
        } else {
            "excluded.deleted_at"
        };
        self.conn.execute(
            &format!(
                "INSERT INTO deleted_uid (uid, deleted_at) VALUES (?1, ?2) \
                 ON CONFLICT(uid) DO UPDATE SET deleted_at = {keep}"
            ),
            params![uid, at],
        )?;
        Ok(())
    }

    /// The hash of the note file the memory with this source key was last
    /// imported from.
    pub fn source_hash(&self, source_key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT source_hash FROM memory WHERE source_key = ?1",
                [source_key],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Mark a memory with a source key that sync created or changed, and
    /// that no import here has a note hash for.
    pub fn mark_synced(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE memory SET source_hash = ?2 \
             WHERE id = ?1 AND source_key IS NOT NULL AND source_hash IS NULL",
            params![id, SYNCED],
        )?;
        Ok(())
    }

    /// When the memory imported under this source key last changed.
    pub fn stamp_by_source(&self, source_key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT coalesce(updated_at, created_at) FROM memory WHERE source_key = ?1",
                [source_key],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn set_deleted_hash(&self, source_key: &str, hash: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE deleted_uid SET source_hash = ?2 WHERE uid = ?1 AND source_hash IS NULL",
            params![crate::sync::uid_for_source(source_key), hash],
        )?;
        Ok(())
    }

    pub fn set_source_hash(&self, source_key: &str, hash: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE memory SET source_hash = ?2 WHERE source_key = ?1",
            params![source_key, hash],
        )?;
        Ok(())
    }

    /// Hard delete: removes the memory, its anchors, links and injection log.
    /// A synced memory's uid is kept in `deleted_uid`, so sync deletes it on
    /// the other machines too instead of bringing it back; so is an imported
    /// one's (its uid comes from its source key), so a later import of the
    /// same note does not bring it back either.
    pub fn delete(&self, id: i64) -> Result<bool> {
        let tx = self.write_tx()?;
        let key: Option<Option<String>> = tx
            .query_row(
                "SELECT source_key FROM memory WHERE id = ?1 AND uid IS NULL",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(Some(key)) = key {
            tx.execute(
                "UPDATE memory SET uid = ?2 WHERE id = ?1",
                params![id, crate::sync::uid_for_source(&key)],
            )?;
        }
        let gone = tx.execute("DELETE FROM memory WHERE id = ?1", [id])? == 1;
        tx.commit()?;
        Ok(gone)
    }

    /// Date a memory written just now to when what it records happened
    /// (`at`, earlier than now): an imported record keeps its own time.
    pub fn backdate(&self, id: i64, at: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE memory SET created_at = ?2, updated_at = NULL \
             WHERE id = ?1 AND julianday(?2) IS NOT NULL AND ?2 < created_at",
            params![id, at],
        )?;
        Ok(())
    }

    /// The project of the memory with this source key: `None` when there
    /// is no such memory, `Some(None)` when it is global.
    pub fn project_by_source(&self, source_key: &str) -> Result<Option<Option<String>>> {
        Ok(self
            .conn
            .query_row(
                "SELECT project FROM memory WHERE source_key = ?1",
                [source_key],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Whether a memory (of any status) has this source key.
    pub fn has_source(&self, source_key: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM memory WHERE source_key = ?1",
                [source_key],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Whether the memory imported under this source key was deleted for
    /// good, and if so the hash of the note it was last imported from
    /// (`None` inside when not known).
    pub fn deleted_source(&self, source_key: &str) -> Result<Option<Option<String>>> {
        Ok(self
            .conn
            .query_row(
                "SELECT source_hash FROM deleted_uid WHERE uid = ?1",
                [crate::sync::uid_for_source(source_key)],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Set active/suspect with a reason. Retired memories are left alone.
    pub fn set_status(&self, id: i64, status: Status, reason: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE memory SET status = ?2, status_reason = ?3 WHERE id = ?1 AND status != 'retired'",
            params![id, status, reason],
        )?;
        Ok(())
    }

    /// Record the result of checking one anchor. `matched` also moves
    /// `verified_at`, the last time the source was seen unchanged.
    #[allow(clippy::too_many_arguments)]
    pub fn record_anchor_check(
        &self,
        anchor_id: i64,
        state: AnchorState,
        reason: Option<&str>,
        file_size: Option<i64>,
        file_mtime: Option<i64>,
        matched: bool,
    ) -> Result<()> {
        self.conn.execute(
            &format!(
                "UPDATE anchor SET state = ?2, reason = ?3, file_size = ?4, file_mtime = ?5, checked_at = {NOW_SQL}, \
                 verified_at = CASE WHEN ?6 THEN {NOW_SQL} ELSE verified_at END WHERE id = ?1"
            ),
            params![anchor_id, state, reason, file_size, file_mtime, matched],
        )?;
        Ok(())
    }

    /// Point an anchor at a new path (its file was renamed).
    pub(crate) fn move_anchor(&self, anchor_id: i64, path: &str, target: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE anchor SET path = ?2, target = ?3 WHERE id = ?1",
            params![anchor_id, path, target],
        )?;
        Ok(())
    }

    /// Memory ids (active or suspect) with a file_span or symbol anchor on `path`.
    pub fn memories_anchored_at(&self, path: &str, scope: &Scope) -> Result<Vec<i64>> {
        let mut params = vec![Value::Text(path.to_string())];
        let sql = format!(
            "SELECT DISTINCT m.id FROM anchor a JOIN memory m INDEXED BY memory_hot ON m.id = a.memory_id \
             WHERE a.path = ?1 AND a.kind IN ('file_span', 'symbol') AND m.status != 'retired'{} \
             ORDER BY m.id",
            scope_sql(scope, &mut params)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let ids = stmt
            .query_map(params_from_iter(params), |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// Record that these memories were injected into a session.
    pub fn log_injection(&self, session_id: &str, hook: &str, items: &[(i64, u32)]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let tx = self.write_tx()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO injection_log (memory_id, session_id, hook, tokens) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (id, tokens) in items {
                stmt.execute(params![id, session_id, hook, tokens])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Memory ids already injected into this session.
    /// Mark memories injected earlier in this session as used: they were
    /// relevant again later. Returns how many log rows changed.
    pub fn mark_used(&self, session_id: &str, ids: &[i64]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        Ok(self.conn.execute(
            &format!(
                "UPDATE injection_log SET used = 1 \
                 WHERE session_id = ?1 AND used IS NULL AND memory_id IN ({list})"
            ),
            [session_id],
        )?)
    }

    /// For each memory that was ever used, in how many sessions.
    /// Set `index_pos` for the memories with the given `source_key`s (a
    /// position, or None for "not linked in the index"). Other memories are
    /// not touched. Writes only rows that change; returns how many did.
    pub fn set_index_positions(&self, positions: &HashMap<String, Option<i64>>) -> Result<usize> {
        let tx = self.write_tx()?;
        let mut changed = 0;
        {
            let mut read = tx.prepare("SELECT id, index_pos FROM memory WHERE source_key = ?1")?;
            let mut write = tx.prepare("UPDATE memory SET index_pos = ?2 WHERE id = ?1")?;
            for (key, wanted) in positions {
                let row: Option<(i64, Option<i64>)> = read
                    .query_row([key], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                if let Some((id, stored)) = row
                    && stored != *wanted
                {
                    write.execute(params![id, wanted])?;
                    changed += 1;
                }
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn usage_counts(&self) -> Result<HashMap<i64, u32>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            // A context key is `session` or `session/agent`; usage counts
            // sessions, not the subagents inside one. Pruned sessions are
            // whole sessions, so the two parts never count one twice.
            "SELECT memory_id, sum(n) FROM ( \
             SELECT memory_id, count(DISTINCT {BASE_SESSION}) AS n \
             FROM injection_log INDEXED BY injection_used WHERE used = 1 GROUP BY memory_id \
             UNION ALL SELECT memory_id, used_sessions FROM injection_summary \
             WHERE used_sessions > 0) GROUP BY memory_id"
        ))?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Memories injected into this context since its last reset: what the
    /// model can still see.
    pub fn injected_in_session(&self, session_id: &str) -> Result<HashSet<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT memory_id FROM injection_log WHERE session_id = ?1 AND id > \
             coalesce((SELECT max(after_id) FROM context_reset WHERE session_id = ?1), 0)",
        )?;
        let ids = stmt
            .query_map([session_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// Forget what this context has seen (compaction, /clear): later hooks
    /// may inject those memories again.
    pub fn reset_context(&self, session_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO context_reset (session_id, after_id) \
             VALUES (?1, coalesce((SELECT max(id) FROM injection_log), 0))",
            [session_id],
        )?;
        Ok(())
    }

    /// Fold sessions whose last injection is older than `keep_days` into
    /// `injection_summary` and delete their log rows and context resets.
    /// Runs at most once a day (`housekeeping`); returns the rows deleted.
    ///
    /// Whole base sessions go, never part of one, so a session is counted
    /// either in the summary or in the log. The session holding the newest
    /// row always stays: row ids are not AUTOINCREMENT, and an emptied log
    /// would hand out ids a surviving `context_reset.after_id` still hides.
    pub fn prune_log(&self, now: f64, keep_days: f64) -> Result<usize> {
        let done: Option<f64> = self
            .conn
            .query_row(
                "SELECT done_at FROM housekeeping WHERE name = 'prune_log'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if done.is_some_and(|d| now - d < 1.0) {
            return Ok(0);
        }
        let cutoff = now - keep_days;
        let tx = self.write_tx()?;
        // Cheap test first: the oldest row by id.
        let oldest: Option<f64> = tx
            .query_row(
                "SELECT julianday(at) FROM injection_log ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let mut deleted = 0;
        if oldest.is_some_and(|o| o < cutoff) {
            tx.execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS prune_base (base TEXT PRIMARY KEY); \
                 DELETE FROM temp.prune_base; \
                 CREATE TEMP TABLE IF NOT EXISTS prune_rows (id INTEGER PRIMARY KEY); \
                 DELETE FROM temp.prune_rows;",
            )?;
            tx.execute(
                &format!(
                    "INSERT INTO temp.prune_base SELECT base FROM ( \
                     SELECT {BASE_SESSION} AS base, max(julianday(at)) AS last \
                     FROM injection_log GROUP BY base) \
                     WHERE last < ?1 AND base != (SELECT {BASE_SESSION} FROM injection_log \
                     WHERE id = (SELECT max(id) FROM injection_log))"
                ),
                [cutoff],
            )?;
            tx.execute_batch(&format!(
                "INSERT INTO temp.prune_rows SELECT id FROM injection_log \
                 WHERE {BASE_SESSION} IN (SELECT base FROM temp.prune_base); \
                 INSERT INTO injection_summary (memory_id, injected, used_sessions, last_at) \
                 SELECT memory_id, count(*), \
                 count(DISTINCT CASE WHEN used = 1 THEN {BASE_SESSION} END), max(at) \
                 FROM injection_log WHERE id IN (SELECT id FROM temp.prune_rows) \
                 GROUP BY memory_id \
                 ON CONFLICT (memory_id) DO UPDATE SET \
                 injected = injected + excluded.injected, \
                 used_sessions = used_sessions + excluded.used_sessions, \
                 last_at = max(last_at, excluded.last_at); \
                 DELETE FROM context_reset \
                 WHERE {BASE_SESSION} IN (SELECT base FROM temp.prune_base);"
            ))?;
            deleted = tx.execute(
                "DELETE FROM injection_log WHERE id IN (SELECT id FROM temp.prune_rows)",
                [],
            )?;
        }
        tx.execute(
            "INSERT INTO housekeeping (name, done_at) VALUES ('prune_log', ?1) \
             ON CONFLICT (name) DO UPDATE SET done_at = excluded.done_at",
            [now],
        )?;
        tx.commit()?;
        Ok(deleted)
    }

    pub fn injection_count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT count(*) FROM injection_log", [], |r| r.get(0))?)
    }

    /// Store a pending suggestion. Returns `None` if the same text was
    /// suggested before (pending, approved or rejected): a rejected lesson is
    /// not suggested again.
    pub fn insert_suggestion(
        &self,
        kind: Kind,
        title: &str,
        body: &str,
        project: Option<&str>,
        session_id: Option<&str>,
        source_key: Option<&str>,
    ) -> Result<Option<i64>> {
        let key = text_key(body);
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO suggestion \
             (kind, title, body, project, session_id, text_key, source_key) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![kind, title, body, project, session_id, key, source_key],
        )?;
        Ok((n == 1).then(|| self.conn.last_insert_rowid()))
    }

    /// Whether a suggestion (pending, approved or rejected) holds this
    /// body: [`text_key`] of it, as [`Store::insert_suggestion`] keys it.
    pub fn suggested_body(&self, body: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM suggestion WHERE text_key = ?1",
                [text_key(body)],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Whether any suggestion was made under this session id.
    pub fn suggested_in_session(&self, session_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM suggestion WHERE session_id = ?1 LIMIT 1",
                [session_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn suggestion(&self, id: i64) -> Result<Option<Suggestion>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {SUGGESTION_COLS} FROM suggestion WHERE id = ?1"),
                [id],
                suggestion_from_row,
            )
            .optional()?)
    }

    /// Close pending suggestions whose record was decided elsewhere (sync
    /// brought a memory with its key, or its key's deletion): approved or
    /// rejected as there. An event with the key is only an import (no one
    /// approved it): the suggestion waits, and approving it makes the event
    /// the decision. Returns how many.
    pub fn settle_suggestions(&self) -> Result<usize> {
        let pending: Vec<(i64, String)> = self
            .conn
            .prepare(
                "SELECT id, source_key FROM suggestion \
                 WHERE status = 'pending' AND source_key IS NOT NULL",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut settled = 0;
        for (id, key) in pending {
            settled += self.conn.execute(
                &format!(
                    "UPDATE suggestion SET status = 'approved', decided_at = {NOW_SQL}, \
                     memory_id = (SELECT id FROM memory WHERE source_key = ?2) \
                     WHERE id = ?1 AND EXISTS \
                     (SELECT 1 FROM memory WHERE source_key = ?2 AND kind != 'event')"
                ),
                params![id, key],
            )?;
            if self.deleted_source(&key)?.is_some() {
                settled += self.conn.execute(
                    &format!(
                        "UPDATE suggestion SET status = 'rejected', decided_at = {NOW_SQL} \
                         WHERE id = ?1 AND status = 'pending'"
                    ),
                    [id],
                )?;
            }
        }
        Ok(settled)
    }

    pub fn suggestions(&self, status: SuggestionStatus) -> Result<Vec<Suggestion>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {SUGGESTION_COLS} FROM suggestion WHERE status = ?1 ORDER BY id"
        ))?;
        let out = stmt
            .query_map([status], suggestion_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(out)
    }

    /// Reject a pending suggestion. Returns false if it was not pending.
    /// Reject a pending suggestion. One offered from another tool's record
    /// leaves that record's uid as deleted (unless a memory holds it): sync
    /// carries the rejection to the other machines, and no import there or
    /// here brings the record back.
    pub fn reject_suggestion(&self, id: i64) -> Result<bool> {
        let tx = self.write_tx()?;
        let rejected = tx.execute(
            &format!(
                "UPDATE suggestion SET status = 'rejected', decided_at = {NOW_SQL} \
                 WHERE id = ?1 AND status = 'pending'"
            ),
            [id],
        )? == 1;
        if rejected {
            let key: Option<String> = tx.query_row(
                "SELECT source_key FROM suggestion WHERE id = ?1",
                [id],
                |r| r.get(0),
            )?;
            if let Some(key) = key {
                tx.execute(
                    &format!(
                        "INSERT INTO deleted_uid (uid, deleted_at) SELECT ?1, {NOW_SQL} \
                         WHERE NOT EXISTS (SELECT 1 FROM memory WHERE source_key = ?2) \
                         ON CONFLICT(uid) DO NOTHING"
                    ),
                    params![crate::sync::uid_for_source(&key), key],
                )?;
            }
        }
        tx.commit()?;
        Ok(rejected)
    }

    /// Count of memories that searches may return (not retired) in `scope`.
    /// Count and average length (title + body, characters) of searchable
    /// memories in `scope`, in one pass over the covering index.
    pub fn searchable_stats(&self, scope: &Scope) -> Result<(i64, f64)> {
        let mut params = Vec::new();
        let sql = format!(
            "SELECT count(*), coalesce(avg(m.size), 0) FROM memory m INDEXED BY memory_hot \
             WHERE m.status != 'retired'{}",
            scope_sql(scope, &mut params)
        );
        Ok(self.conn.query_row(&sql, params_from_iter(params), |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?)
    }

    pub fn searchable_count(&self, scope: &Scope) -> Result<i64> {
        let mut params = Vec::new();
        let sql = format!(
            "SELECT count(*) FROM memory m INDEXED BY memory_hot WHERE m.status != 'retired'{}",
            scope_sql(scope, &mut params)
        );
        Ok(self
            .conn
            .query_row(&sql, params_from_iter(params), |r| r.get(0))?)
    }
}

/// Dedup key for suggestion text: lowercase words joined by single spaces.
pub(crate) fn text_key(text: &str) -> String {
    text.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Insert a memory row and its anchors. Only [`crate::gate`] calls this.
pub(crate) fn insert_memory(conn: &Connection, new: &NewMemory, origin: Origin) -> Result<i64> {
    conn.execute(
        "INSERT INTO memory (kind, origin, title, body, project, source_key, aliases) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            new.kind,
            origin,
            new.title,
            new.body,
            new.project,
            new.source_key,
            join_aliases(&new.aliases)
        ],
    )?;
    let id = conn.last_insert_rowid();
    insert_anchors(conn, id, &new.anchors)?;
    Ok(id)
}

/// Record a link between memories (idempotent). Only [`crate::gate`] calls this.
pub(crate) fn insert_link(conn: &Connection, from: i64, to: i64, relation: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO link (from_id, to_id, relation) VALUES (?1, ?2, ?3)",
        params![from, to, relation],
    )?;
    Ok(())
}

/// Copy `from`'s anchors to `to`, skipping ones `to` already has. Only
/// [`crate::gate`] calls this.
pub(crate) fn copy_anchors(conn: &Connection, from: i64, to: i64) -> Result<usize> {
    Ok(conn.execute(
        "INSERT INTO anchor (memory_id, kind, target, path, line_start, line_end, fingerprint, \
         file_size, file_mtime, state, reason, checked_at, verified_at) \
         SELECT ?2, kind, target, path, line_start, line_end, fingerprint, file_size, file_mtime, \
         state, reason, checked_at, verified_at FROM anchor a WHERE a.memory_id = ?1 \
         AND NOT EXISTS (SELECT 1 FROM anchor b WHERE b.memory_id = ?2 AND b.kind = a.kind \
         AND b.target = a.target)",
        params![from, to],
    )?)
}

/// Replace a memory's aliases. Only [`crate::gate`] calls this.
pub(crate) fn set_aliases(conn: &Connection, id: i64, aliases: &[String]) -> Result<bool> {
    Ok(conn.execute(
        &format!("UPDATE memory SET aliases = ?2, updated_at = {NOW_SQL} WHERE id = ?1"),
        params![id, join_aliases(aliases)],
    )? == 1)
}

/// Overwrite a memory's title, body and aliases (no merge), keeping
/// everything else. Only [`crate::gate::scrub_stored`] calls this.
pub(crate) fn replace_text(
    conn: &Connection,
    id: i64,
    title: &str,
    body: &str,
    aliases: &[String],
) -> Result<()> {
    conn.execute(
        &format!("UPDATE memory SET title = ?2, body = ?3, aliases = ?4, updated_at = {NOW_SQL} WHERE id = ?1"),
        params![id, title, body, join_aliases(aliases)],
    )?;
    Ok(())
}

/// Replace a memory's content and anchors in place. Only [`crate::gate`] calls this.
/// Aliases kept plus aliases added, without case-insensitive duplicates, at
/// most `max`. Kept ones come first: a writer that re-derives aliases (an
/// import) never drops one the user added.
pub(crate) fn union_aliases(kept: &[String], added: &[String], max: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for a in kept.iter().chain(added) {
        let a = a.split_whitespace().collect::<Vec<_>>().join(" ");
        if !a.is_empty() && !out.iter().any(|o| o.to_lowercase() == a.to_lowercase()) {
            out.push(a);
        }
    }
    out.truncate(max);
    out
}

/// Update a memory written with a `source_key`. Aliases are added to the
/// stored ones, never replace them.
/// What [`update_memory`] does with the aliases already stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Aliases {
    /// Keep them and add the new ones: a re-import keeps aliases the owner
    /// added by hand.
    Keep,
    /// Replace them: a synced record is the whole memory, so an alias
    /// removed on the other machine goes here too.
    Replace,
}

pub(crate) fn update_memory(
    conn: &Connection,
    id: i64,
    new: &NewMemory,
    mode: Aliases,
) -> Result<()> {
    let aliases = match mode {
        Aliases::Keep => {
            let stored: String =
                conn.query_row("SELECT aliases FROM memory WHERE id = ?1", [id], |r| {
                    r.get(0)
                })?;
            union_aliases(
                &split_aliases(&stored),
                &new.aliases,
                crate::gate::MAX_ALIASES,
            )
        }
        Aliases::Replace => union_aliases(&[], &new.aliases, crate::gate::MAX_ALIASES),
    };
    conn.execute(
        &format!(
            "UPDATE memory SET kind = ?2, title = ?3, body = ?4, project = ?5, aliases = ?6, \
             updated_at = {NOW_SQL} WHERE id = ?1"
        ),
        params![
            id,
            new.kind,
            new.title,
            new.body,
            new.project,
            join_aliases(&aliases)
        ],
    )?;
    conn.execute("DELETE FROM anchor WHERE memory_id = ?1", [id])?;
    insert_anchors(conn, id, &new.anchors)?;
    Ok(())
}

fn insert_anchors(conn: &Connection, memory_id: i64, anchors: &[NewAnchor]) -> Result<()> {
    let mut stmt = conn.prepare(&format!(
        "INSERT INTO anchor (memory_id, kind, target, path, line_start, line_end, fingerprint, \
         file_size, file_mtime, state, reason, checked_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, {NOW_SQL})"
    ))?;
    for a in anchors {
        stmt.execute(params![
            memory_id,
            a.kind,
            a.target,
            a.path,
            a.line_start,
            a.line_end,
            a.fingerprint,
            a.file_size,
            a.file_mtime,
            a.state,
            a.reason
        ])?;
    }
    Ok(())
}

/// Upgrade backups kept next to a store: the newest this many.
const UPGRADE_BACKUPS_KEPT: usize = 3;

/// The backup of a store at `db` taken before it was upgraded from `version`.
pub fn upgrade_backup_path(db: &Path, version: usize) -> std::path::PathBuf {
    let mut name = db.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".v{version}.bak"));
    db.with_file_name(name)
}

/// Before an existing file store is upgraded, copy it whole (committed WAL
/// content included) to `<file>.v<version>.bak`, through SQLite's backup
/// API (`VACUUM INTO` cannot run inside the upgrade's write transaction). The copy goes
/// to a temporary file first, is checked (it opens and holds `version`),
/// and only then is renamed into place: a file left at the final name by
/// an interrupted attempt is replaced, never trusted. An upgrade that
/// cannot write its backup does not run. Only the newest
/// [`UPGRADE_BACKUPS_KEPT`] backups are kept.
fn backup_before_upgrade(
    conn: &Connection,
    version: usize,
    backup_path: fn(&Path, usize) -> std::path::PathBuf,
) -> Result<()> {
    let Some(db) = conn.path().filter(|p| !p.is_empty()).map(Path::new) else {
        return Ok(()); // in memory: nothing to lose on disk
    };
    let backup = backup_path(db, version);
    let mut tmp = backup.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let copy = || -> Result<()> {
        let _ = std::fs::remove_file(&tmp);
        {
            // A second, read-only connection: the upgrade's own connection
            // holds the write lock, and the backup API cannot read through
            // it. In WAL mode a reader proceeds beside the writer, and sees
            // the store as it is before any step runs (nothing written yet).
            let src = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let mut dst = Connection::open(&tmp)?;
            rusqlite::backup::Backup::new(&src, &mut dst)?.run_to_completion(
                4096,
                std::time::Duration::ZERO,
                None,
            )?;
            let v: i64 = dst.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            anyhow::ensure!(v as usize == version, "the copy holds schema v{v}");
        }
        std::fs::rename(&tmp, &backup)?;
        Ok(())
    };
    if let Err(e) = copy() {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| {
            format!(
                "cannot back up {} to {} before upgrading it from schema v{version}; \
                 the store was not changed",
                db.display(),
                backup.display()
            )
        });
    }
    crate::paths::log_line(&format!(
        "upgrade: backed up schema v{version} to {}",
        backup.display()
    ));
    prune_upgrade_backups(db);
    Ok(())
}

/// A damaged database file says where its upgrade backups are; any other
/// error is returned as it is.
fn damaged_hint(e: anyhow::Error, path: &Path) -> anyhow::Error {
    let damaged = e.chain().any(|c| {
        c.downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            .is_some_and(|code| {
                matches!(
                    code,
                    rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                )
            })
    });
    if !damaged {
        return e;
    }
    let backups = upgrade_backups(path);
    let hint = if backups.is_empty() {
        format!(
            "{} is damaged, and there is no upgrade backup next to it. Restore it from a \
             copy, or from `muistio export` JSON with `muistio restore`",
            path.display()
        )
    } else {
        format!(
            "{} is damaged. Backups taken before upgrades, newest first: {}. To go back, \
             move the damaged file aside and copy a backup in its place",
            path.display(),
            backups
                .iter()
                .map(|b| b.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    e.context(hint)
}

/// The upgrade backups of `db` (`<file>.v<version>.bak`), newest schema
/// first.
pub fn upgrade_backups(db: &Path) -> Vec<std::path::PathBuf> {
    let (Some(dir), Some(name)) = (db.parent(), db.file_name().and_then(|n| n.to_str())) else {
        return Vec::new();
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let prefix = format!("{name}.v");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(usize, std::path::PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            let v = file.strip_prefix(&prefix)?.strip_suffix(".bak")?;
            Some((v.parse().ok()?, e.path()))
        })
        .collect();
    found.sort_by_key(|f| std::cmp::Reverse(f.0));
    found.into_iter().map(|(_, p)| p).collect()
}

/// Remove all but the newest [`UPGRADE_BACKUPS_KEPT`] upgrade backups of `db`
/// (by schema version). Failures are logged, never fatal.
fn prune_upgrade_backups(db: &Path) {
    for old in upgrade_backups(db).into_iter().skip(UPGRADE_BACKUPS_KEPT) {
        if let Err(e) = std::fs::remove_file(&old) {
            crate::paths::log_line(&format!("upgrade: cannot remove {}: {e}", old.display()));
        }
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    migrate_with(conn, upgrade_backup_path)
}

fn migrate_with(
    conn: &mut Connection,
    backup_path: fn(&Path, usize) -> std::path::PathBuf,
) -> Result<()> {
    // Fast path, no lock: a current store is the common case (every hook).
    if schema_of(conn)? == MIGRATIONS.len() {
        return Ok(());
    }
    // Another process (the MCP server beside a session-start hook) may be
    // upgrading the same store: wait for it rather than fail.
    UPGRADING.store(true, std::sync::atomic::Ordering::SeqCst);
    conn.busy_timeout(std::time::Duration::from_secs(120))?;
    let upgraded = upgrade_locked(conn, backup_path);
    conn.busy_timeout(std::time::Duration::from_millis(2000))?;
    UPGRADING.store(false, std::sync::atomic::Ordering::SeqCst);
    let from = upgraded?;
    let rewrote = (from + 1..=MIGRATIONS.len()).any(|v| REWRITING.contains(&v));
    if from > 0 && rewrote {
        // Outside any transaction. Another connection (a hook) may hold the
        // store; then the space is reused by later writes instead.
        if let Err(e) = conn.execute_batch("VACUUM") {
            crate::paths::log_line(&format!("vacuum after upgrade: {e}"));
        }
    }
    Ok(())
}

fn schema_of(conn: &Connection) -> Result<usize> {
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let v = v as usize;
    anyhow::ensure!(
        v <= MIGRATIONS.len(),
        "database schema v{v} is newer than this muistio (knows v{}); upgrade muistio",
        MIGRATIONS.len()
    );
    Ok(v)
}

/// The upgrade itself, under the write lock: the version is read again
/// once the lock is held (another process may have upgraded meanwhile),
/// the backup is taken, and every step runs in one transaction, so a
/// store is either at its old version or at the new one. Returns the
/// version the store was at (the new one if there was nothing to do).
/// Make every table refuse writes from a build that knows an older schema.
/// A long-lived process (the MCP server, `serve`) keeps its connection open
/// while a newer muistio upgrades the store, and would otherwise go on
/// writing rows the way its own schema wanted. Each upgrade puts a trigger
/// before every insert, update and delete of every table, comparing the
/// writer's `muistio_build_schema()` with the schema it upgraded to: a
/// build that knows less is refused with a message, and a build from
/// before v16, which has no such function, fails on the missing function.
/// Tables added by later migrations are covered by the upgrade that adds
/// them; a test checks that every table is.
fn guard_writes(conn: &Connection) -> Result<()> {
    let tables: Vec<String> = conn
        .prepare(
            // A virtual table takes no trigger: the FTS index is written
            // through `memory`'s own triggers, which this guards.
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
             AND sql NOT LIKE 'CREATE VIRTUAL%' AND name NOT LIKE 'memory\\_fts%' ESCAPE '\\'",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let version = MIGRATIONS.len();
    let mut sql = String::new();
    let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    for table in &tables {
        for op in ["INSERT", "UPDATE", "DELETE"] {
            let name = quote(&format!("guard_{table}_{}", op.to_lowercase()));
            let table = quote(table);
            sql.push_str(&format!(
                "DROP TRIGGER IF EXISTS {name};\n\
                 CREATE TRIGGER {name} BEFORE {op} ON {table} \
                 WHEN muistio_build_schema() < {version} BEGIN \
                 SELECT RAISE(ABORT, 'a newer muistio upgraded the database to schema v{version}; \
                 restart this Claude Code session'); END;\n"
            ));
        }
    }
    conn.execute_batch(&sql)
        .context("cannot guard the tables")?;
    Ok(())
}

fn upgrade_locked(
    conn: &mut Connection,
    backup_path: fn(&Path, usize) -> std::path::PathBuf,
) -> Result<usize> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .context("cannot take the write lock to upgrade")?;
    let steps = || -> Result<usize> {
        let current = schema_of(conn)?;
        if current > 0 && current < MIGRATIONS.len() {
            backup_before_upgrade(conn, current, backup_path)?;
        }
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(current) {
            conn.execute_batch(sql)
                .with_context(|| format!("migration v{} failed", i + 1))?;
            conn.pragma_update(None, "user_version", (i + 1) as i64)?;
        }
        if current < MIGRATIONS.len() {
            guard_writes(conn)?;
        }
        Ok(current)
    };
    match steps() {
        Ok(from) => {
            conn.execute_batch("COMMIT")
                .context("cannot commit the upgrade")?;
            Ok(from)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file store at schema `version` holding `rows` memories.
    fn old_store(path: &Path, version: usize, rows: usize) {
        let conn = Connection::open(path).unwrap();
        for (i, sql) in MIGRATIONS.iter().take(version).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", (i + 1) as i64)
                .unwrap();
        }
        for i in 0..rows {
            conn.execute(
                "INSERT INTO memory (kind, origin, title, body) VALUES ('fact', 'manual', ?1, 'b')",
                [format!("Note {i}")],
            )
            .unwrap();
        }
    }

    #[test]
    fn an_upgrade_backs_up_the_old_store_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        old_store(&path, 9, 5);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
        let backup = upgrade_backup_path(&path, 9);
        let copy = Connection::open(&backup).unwrap();
        let v: i64 = copy
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let n: i64 = copy
            .query_row("SELECT count(*) FROM memory", [], |r| r.get(0))
            .unwrap();
        assert_eq!((v, n), (9, 5), "the backup is the store as it was");
        drop(store);
        // Opening a current store again takes no new backup.
        let _ = Store::open(&path).unwrap();
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".bak")
            })
            .count();
        assert_eq!(backups, 1);
    }

    #[test]
    fn an_upgrade_that_cannot_back_up_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        old_store(&path, 9, 2);
        // A backup path in a folder that does not exist: VACUUM INTO fails.
        fn unwritable(db: &Path, _: usize) -> std::path::PathBuf {
            db.with_file_name("no-such-folder").join("m.db.v9.bak")
        }
        let mut conn = Connection::open(&path).unwrap();
        let err = migrate_with(&mut conn, unwritable).expect_err("the upgrade must refuse");
        assert!(format!("{err:#}").contains("cannot back up"), "{err:#}");
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let n: i64 = conn
            .query_row("SELECT count(*) FROM memory", [], |r| r.get(0))
            .unwrap();
        assert_eq!((v, n), (9, 2), "the store was not changed");
    }

    #[test]
    fn a_leftover_backup_file_is_replaced_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        old_store(&path, 9, 3);
        let backup = upgrade_backup_path(&path, 9);
        std::fs::write(&backup, "x").unwrap(); // an interrupted attempt
        Store::open(&path).unwrap();
        let copy = Connection::open(&backup).unwrap();
        let n: i64 = copy
            .query_row("SELECT count(*) FROM memory", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3, "a real backup replaced the leftover");
    }

    #[test]
    fn stores_opened_at_once_upgrade_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        old_store(&path, 9, 20);
        {
            // About 50 MB, so the backup takes long enough for opens to overlap.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE junk (b BLOB)").unwrap();
            for _ in 0..50 {
                conn.execute("INSERT INTO junk VALUES (zeroblob(1048576))", [])
                    .unwrap();
            }
        }
        let start = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let (path, start) = (path.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    Store::open(&path).map(|_| ()).map_err(|e| format!("{e:#}"))
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
        let copy = Connection::open(upgrade_backup_path(&path, 9)).unwrap();
        let v: i64 = copy
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 9);
    }

    #[test]
    fn only_the_newest_upgrade_backups_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        for v in 1..=5 {
            std::fs::write(upgrade_backup_path(&path, v), "old").unwrap();
        }
        std::fs::write(dir.path().join("other.db.v1.bak"), "not ours").unwrap();
        prune_upgrade_backups(&path);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "m.db.v3.bak",
                "m.db.v4.bak",
                "m.db.v5.bak",
                "other.db.v1.bak"
            ]
        );
    }

    #[test]
    fn upgrading_slims_memory_hot_and_frees_the_old_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let conn = Connection::open(&path).unwrap();
            for (i, sql) in MIGRATIONS.iter().take(9).enumerate() {
                conn.execute_batch(sql).unwrap();
                conn.pragma_update(None, "user_version", (i + 1) as i64)
                    .unwrap();
            }
            let body = "lorem ipsum dolor sit amet ".repeat(40);
            for i in 0..300 {
                conn.execute(
                    "INSERT INTO memory (kind, origin, title, body) VALUES ('fact', 'manual', ?1, ?2)",
                    rusqlite::params![format!("Note {i}"), body],
                )
                .unwrap();
            }
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
        let conn = store.connection();
        let free: i64 = conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert_eq!(free, 0, "the upgrade leaves no free pages");
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_index_info('memory_hot')")
            .unwrap();
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(cols.contains(&"size".to_string()), "{cols:?}");
        assert!(!cols.contains(&"title".to_string()) && !cols.contains(&"aliases".to_string()));
    }

    #[test]
    fn fresh_database_reaches_latest_schema() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
        assert!(store.doctor().unwrap().fts5);
    }

    #[test]
    fn usage_counts_sessions_not_the_subagents_inside_them() {
        let store = Store::open_in_memory().unwrap();
        store
            .connection()
            .execute("INSERT INTO memory (kind, origin, title, body) VALUES ('rule', 'manual', 't', 'b')", [])
            .unwrap();
        for ctx in ["s1", "s1/agent-a", "s1/agent-b", "s2/agent-a"] {
            store.log_injection(ctx, "PreToolUse", &[(1, 5)]).unwrap();
            store.mark_used(ctx, &[1]).unwrap();
        }
        assert_eq!(store.usage_counts().unwrap().get(&1), Some(&2));
    }

    #[test]
    fn pruning_the_log_keeps_every_figure_read_from_it() {
        let store = Store::open_in_memory().unwrap();
        let conn = store.connection();
        for (title, status) in [("a", "active"), ("b", "suspect"), ("c", "active")] {
            conn.execute(
                "INSERT INTO memory (kind, origin, title, body, status) VALUES ('rule', 'manual', ?1, 'body text', ?2)",
                params![title, status],
            )
            .unwrap();
        }
        let now = julian_now();
        let log = |ctx: &str, id: i64, days_ago: f64, used: bool| {
            store.log_injection(ctx, "PreToolUse", &[(id, 5)]).unwrap();
            conn.execute(
                "UPDATE injection_log SET at = strftime('%Y-%m-%dT%H:%M:%fZ', ?1), \
                 used = ?2 WHERE id = (SELECT max(id) FROM injection_log)",
                params![now - days_ago, used.then_some(1)],
            )
            .unwrap();
        };
        // Old sessions, one with a subagent; memory 2 is only in old ones.
        log("old", 1, 200.0, true);
        log("old/agent", 1, 199.0, true);
        log("old/agent", 2, 199.0, false);
        log("old2", 1, 150.0, false);
        store.reset_context("old").unwrap();
        // A session that straddles the cutoff stays whole.
        log("straddle", 1, 120.0, true);
        log("straddle", 3, 10.0, false);
        log("new", 1, 1.0, true);
        store.reset_context("new").unwrap();
        log("new", 3, 0.5, false);
        let figures = || {
            let data = crate::view::data(&store).unwrap();
            let mut panel: Vec<(i64, i64, i64, String)> = data["memories"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| {
                    (
                        m["id"].as_i64().unwrap(),
                        m["injected"].as_i64().unwrap(),
                        m["used"].as_i64().unwrap(),
                        m["last_injected"].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect();
            panel.sort();
            let doctor = crate::doctor::analyse(&store, now, 365.0).unwrap().retire;
            (
                store.usage_counts().unwrap(),
                panel,
                doctor,
                store.injected_in_session("new").unwrap(),
            )
        };
        // Memory 2 has been suspect for 400 days (a changed source) and was
        // last injected in a session the prune folds away: doctor must
        // still see that injection, or 2 becomes a retirement candidate.
        conn.execute(
            "INSERT INTO anchor (memory_id, kind, target, fingerprint, state, verified_at) \
             VALUES (2, 'file_span', 'a.rs:1-2', 'x', 'changed', strftime('%Y-%m-%dT%H:%M:%fZ', ?1))",
            [now - 400.0],
        )
        .unwrap();
        let before = figures();
        assert_eq!(before.0.get(&1), Some(&3), "old, straddle, new");
        assert!(before.2.is_empty(), "{:?}", before.2);
        assert_eq!(store.prune_log(now, 90.0).unwrap(), 4);
        assert_eq!(store.injection_count().unwrap(), 4);
        assert_eq!(figures(), before);
        let resets: i64 = conn
            .query_row("SELECT count(*) FROM context_reset", [], |r| r.get(0))
            .unwrap();
        assert_eq!(resets, 1, "the old session's reset goes with it");
        // At most once a day: the straddling session is past a 5-day cutoff.
        assert_eq!(store.prune_log(now + 0.5, 5.0).unwrap(), 0);
        assert_eq!(store.prune_log(now + 1.5, 5.0).unwrap(), 2);
        // The session with the newest row stays, however old.
        assert_eq!(store.prune_log(now + 1000.0, 90.0).unwrap(), 0);
        assert_eq!(store.injection_count().unwrap(), 2);
        assert_eq!(figures().0, before.0);
    }

    #[test]
    fn timeline_is_chronological_scoped_and_skips_retired() {
        let store = Store::open_in_memory().unwrap();
        let add = |title: &str, project: Option<&str>, at: &str| -> i64 {
            store
                .connection()
                .execute(
                    "INSERT INTO memory (kind, origin, title, body, project, created_at) \
                     VALUES ('fact', 'manual', ?1, 'b', ?2, ?3)",
                    params![title, project, at],
                )
                .unwrap();
            store.connection().last_insert_rowid()
        };
        // Inserted out of order: the timeline follows created_at, then id.
        let c = add("c", None, "2026-12-03");
        let a = add("a", Some("/p"), "2026-12-01");
        let b = add("b", None, "2026-12-02");
        let other = add("other project", Some("/q"), "2026-12-02");
        let gone = add("retired", None, "2026-12-02");
        let d = add("d", None, "2026-12-03");
        store.retire(gone, None).unwrap();
        let scope = Scope::Project("/p".into());
        assert_eq!(store.timeline(b, &scope, 5, 5).unwrap(), vec![a, b, c, d]);
        assert_eq!(store.timeline(c, &scope, 1, 1).unwrap(), vec![b, c, d]);
        assert_eq!(store.timeline(b, &Scope::All, 9, 0).unwrap(), vec![a, b]);
        assert!(
            store
                .timeline(b, &Scope::All, 0, 9)
                .unwrap()
                .contains(&other)
        );
        assert_eq!(
            store.timeline(999, &scope, 3, 3).unwrap(),
            Vec::<i64>::new()
        );
    }

    #[test]
    fn reopening_does_not_rerun_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        Store::open(&path).unwrap();
        let again = Store::open(&path).unwrap();
        assert_eq!(again.schema_version().unwrap(), MIGRATIONS.len());
    }

    #[test]
    fn every_write_transaction_takes_the_lock_up_front() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for entry in std::fs::read_dir(&src).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            // Spelled in pieces so this test does not find itself.
            let banned = [
                concat!("unchecked_", "transaction("),
                concat!(".trans", "action()"),
                concat!("\"BEG", "IN\""),
                concat!("BEGIN ", "DEFERRED"),
            ];
            for banned in banned {
                assert!(
                    !text.contains(banned),
                    "{} opens a deferred transaction ({banned}); use Store::write_tx",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn concurrent_writers_wait_for_the_lock_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        drop(Store::open(&db).unwrap());
        let start = std::sync::Arc::new(std::sync::Barrier::new(12));
        let workers: Vec<_> = (0..12)
            .map(|w| {
                let db = db.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    let store = Store::open(&db).unwrap();
                    start.wait();
                    for i in 0..15 {
                        let new = NewMemory {
                            kind: Kind::Fact,
                            title: format!("writer {w} note {i}"),
                            body: "body".into(),
                            project: None,
                            anchors: Vec::new(),
                            source_key: Some(format!("k{w}-{i}")),
                            aliases: Vec::new(),
                        };
                        crate::gate::write(&store, &new, crate::gate::Approval::Explicit)
                            .map_err(|e| format!("{e:#}"))?;
                    }
                    Ok::<(), String>(())
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap().unwrap();
        }
        let n: i64 = Store::open(&db)
            .unwrap()
            .connection()
            .query_row("SELECT count(*) FROM memory", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 12 * 15);
    }

    #[test]
    fn a_process_left_on_an_older_schema_stops_writing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        let old = Store::open(&db).unwrap();
        // A newer muistio upgrades the database under the open connection.
        Connection::open(&db)
            .unwrap()
            .pragma_update(None, "user_version", (MIGRATIONS.len() + 1) as i64)
            .unwrap();
        let err = old.write_tx().expect_err("refused");
        assert!(format!("{err:#}").contains("restart"), "{err:#}");
    }

    #[test]
    fn a_table_the_owner_added_does_not_stop_the_guard() {
        // A virtual table takes no trigger, and a name with a space must be
        // quoted; either once made the upgrade fail, and every command with it.
        let store = Store::open_in_memory().unwrap();
        let c = store.connection();
        c.execute_batch(
            "CREATE VIRTUAL TABLE notes_index USING fts5(body);\n\
             CREATE TABLE \"my notes\" (body TEXT);",
        )
        .unwrap();
        guard_writes(c).unwrap();
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' \
                 AND tbl_name = 'my notes'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn every_table_refuses_writes_from_a_build_that_knows_less() {
        let store = Store::open_in_memory().unwrap();
        let c = store.connection();
        let tables: Vec<String> = c
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' \
                 AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'memory_fts%'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(tables.len() > 5, "{tables:?}");
        for t in &tables {
            for op in ["insert", "update", "delete"] {
                let n: i64 = c
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND name = ?1",
                        [format!("guard_{t}_{op}")],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(n, 1, "{t} has no {op} guard");
            }
        }
        crate::gate::write(
            &store,
            &crate::model::NewMemory {
                kind: crate::model::Kind::Fact,
                title: "kept".into(),
                body: "kept".into(),
                project: None,
                anchors: Vec::new(),
                source_key: None,
                aliases: Vec::new(),
            },
            crate::gate::Approval::Explicit,
        )
        .unwrap();
        store
            .log_injection("s", "UserPromptSubmit", &[(1, 10)])
            .unwrap();
        // This build, told it knows one schema less, is refused on every
        // kind of write, whatever path the write takes.
        c.create_scalar_function(
            "muistio_build_schema",
            0,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |_| Ok(MIGRATIONS.len() as i64 - 1),
        )
        .unwrap();
        for (what, err) in [
            ("retire", store.retire(1, Some("x")).map(|_| ()).err()),
            ("reset_context", store.reset_context("s").err()),
            ("mark_used", store.mark_used("s", &[1]).map(|_| ()).err()),
            (
                "log_injection",
                store
                    .log_injection("t", "UserPromptSubmit", &[(1, 10)])
                    .err(),
            ),
            ("delete", store.delete(1).map(|_| ()).err()),
        ] {
            let err = err.unwrap_or_else(|| panic!("{what} was not refused"));
            assert!(format!("{err:#}").contains("restart"), "{what}: {err:#}");
        }
    }

    #[test]
    fn a_process_of_an_older_build_cannot_write_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        drop(Store::open(&db).unwrap());
        // An older build registers the functions it knew, under their old names.
        let old = Connection::open(&db).unwrap();
        for name in ["muistio_index_text", "muistio_size"] {
            old.create_scalar_function(
                name,
                1,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                |ctx| Ok(ctx.get::<Option<String>>(0)?.unwrap_or_default()),
            )
            .unwrap();
        }
        let err = old
            .execute(
                "INSERT INTO memory (kind, origin, title, body) VALUES ('fact', 'explicit', 't', 'b')",
                [],
            )
            .expect_err("refused");
        // Refused before the row is written: by the write guard, which a
        // build before v16 cannot call, and failing that by the index.
        assert!(
            err.to_string().contains("no such function: muistio_"),
            "{err}"
        );
        old.create_scalar_function(
            "muistio_build_schema",
            0,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |_| Ok(MIGRATIONS.len() as i64),
        )
        .unwrap();
        let err = old
            .execute(
                "INSERT INTO memory (kind, origin, title, body) VALUES ('fact', 'explicit', 't', 'b')",
                [],
            )
            .expect_err("refused");
        assert!(err.to_string().contains("muistio_index_text_v2"), "{err}");
    }

    /// The index is only right while every row in it was written by the same
    /// function. If this test fails because the output was meant to change,
    /// give the function a new name and add a migration that recreates the
    /// triggers and fills the index again (see v16); do not just update the
    /// expected values.
    #[test]
    fn what_the_index_and_size_functions_return_is_pinned() {
        let store = Store::open_in_memory().unwrap();
        let call = |f: &str, text: &str| -> String {
            store
                .connection()
                .query_row(&format!("SELECT CAST({f}(?1) AS TEXT)"), [text], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        let cases = [
            "Deploy to beta before prod",
            "token [REDACTED:github-token] rotated",
            "東京で会議",
            "ALV-kanta 25,5 % ja KDV",
        ];
        let got: Vec<(String, String)> = cases
            .iter()
            .map(|c| (call("muistio_index_text_v2", c), call("muistio_size", c)))
            .collect();
        assert_eq!(
            got,
            PINNED.map(|(a, b)| (a.to_string(), b.to_string())),
            "{got:?}"
        );
    }

    const PINNED: [(&str, &str); 4] = [
        ("Deploy to beta before prod", "26"),
        ("token   rotated", "37"),
        (" 東京 京で で会 会議 ", "16"),
        ("ALV-kanta 25,5 % ja KDV", "23"),
    ];

    #[test]
    fn a_damaged_database_points_to_its_backups() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        std::fs::write(&db, vec![0x5a_u8; 8192]).unwrap();
        let err = format!("{:#}", Store::open(&db).err().unwrap());
        assert!(
            err.contains("is damaged") && err.contains("muistio restore"),
            "{err}"
        );
        std::fs::write(dir.path().join("m.db.v13.bak"), "x").unwrap();
        let err = format!("{:#}", Store::open(&db).err().unwrap());
        assert!(err.contains("m.db.v13.bak"), "{err}");
    }

    #[test]
    fn origin_rejects_unknown_values() {
        let store = Store::open_in_memory().unwrap();
        let bad = store.connection().execute(
            "INSERT INTO memory (kind, origin, title, body) VALUES ('fact', 'scraped', 't', 'b')",
            [],
        );
        assert!(
            bad.is_err(),
            "only manual / approved_suggestion / auto are allowed"
        );
    }

    #[test]
    fn full_text_search_finds_memories_and_folds_diacritics() {
        let store = Store::open_in_memory().unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO memory (kind, origin, title, body) VALUES ('rule', 'manual', 'Päiväsulku', 'Yksi Z-raportti per kauppapäivä')",
                [],
            )
            .unwrap();
        let hits: i64 = store
            .connection()
            .query_row(
                "SELECT count(*) FROM memory_fts WHERE memory_fts MATCH 'paivasulku'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1);
    }

    #[test]
    fn redaction_placeholders_are_not_indexed_and_v14_drops_old_ones() {
        let count = |c: &Connection, q: &str| -> i64 {
            c.query_row(
                "SELECT count(*) FROM memory_fts WHERE memory_fts MATCH ?1",
                [q],
                |r| r.get(0),
            )
            .unwrap()
        };
        // A v13 store, written by a build that indexed placeholders as words.
        let conn = Connection::open_in_memory().unwrap();
        conn.create_scalar_function(
            "muistio_index_text",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |ctx| {
                let text: String = ctx.get::<Option<String>>(0)?.unwrap_or_default();
                Ok(crate::cjk::index_text(&text).into_owned())
            },
        )
        .unwrap();
        conn.create_scalar_function(
            "muistio_size",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |ctx| {
                let text: String = ctx.get::<Option<String>>(0)?.unwrap_or_default();
                Ok(crate::cjk::ranking_len(&text))
            },
        )
        .unwrap();
        for (i, sql) in MIGRATIONS.iter().take(13).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", (i + 1) as i64)
                .unwrap();
        }
        conn.execute(
            "INSERT INTO memory (kind, origin, title, body) VALUES \
             ('rule', 'manual', 'Rotate keys', 'token [REDACTED:github-token] monthly')",
            [],
        )
        .unwrap();
        assert_eq!(count(&conn, "github"), 1, "the old build indexed it");
        let store = Store::from_connection(conn).unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
        let c = store.connection();
        assert_eq!(count(c, "github"), 0);
        assert_eq!(count(c, "redacted"), 0);
        assert_eq!(count(c, "monthly"), 1, "the rest is still indexed");
        // New writes and edits are indexed without them too.
        c.execute(
            "INSERT INTO memory (kind, origin, title, body) VALUES \
             ('fact', 'manual', 'Deploy [REDACTED:anthropic-key]', 'weekly')",
            [],
        )
        .unwrap();
        c.execute("UPDATE memory SET body = body || ' [REDACTED:secret]'", [])
            .unwrap();
        assert_eq!(count(c, "anthropic OR secret OR redacted"), 0);
        assert_eq!(count(c, "deploy"), 1);
        c.execute_batch("INSERT INTO memory_fts(memory_fts) VALUES ('integrity-check')")
            .unwrap();
    }

    #[test]
    fn upgrading_to_v10_indexes_existing_chinese_notes_in_pairs() {
        let conn = Connection::open_in_memory().unwrap();
        for (i, sql) in MIGRATIONS.iter().take(9).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", (i + 1) as i64)
                .unwrap();
        }
        conn.execute(
            "INSERT INTO memory (kind, origin, title, body) VALUES \
             ('rule', 'manual', '数据库迁移必须向后兼容', 'Päiväsulku'), \
             ('rule', 'manual', 'Freight VAT', 'standard rate')",
            [],
        )
        .unwrap();
        let count = |s: &Store, q: &str| -> i64 {
            s.connection()
                .query_row(
                    "SELECT count(*) FROM memory_fts WHERE memory_fts MATCH ?1",
                    [q],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let store = Store::from_connection(conn).unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
        assert_eq!(count(&store, "\"数据\" AND \"据库\""), 1);
        // The old whole-sentence token is gone, not left beside the pairs.
        assert_eq!(count(&store, "\"数据库迁移必须向后兼容\""), 0);
        assert_eq!(count(&store, "paivasulku"), 1);
        assert_eq!(count(&store, "standard"), 1);
        // v11 weighs the existing Chinese title's length and leaves the rest.
        let sizes: Vec<i64> = {
            let mut stmt = store
                .connection()
                .prepare("SELECT size FROM memory ORDER BY id")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(sizes, [39 + 10, 11 + 13]);
        // New and edited notes are weighed by the triggers.
        let size_of = |id: i64| -> i64 {
            store
                .connection()
                .query_row("SELECT size FROM memory WHERE id = ?1", [id], |r| r.get(0))
                .unwrap()
        };
        store
            .connection()
            .execute(
                "INSERT INTO memory (kind, origin, title, body) VALUES ('rule', 'manual', '数据', 'データ')",
                [],
            )
            .unwrap();
        assert_eq!(size_of(3), 7 + 5);
        store
            .connection()
            .execute("UPDATE memory SET body = '迁移' WHERE id = 2", [])
            .unwrap();
        assert_eq!(size_of(2), 11 + 7);
        store
            .connection()
            .execute(
                "INSERT INTO memory_fts(memory_fts) VALUES ('integrity-check')",
                [],
            )
            .unwrap();
    }

    #[test]
    fn upgrading_from_v2_keeps_full_text_search_working() {
        let conn = Connection::open_in_memory().unwrap();
        for (i, sql) in MIGRATIONS.iter().take(2).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", (i + 1) as i64)
                .unwrap();
        }
        conn.execute(
            "INSERT INTO memory (kind, origin, title, body) VALUES ('rule', 'manual', 'Freight VAT', 'standard rate')",
            [],
        )
        .unwrap();
        let store = Store::from_connection(conn).unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
        let hits: i64 = store
            .connection()
            .query_row(
                "SELECT count(*) FROM memory_fts WHERE memory_fts MATCH 'standard'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1, "the rebuilt index still has the old rows");
        assert!(store.get(1).unwrap().unwrap().aliases.is_empty());
        let size = |s: &Store| -> i64 {
            s.connection()
                .query_row(
                    "SELECT size FROM memory INDEXED BY memory_hot WHERE id = 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(
            size(&store),
            "Freight VAT".len() as i64 + "standard rate".len() as i64
        );
        store
            .connection()
            .execute("UPDATE memory SET body = 'x' WHERE id = 1", [])
            .unwrap();
        assert_eq!(
            size(&store),
            "Freight VAT".len() as i64 + 1,
            "kept current on update"
        );
    }

    #[test]
    fn hook_connections_leave_the_wal_for_the_next_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        Store::open(&path).unwrap();
        {
            let store = Store::open_for_hook(&path).unwrap();
            store
                .connection()
                .execute(
                    "INSERT INTO memory (kind, origin, title, body) VALUES ('fact', 'manual', 't', 'b')",
                    [],
                )
                .unwrap();
        }
        let wal = dir.path().join("m.db-wal");
        assert!(
            std::fs::metadata(&wal).unwrap().len() > 0,
            "not checkpointed on close"
        );
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.searchable_count(&Scope::All).unwrap(),
            1,
            "committed data is read"
        );
        drop(store);
        assert_eq!(
            std::fs::metadata(&wal).unwrap().len(),
            0,
            "a normal close checkpoints"
        );
    }

    #[test]
    fn refuses_a_database_from_a_newer_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", 999).unwrap();
        }
        let err = Store::open(&path).err().expect("must refuse").to_string();
        assert!(err.contains("newer"), "{err}");
    }
}
