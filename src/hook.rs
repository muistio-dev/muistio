//! Claude Code hooks: `muistio hook <Event>` with the hook JSON on stdin.
//!
//! Contract (https://code.claude.com/docs/en/hooks, checked 2026-12-17):
//! * Input: a JSON object on stdin with `session_id`, `cwd`,
//!   `hook_event_name`, plus per event `source` (SessionStart), `prompt`
//!   (UserPromptSubmit), `tool_name` / `tool_input` (PreToolUse),
//!   `stop_hook_active` / `last_assistant_message` (Stop). Unknown fields are
//!   ignored.
//! * Output on exit 0: a JSON object. `hookSpecificOutput.additionalContext`
//!   (with `hookEventName`) is added to Claude's context for SessionStart,
//!   UserPromptSubmit and PreToolUse; the top-level `systemMessage` is shown
//!   to the user (only to the user: the model does not see it). No output
//!   means "nothing to add".
//!
//! A new session (or `/clear`) shows the user a note in `systemMessage`:
//! what Claude was given, what waits for the user, the last sessions with
//! edits in this project, and the panel's link. When no panel runs for the
//! default store, session start begins one in the background
//! ([`crate::serve::autostart`]). The link carries the panel's access
//! token, so it never goes into the model's context.
//!
//! This module is the only place that knows that contract.
//!
//! Muistio's hooks never block, deny or alter anything, and never break the
//! session: any internal error or panic is logged to `~/.muistio/muistio.log`
//! (or `$MUISTIO_LOG`) and the hook exits 0 with no output.
//!
//! **Stop and approval.** The Stop hook looks for lines in Claude's final
//! message that start with `Lesson:` (or `Lesson learned:`). Each becomes a
//! *pending suggestion*, not a memory, and the user is told how to decide:
//! `muistio approve <id>` turns it into a memory (origin
//! `approved_suggestion`), `muistio reject <id>` drops it for good. Approval
//! is deliberately available only on the command line, not over MCP, so the
//! model cannot approve its own suggestions.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agents::{self, Agent};
use crate::budget::estimate_tokens;
use crate::gate;
use crate::inject::{self, Policy, Trigger, clip};
use crate::model::{Kind, NewMemory};
use crate::paths::{self, detect_project, log_line, normalize_path};
use crate::store::{Store, julian_now};
use crate::worklog;

/// Largest stdin accepted, in bytes. Anything bigger is not a hook payload.
pub const MAX_INPUT_BYTES: u64 = 8 * 1024 * 1024;

/// Most lesson suggestions taken from one Stop.
pub const MAX_LESSONS_PER_STOP: usize = 3;

/// Tools whose `tool_input` names a file Muistio may hold memories about.
const FILE_KEYS: &[&str] = &["file_path", "notebook_path"];

#[derive(Debug, Default, Deserialize)]
pub struct HookInput {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub hook_event_name: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_input: Option<Value>,
    #[serde(default)]
    pub stop_hook_active: Option<bool>,
    #[serde(default)]
    pub last_assistant_message: Option<String>,
    /// Set when the hook fires inside a subagent (or teammate).
    #[serde(default)]
    pub agent_id: Option<String>,
}

/// How far back the session-start line looks for the last session.
pub const LAST_SESSION_DAYS: f64 = 14.0;

/// The work log is on unless `MUISTIO_WORK_LOG=0`.
fn work_log_enabled() -> bool {
    std::env::var("MUISTIO_WORK_LOG").map_or(true, |v| v != "0")
}

/// The session-start note to the user is on unless `MUISTIO_BANNER=0`.
fn banner_enabled() -> bool {
    std::env::var("MUISTIO_BANNER").map_or(true, |v| v != "0")
}

/// Whether this session start shows the user the note: a new session or
/// `/clear`. A resumed or compacted session goes on where it was, and the
/// note would only repeat itself; a subagent is not the user's session. An
/// agent that names no source gets it.
fn shows_banner(input: &HookInput) -> bool {
    banner_enabled()
        && input.agent_id.as_deref().is_none_or(str::is_empty)
        && input
            .source
            .as_deref()
            .is_none_or(|s| matches!(s, "startup" | "clear"))
}

fn has_memories(store: &Store) -> bool {
    store
        .connection()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM memory WHERE status != 'retired')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false)
}

/// How many of the memories given to Claude the user's note names.
const BANNER_TITLES: usize = 8;

/// How many recent sessions with edits here the user's note lists.
const BANNER_SESSIONS: usize = 5;

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The note the user sees when a session starts (in `systemMessage`, never
/// in the model's context): what the session was given from the store, what
/// waits for the user, the recent sessions with edits here (newest first),
/// and the panel's link. The figures come from the injection itself, so the
/// note cannot disagree with what Claude got.
fn banner(
    store: &Store,
    injection: Option<&inject::Injection>,
    recent: &[worklog::SessionWork],
    panel: Option<&str>,
) -> Result<String> {
    let conn = store.connection();
    let kept: i64 = conn.query_row(
        "SELECT count(*) FROM memory WHERE status != 'retired'",
        [],
        |r| r.get(0),
    )?;
    let mut lines = Vec::new();
    match injection.filter(|i| !i.items.is_empty()) {
        Some(i) => {
            // One query for all of them: kind, status and title are enough.
            let ids: Vec<String> = i.items.iter().map(|(id, _)| id.to_string()).collect();
            let mut rows: HashMap<i64, (String, String, String)> = HashMap::new();
            let mut stmt = conn.prepare(&format!(
                "SELECT id, kind, status, title FROM memory WHERE id IN ({})",
                ids.join(",")
            ))?;
            for row in stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))? {
                let (id, rest) = row?;
                rows.insert(id, rest);
            }
            let (mut rules, mut suspect, mut first) = (0, 0, Vec::new());
            for (id, _) in &i.items {
                if let Some((kind, status, title)) = rows.get(id) {
                    rules += usize::from(kind == "rule");
                    suspect += usize::from(status == "suspect");
                    if first.len() < BANNER_TITLES {
                        first.push(format!("  · #{id} {}", clip(title, 70)));
                    }
                }
            }
            let mut detail = vec![plural(rules, "rule", "rules")];
            if suspect > 0 {
                detail.push(format!("{suspect} suspect"));
            }
            detail.push(format!("~{} tokens", i.total_tokens));
            lines.push(format!(
                "Muistio: {} of {kept} loaded into this session ({}), first:",
                plural(i.items.len(), "memory", "memories"),
                detail.join(", ")
            ));
            lines.extend(first);
        }
        None => lines.push(format!(
            "Muistio: none of {kept} memories matched this start"
        )),
    }
    let pending: i64 = conn.query_row(
        "SELECT count(*) FROM suggestion WHERE status = 'pending'",
        [],
        |r| r.get(0),
    )?;
    if pending > 0 {
        lines.push(format!(
            "  {} for you to approve or reject: `muistio suggestions`{}",
            plural(pending as usize, "suggestion waits", "suggestions wait"),
            if panel.is_some() {
                ", or the panel"
            } else {
                ""
            }
        ));
    }
    let suspect: i64 = conn.query_row(
        "SELECT count(*) FROM memory WHERE status = 'suspect'",
        [],
        |r| r.get(0),
    )?;
    if suspect > 0 {
        lines.push(format!(
            "  {} changed since written: `muistio list --suspect`",
            plural(suspect as usize, "memory's source", "memories' sources")
        ));
    }
    if !recent.is_empty() {
        lines.push(format!(
            "  {} here (`muistio worklog`):",
            if recent.len() == 1 {
                "last session".to_string()
            } else {
                format!("last {} sessions", recent.len())
            }
        ));
        for w in recent {
            lines.push(format!("    {}", worklog::render(w, 3, 1)));
        }
    }
    if let Some(url) = panel {
        lines.push(format!("  panel: {url}"));
    }
    Ok(lines.join("\n"))
}

/// SessionStart sources after which the model no longer has earlier
/// injections in its context. `resume` is the one that keeps them: the
/// resumed transcript still holds them, so they are not sent again.
const RESET_SOURCES: &[&str] = &["startup", "compact", "clear"];

/// Whose context an injection lands in. A subagent shares the session id
/// with its parent but not its context, so each has its own key and a memory
/// shown to one is not withheld from the other.
pub fn context_key(input: &HookInput) -> String {
    let session = input.session_id.as_deref().unwrap_or("unknown");
    match input.agent_id.as_deref().filter(|a| !a.is_empty()) {
        Some(agent) => format!("{session}/{}", agent.replace('/', "_")),
        None => session.to_string(),
    }
}

/// The words that open a lesson line, in the languages the search knows,
/// longest first where one begins another. Claude writes lessons in the
/// language it is answering in.
const LESSON_MARKERS: &[&str] = &[
    "lesson learned",
    "lesson",
    "öğrenilen ders",
    "alınan ders",
    "ders",
    "oppi",
    "opetus",
    "lektion",
    "lehre",
    "leçon apprise",
    "leçon",
    "lección aprendida",
    "lección",
    "lição aprendida",
    "lição",
    "lezione imparata",
    "lezione",
    "урок",
    "经验教训",
    "教训",
    "教訓",
];

/// `line` without `prefix`, compared letter by letter ignoring case.
fn strip_prefix_ignoring_case<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let mut rest = line.char_indices();
    for p in prefix.chars() {
        let (_, c) = rest.next()?;
        if !c.to_lowercase().eq(p.to_lowercase()) {
            return None;
        }
    }
    Some(rest.next().map_or("", |(i, _)| &line[i..]))
}

/// Lesson lines in a message: `Lesson: …` or `Lesson learned: …` (or the
/// same in another language, [`LESSON_MARKERS`]), optionally behind a list
/// bullet, quote marker or bold markers. The colon may be full width or
/// follow a space.
pub fn extract_lessons(message: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in message.lines() {
        let l = line
            .trim()
            .trim_start_matches(['-', '*', '>', '+', ' ', '\t'])
            .trim_start_matches("**")
            .trim_start();
        let rest = LESSON_MARKERS.iter().find_map(|m| {
            // French sets a space before the colon.
            let after = strip_prefix_ignoring_case(l, m)?
                .trim_start_matches("**")
                .trim_start();
            after.strip_prefix(':').or_else(|| after.strip_prefix('：'))
        });
        let Some(rest) = rest else { continue };
        let text = rest.trim().trim_start_matches("**").trim().to_string();
        if text.chars().count() >= 10 && !out.contains(&text) {
            out.push(clip(&text, 1000));
        }
        if out.len() == MAX_LESSONS_PER_STOP {
            break;
        }
    }
    out
}

fn context_output(event: &str, text: String) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": event,
            "additionalContext": text,
        }
    })
}

fn cwd_of(input: &HookInput) -> Result<PathBuf> {
    match input.cwd.as_deref().filter(|c| !c.is_empty()) {
        Some(c) => Ok(PathBuf::from(c)),
        None => std::env::current_dir().context("no cwd in hook input"),
    }
}

/// Handle one hook call. `Ok(None)` means: print nothing.
pub fn handle(event: &str, input: &HookInput, db_path: &Path) -> Result<Option<Value>> {
    let session = input.session_id.as_deref().unwrap_or("unknown");
    let context = context_key(input);
    match event {
        "SessionStart" | "UserPromptSubmit" | "PreToolUse" => {
            let cwd = cwd_of(input)?;
            let project = detect_project(&cwd);
            let file_path;
            let mut raw_file: Option<&str> = None;
            let trigger = match event {
                "SessionStart" => Trigger::SessionStart,
                "UserPromptSubmit" => match input.prompt.as_deref() {
                    Some(p) if !p.trim().is_empty() => Trigger::Prompt(p),
                    _ => return Ok(None),
                },
                _ => {
                    let Some(raw) = input.tool_input.as_ref().and_then(|ti| {
                        FILE_KEYS
                            .iter()
                            .find_map(|k| ti.get(k).and_then(Value::as_str))
                    }) else {
                        return Ok(None);
                    };
                    raw_file = Some(raw);
                    file_path = normalize_path(Path::new(raw), &cwd);
                    Trigger::File(&file_path)
                }
            };
            let store = Store::open_for_hook(db_path)?;
            if let Some(raw) = raw_file
                && work_log_enabled()
                && input
                    .tool_name
                    .as_deref()
                    .is_some_and(|t| worklog::WRITE_TOOLS.contains(&t))
            {
                // The edit is the session's, wherever (subagent) it happens.
                let tool = input.tool_name.as_deref().unwrap_or("");
                if let Err(e) = worklog::record_edit(&store, session, &cwd, raw, tool) {
                    log_line(&format!("work log: {e:#}"));
                }
            }
            if event == "SessionStart"
                && input
                    .source
                    .as_deref()
                    .is_some_and(|s| RESET_SOURCES.contains(&s))
                && let Err(e) = store.reset_context(&context)
            {
                // A store that cannot be written still gives its memories.
                log_line(&format!("reset context: {e:#}"));
            }
            if event == "SessionStart"
                && let Err(e) = store.prune_log(julian_now(), crate::store::LOG_KEEP_DAYS)
            {
                // A busy store is pruned at a later session start.
                log_line(&format!("prune log: {e:#}"));
            }
            let users_session = input.agent_id.as_deref().is_none_or(str::is_empty);
            let panel = (event == "SessionStart")
                .then(|| {
                    crate::serve::live_url(db_path).or_else(|| {
                        // Not from a test build: a test must not leave a
                        // panel behind.
                        (users_session && !cfg!(test) && crate::serve::autostart_wanted(db_path))
                            .then(|| crate::serve::autostart(db_path))
                            .flatten()
                    })
                })
                .flatten();
            // A resumed transcript already has the line.
            let resumed = input.source.as_deref() == Some("resume");
            let recent_work: Vec<worklog::SessionWork> = match trigger {
                Trigger::SessionStart if work_log_enabled() && !resumed => worklog::sessions(
                    &store,
                    Some(&project),
                    LAST_SESSION_DAYS,
                    None,
                    BANNER_SESSIONS + 1,
                )
                .map(|list| {
                    list.into_iter()
                        .filter(|w| w.session_id != session)
                        .take(BANNER_SESSIONS)
                        .collect()
                })
                .unwrap_or_else(|e| {
                    log_line(&format!("work log: {e:#}"));
                    Vec::new()
                }),
                _ => Vec::new(),
            };
            let last_work = recent_work.first().cloned();
            let mut policy = Policy::from_env(trigger);
            let injecting = policy.budget > 0;
            let mut injection = None;
            let mut last = None;
            if injecting {
                // At session start, one line about the last session with
                // edits here, paid for out of the same budget.
                last = last_work
                    .as_ref()
                    .map(worklog::session_line)
                    .filter(|l| estimate_tokens(l) + 1 < policy.budget);
                if let Some(l) = &last {
                    policy.budget -= estimate_tokens(l) + 1;
                }
                injection =
                    inject::build(&store, trigger, &project, &context, julian_now(), &policy)?;
            }
            // `MUISTIO_BANNER=0` silences the link too: with the panel
            // started at every session, it would show at every start.
            let panel_line = || {
                panel
                    .as_deref()
                    .filter(|_| banner_enabled())
                    .map(|u| format!("Muistio panel: {u}"))
            };
            // Budget 0 turns session start off, note included; an empty
            // store has nothing to tell (the panel's link still shows).
            let message = if event == "SessionStart"
                && shows_banner(input)
                && injecting
                && has_memories(&store)
            {
                banner(&store, injection.as_ref(), &recent_work, panel.as_deref())
                    .map(Some)
                    .unwrap_or_else(|e| {
                        // The panel's link still reaches the user.
                        log_line(&format!("banner: {e:#}"));
                        panel_line()
                    })
            } else {
                panel_line()
            };
            let text = match (injection.map(|i| i.text), last) {
                (Some(t), Some(l)) => Some(format!("{t}\n{l}")),
                (Some(t), None) => Some(t),
                (None, Some(l)) => Some(l),
                (None, None) => None,
            };
            Ok(match (text, message) {
                (Some(t), Some(m)) => {
                    let mut out = context_output(event, t);
                    out["systemMessage"] = json!(m);
                    Some(out)
                }
                (Some(t), None) => Some(context_output(event, t)),
                (None, Some(m)) => Some(json!({ "systemMessage": m })),
                (None, None) => None,
            })
        }
        agents::RECORD_EDIT => {
            let cwd = cwd_of(input)?;
            let Some(raw) = input
                .tool_input
                .as_ref()
                .and_then(|ti| ti.get("file_path"))
                .and_then(Value::as_str)
            else {
                return Ok(None);
            };
            if work_log_enabled() {
                let store = Store::open_for_hook(db_path)?;
                worklog::record_edit(&store, session, &cwd, raw, "Edit")?;
            }
            Ok(None)
        }
        "Stop" => {
            if input.stop_hook_active == Some(true) {
                return Ok(None);
            }
            if work_log_enabled() {
                let store = Store::open_for_hook(db_path)?;
                if let Err(e) = worklog::refresh_commits(&store, session) {
                    log_line(&format!("work log: {e:#}"));
                }
            }
            let Some(message) = input.last_assistant_message.as_deref() else {
                return Ok(None);
            };
            let lessons = extract_lessons(message);
            if lessons.is_empty() {
                return Ok(None);
            }
            let project = detect_project(&cwd_of(input)?);
            let store = Store::open_for_hook(db_path)?;
            let mut lines = Vec::new();
            for lesson in lessons {
                // Scrubbed before it is clipped (a key cut short by the
                // clip would no longer look like one) and before it is
                // echoed: the user sees what is stored, never the secret.
                let lesson = crate::redact::scrub(&lesson).text;
                let new = NewMemory {
                    kind: Kind::Rule,
                    title: clip(&lesson, 120),
                    body: lesson,
                    project: Some(project.clone()),
                    anchors: Vec::new(),
                    source_key: None,
                    aliases: Vec::new(),
                };
                if let Some(id) = gate::suggest(&store, &new, Some(session))? {
                    let stored = gate::sanitize(&new);
                    lines.push(format!(
                        "Muistio suggests remembering #{id}: \"{}\". Keep it: `muistio approve {id}` · drop it: `muistio reject {id}`",
                        clip(&stored.title, 100)
                    ));
                }
            }
            if lines.is_empty() {
                return Ok(None);
            }
            Ok(Some(json!({ "systemMessage": lines.join("\n") })))
        }
        _ => Ok(None),
    }
}

fn run(
    event: &str,
    agent: Agent,
    db: Option<&Path>,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
) -> Result<()> {
    let mut raw = String::new();
    stdin
        .take(MAX_INPUT_BYTES + 1)
        .read_to_string(&mut raw)
        .context("cannot read hook input")?;
    ensure!(
        raw.len() as u64 <= MAX_INPUT_BYTES,
        "hook input is over {} MiB; ignored",
        MAX_INPUT_BYTES >> 20
    );
    let db_path = paths::database_path(db)?;
    let output = if agent == Agent::Claude {
        let input: HookInput =
            serde_json::from_str(&raw).context("hook input is not valid JSON")?;
        handle(event, &input, &db_path)?
    } else {
        let value: Value = serde_json::from_str(&raw).context("hook input is not valid JSON")?;
        let mut answers = Vec::new();
        for (internal, call) in agents::calls(agent, event, &value) {
            let input: HookInput = serde_json::from_value(call)?;
            if let Some(a) = handle(internal, &input, &db_path)? {
                answers.push(a);
            }
        }
        agents::render(agent, event, &answers)
    };
    if let Some(output) = output {
        let text = serde_json::to_string(&output)?;
        out.write_all(text.as_bytes())?;
        out.flush()?;
    }
    Ok(())
}

thread_local! {
    /// Whether this thread is inside [`main`]: only its panics are logged.
    static IN_HOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread is running a hook now.
pub fn in_hook() -> bool {
    IN_HOOK.with(std::cell::Cell::get)
}

/// Log panics inside a hook to the log file, never to the session; any
/// other panic (another thread, a test) goes to the hook installed before.
/// Installed once per process.
fn install_panic_logger() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if IN_HOOK.with(std::cell::Cell::get) {
                log_line(&format!("hook panic: {info}"));
            } else {
                previous(info);
            }
        }));
    });
}

/// Entry point for `muistio hook <Event>`. Always exits 0; errors and panics
/// go to the log file, never to the user's session.
pub fn main(
    event: &str,
    agent: Agent,
    db: Option<&Path>,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
) -> ExitCode {
    install_panic_logger();
    let mut buffer: Vec<u8> = Vec::new();
    IN_HOOK.with(|f| f.set(true));
    let result = catch_unwind(AssertUnwindSafe(|| {
        run(event, agent, db, stdin, &mut buffer)
    }));
    IN_HOOK.with(|f| f.set(false));
    match result {
        Ok(Ok(())) => {
            // Print only after everything succeeded, so a failure halfway
            // never leaves partial JSON on stdout.
            let _ = out.write_all(&buffer);
            let _ = out.flush();
        }
        Ok(Err(err)) => log_line(&format!("hook {event} failed: {err:#}")),
        Err(_) => {} // already logged by the panic hook
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lessons_are_found_in_common_markdown_shapes() {
        let msg = "Done.\n\nLesson: run the migration check before deploying to beta.\n\
                   - **Lesson learned:** never trust the health endpoint alone\n\
                   > lesson: too short\n\
                   Not a lesson: this line does not start with the marker\n";
        assert_eq!(
            extract_lessons(msg),
            vec![
                "run the migration check before deploying to beta.",
                "never trust the health endpoint alone"
            ]
        );
    }

    #[test]
    fn lessons_are_found_in_other_languages() {
        let cases = [
            (
                "Ders: beta'ya göndermeden önce göç kontrolünü çalıştır.",
                "beta'ya göndermeden önce göç kontrolünü çalıştır.",
            ),
            (
                "- **Lektion:** Den Health-Endpoint nie allein prüfen",
                "Den Health-Endpoint nie allein prüfen",
            ),
            (
                "Leçon : pas de déploiement le vendredi en production",
                "pas de déploiement le vendredi en production",
            ),
            (
                "LECCIÓN: los importes se guardan en céntimos enteros",
                "los importes se guardan en céntimos enteros",
            ),
            (
                "Урок: пароли никогда не пишем в журнал",
                "пароли никогда не пишем в журнал",
            ),
            (
                "教训：数据库迁移必须向后兼容，删除列要等下一个版本",
                "数据库迁移必须向后兼容，删除列要等下一个版本",
            ),
            (
                "教訓: 請求書の税額は行ごとに計算して合計だけを丸める",
                "請求書の税額は行ごとに計算して合計だけを丸める",
            ),
        ];
        for (line, lesson) in cases {
            assert_eq!(extract_lessons(line), vec![lesson], "{line}");
        }
        for line in [
            "Dersler: a longer word is not a marker",
            "Lessons: nor is the plural",
            "Ders notu: nor a marker followed by more words",
        ] {
            assert!(extract_lessons(line).is_empty(), "{line}");
        }
    }

    #[test]
    fn lessons_are_capped_and_deduplicated() {
        let msg = "Lesson: aaaaaaaaaaaa\nLesson: aaaaaaaaaaaa\nLesson: bbbbbbbbbbbb\n\
                   Lesson: cccccccccccc\nLesson: dddddddddddd\n";
        assert_eq!(extract_lessons(msg).len(), MAX_LESSONS_PER_STOP);
        assert!(extract_lessons("no markers here").is_empty());
    }

    #[test]
    fn subagents_and_compaction_get_memories_their_context_lacks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rates.rs");
        std::fs::write(&file, "const R: u32 = 1350;\n").unwrap();
        let db = dir.path().join("m.db");
        {
            let store = Store::open(&db).unwrap();
            let new = NewMemory {
                kind: Kind::Fact,
                title: "Reduced VAT is 13.5".into(),
                body: "since 2026".into(),
                project: None,
                anchors: vec![crate::anchor::resolve("rates.rs:1", dir.path()).unwrap()],
                source_key: None,
                aliases: Vec::new(),
            };
            gate::write(&store, &new, gate::Approval::Explicit).unwrap();
        }
        let cwd = dir.path().to_string_lossy().replace('\\', "/");
        let edit = |agent: Option<&str>| -> bool {
            let input = HookInput {
                session_id: Some("s1".into()),
                cwd: Some(cwd.clone()),
                tool_input: Some(json!({ "file_path": file.to_string_lossy() })),
                agent_id: agent.map(str::to_string),
                ..HookInput::default()
            };
            handle("PreToolUse", &input, &db).unwrap().is_some()
        };
        let start = |source: &str| {
            let input = HookInput {
                session_id: Some("s1".into()),
                cwd: Some(cwd.clone()),
                source: Some(source.into()),
                ..HookInput::default()
            };
            handle("SessionStart", &input, &db).unwrap();
        };
        assert!(edit(None), "first edit in the main context");
        assert!(!edit(None), "already in the main context");
        assert!(edit(Some("agent-1")), "a subagent has its own context");
        assert!(!edit(Some("agent-1")));
        start("resume");
        assert!(!edit(None), "a resumed transcript still has it");
        start("compact");
        assert!(edit(None), "compaction dropped it");
        assert!(
            !edit(Some("agent-1")),
            "the subagent's context was not compacted"
        );
    }

    #[test]
    fn a_lesson_with_a_secret_is_never_echoed_or_stored_in_clear() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        let key = format!("sk-ant-{}", "a1".repeat(20));
        // The key straddles the title's clip at 120 characters.
        let lesson = format!("Lesson: {} {key} rotate it", "word ".repeat(21));
        let input = HookInput {
            session_id: Some("s".into()),
            cwd: Some(dir.path().to_string_lossy().to_string()),
            last_assistant_message: Some(lesson),
            ..HookInput::default()
        };
        let out = handle("Stop", &input, &db).unwrap().unwrap();
        let shown = out["systemMessage"].as_str().unwrap();
        assert!(shown.contains("muistio approve"));
        assert!(!shown.contains("sk-ant-"), "{shown}");
        let store = Store::open(&db).unwrap();
        let (title, body): (String, String) = store
            .connection()
            .query_row("SELECT title, body FROM suggestion", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert!(!title.contains("sk-ant-") && !body.contains("sk-ant-"));
        assert!(body.contains("[REDACTED:anthropic-key]"));
    }

    #[test]
    fn a_read_only_store_still_gives_its_memories() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        {
            let store = Store::open(&db).unwrap();
            gate::write(
                &store,
                &NewMemory {
                    kind: Kind::Rule,
                    title: "Invoice numbers are never reused".into(),
                    body: "a cancelled invoice keeps its number".into(),
                    project: None,
                    anchors: Vec::new(),
                    source_key: None,
                    aliases: Vec::new(),
                },
                gate::Approval::Explicit,
            )
            .unwrap();
        }
        let set_ro = |ro: bool| {
            for entry in std::fs::read_dir(dir.path()).unwrap() {
                let path = entry.unwrap().path();
                let mut p = std::fs::metadata(&path).unwrap().permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                p.set_readonly(ro);
                std::fs::set_permissions(&path, p).unwrap();
            }
        };
        set_ro(true);
        // A new session (whose start resets its context), and a prompt in
        // another one (where the store can be written, as for root on
        // Linux, a memory shown at a session's start is not shown again).
        let start = HookInput {
            session_id: Some("s0".into()),
            cwd: Some(dir.path().to_string_lossy().to_string()),
            source: Some("startup".into()),
            ..HookInput::default()
        };
        let input = HookInput {
            session_id: Some("s".into()),
            cwd: Some(dir.path().to_string_lossy().to_string()),
            prompt: Some("how do we number an invoice?".into()),
            ..HookInput::default()
        };
        let started = handle("SessionStart", &start, &db);
        let out = handle("UserPromptSubmit", &input, &db);
        set_ro(false);
        for out in [started, out] {
            let out = out.unwrap().expect("memories still injected");
            assert!(
                out["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .unwrap()
                    .contains("never reused")
            );
        }
    }

    #[test]
    fn a_resumed_session_does_not_get_its_start_set_again() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        {
            let store = Store::open(&db).unwrap();
            gate::write(
                &store,
                &NewMemory {
                    kind: Kind::Rule,
                    title: "Always run the linter".into(),
                    body: "before a commit".into(),
                    project: None,
                    anchors: Vec::new(),
                    source_key: None,
                    aliases: Vec::new(),
                },
                gate::Approval::Explicit,
            )
            .unwrap();
        }
        let start = |source: &str| -> bool {
            let input = HookInput {
                session_id: Some("s1".into()),
                cwd: Some(dir.path().to_string_lossy().to_string()),
                source: Some(source.into()),
                ..HookInput::default()
            };
            handle("SessionStart", &input, &db)
                .unwrap()
                .and_then(|o| {
                    o["hookSpecificOutput"]["additionalContext"]
                        .as_str()
                        .map(|c| c.contains("linter"))
                })
                .unwrap_or(false)
        };
        assert!(start("startup"));
        assert!(!start("resume"), "the resumed transcript still has it");
        assert!(start("compact"), "compaction dropped it");
        assert!(!start("resume"));
        assert!(start("clear"));
        assert!(start("startup"), "a fresh start under the same id");
    }

    #[test]
    fn a_running_panel_is_shown_to_the_user_not_to_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        let store = Store::open(&db).unwrap();
        gate::write(
            &store,
            &NewMemory {
                kind: Kind::Rule,
                title: "Always run the linter".into(),
                body: "Always run the linter before a commit".into(),
                project: None,
                anchors: Vec::new(),
                source_key: None,
                aliases: Vec::new(),
            },
            gate::Approval::Explicit,
        )
        .unwrap();
        drop(store);
        let input = HookInput {
            session_id: Some("s".into()),
            cwd: Some(dir.path().to_string_lossy().to_string()),
            source: Some("startup".into()),
            ..HookInput::default()
        };
        let message = |out: &Value| out["systemMessage"].as_str().unwrap().to_string();
        let out = handle("SessionStart", &input, &db).unwrap().unwrap();
        assert!(!message(&out).contains("panel"), "no panel running");

        let mut panel = crate::serve::Panel::bind(&db, 0).unwrap();
        let url = panel.url();
        let published = panel.publish(&db).unwrap();
        std::thread::spawn(move || panel.run());
        let out = handle("SessionStart", &input, &db).unwrap().unwrap();
        assert!(message(&out).contains(&format!("panel: {url}")));
        let token = url.rsplit("#t=").next().unwrap();
        let context = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("linter"), "memories still injected");
        assert!(
            !context.contains(token),
            "the token never reaches the model"
        );
        // Resumed: the note is not repeated, but a running panel's link is.
        let resume = HookInput {
            session_id: input.session_id.clone(),
            cwd: input.cwd.clone(),
            source: Some("resume".into()),
            ..HookInput::default()
        };
        let out = handle("SessionStart", &resume, &db).unwrap().unwrap();
        assert_eq!(out["systemMessage"], format!("Muistio panel: {url}"));
        drop(published);
        let out = handle("SessionStart", &input, &db).unwrap().unwrap();
        assert!(!message(&out).contains("panel"), "stopped panel");
        let out = handle("SessionStart", &resume, &db).unwrap();
        assert!(
            out.is_none_or(|o| o.get("systemMessage").is_none()),
            "no note on resume"
        );
    }

    #[test]
    fn a_new_session_lists_the_recent_sessions_here_for_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(proj.join(".git")).unwrap();
        let db = dir.path().join("m.db");
        let store = Store::open(&db).unwrap();
        for i in 0..12 {
            gate::write(
                &store,
                &NewMemory {
                    kind: Kind::Rule,
                    title: format!("House rule number {i}"),
                    body: format!("House rule number {i}, every time."),
                    project: None,
                    anchors: Vec::new(),
                    source_key: None,
                    aliases: Vec::new(),
                },
                gate::Approval::Explicit,
            )
            .unwrap();
        }
        for i in 0..7 {
            let file = proj.join(format!("file{i}.rs"));
            worklog::record_edit(
                &store,
                &format!("old{i}"),
                &proj,
                &file.to_string_lossy(),
                "Edit",
            )
            .unwrap();
        }
        worklog::record_edit(
            &store,
            "now",
            &proj,
            &proj.join("mine.rs").to_string_lossy(),
            "Edit",
        )
        .unwrap();
        drop(store);
        let input = HookInput {
            session_id: Some("now".into()),
            cwd: Some(proj.to_string_lossy().to_string()),
            source: Some("startup".into()),
            ..HookInput::default()
        };
        let out = handle("SessionStart", &input, &db).unwrap().unwrap();
        let shown = out["systemMessage"].as_str().unwrap();
        let titles = shown.lines().filter(|l| l.starts_with("  · #")).count();
        assert_eq!(titles, BANNER_TITLES.min(12), "{shown}");
        assert!(
            shown.contains(&format!("last {BANNER_SESSIONS} sessions here")),
            "{shown}"
        );
        let listed = shown
            .lines()
            .filter(|l| l.contains(" UTC: edited "))
            .count();
        assert_eq!(listed, BANNER_SESSIONS, "{shown}");
        assert!(
            !shown.contains("mine.rs"),
            "this session is not a past one: {shown}"
        );
        let context = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            context.matches(" UTC: edited ").count() <= 1,
            "the model still gets one line about the last session"
        );
    }

    #[test]
    fn a_new_session_tells_the_user_what_it_got_and_what_waits() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        let store = Store::open(&db).unwrap();
        let rule = |title: &str| NewMemory {
            kind: Kind::Rule,
            title: title.into(),
            body: format!("{title}, every time."),
            project: None,
            anchors: Vec::new(),
            source_key: None,
            aliases: Vec::new(),
        };
        let id = gate::write(
            &store,
            &rule("Always run the linter before a commit"),
            gate::Approval::Explicit,
        )
        .unwrap()
        .id();
        gate::suggest(&store, &rule("Tag releases from main only"), Some("old")).unwrap();
        drop(store);
        let input = |source: &str| HookInput {
            session_id: Some("s".into()),
            cwd: Some(dir.path().to_string_lossy().to_string()),
            source: Some(source.into()),
            ..HookInput::default()
        };
        let out = handle("SessionStart", &input("startup"), &db)
            .unwrap()
            .unwrap();
        let shown = out["systemMessage"].as_str().unwrap();
        assert!(
            shown.starts_with("Muistio: 1 memory of 1 loaded into this session (1 rule, ~"),
            "{shown}"
        );
        assert!(
            shown.contains(&format!("#{id} Always run the linter")),
            "{shown}"
        );
        assert!(shown.contains("1 suggestion waits"), "{shown}");
        let context = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            !context.contains("loaded into this session"),
            "the note is the user's, not the model's"
        );
        // A subagent's start is not the user's session.
        let sub = HookInput {
            agent_id: Some("helper".into()),
            ..input("startup")
        };
        let out = handle("SessionStart", &sub, &db).unwrap();
        assert!(out.is_none_or(|o| o.get("systemMessage").is_none()));

        // `/clear` starts afresh: the note again. Compacting goes on.
        let out = handle("SessionStart", &input("clear"), &db)
            .unwrap()
            .unwrap();
        assert!(out["systemMessage"].as_str().is_some());
        let out = handle("SessionStart", &input("compact"), &db).unwrap();
        assert!(out.is_none_or(|o| o.get("systemMessage").is_none()));
    }

    #[test]
    fn edits_are_logged_and_the_next_session_starts_with_them() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let db = dir.path().join("m.db");
        let cwd = repo.to_string_lossy().to_string();
        let tool = |session: &str, name: &str, file: &str| {
            let input = HookInput {
                session_id: Some(session.into()),
                cwd: Some(cwd.clone()),
                tool_name: Some(name.into()),
                tool_input: Some(json!({ "file_path": repo.join(file).to_string_lossy() })),
                ..HookInput::default()
            };
            handle("PreToolUse", &input, &db).unwrap();
        };
        let start = |session: &str| -> Option<String> {
            let input = HookInput {
                session_id: Some(session.into()),
                cwd: Some(cwd.clone()),
                source: Some("startup".into()),
                ..HookInput::default()
            };
            // What the model gets; the user's note comes every time.
            handle("SessionStart", &input, &db).unwrap().and_then(|v| {
                v["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .map(String::from)
            })
        };
        assert_eq!(start("s0"), None, "nothing yet");
        tool("s1", "Read", "notes.md");
        assert_eq!(start("s2"), None, "reading is not editing");
        tool("s1", "Edit", "src/lib.rs");
        tool("s1", "Write", "README.md");
        let text = start("s2").unwrap();
        assert!(text.starts_with("Last session with edits here, "), "{text}");
        assert!(
            text.contains("edited README.md, src/lib.rs"),
            "last edited first: {text}"
        );
        assert_eq!(start("s1"), None, "not the session itself");

        // With memories, the line comes after them and the total stays in budget.
        {
            let store = Store::open(&db).unwrap();
            for i in 0..80 {
                let new = NewMemory {
                    kind: Kind::Rule,
                    // Long titles: 40 candidates overflow the budget, so the
                    // test sees whether the line is paid for out of it.
                    title: format!(
                        "Rule number {i} {}",
                        "about something long enough to count ".repeat(1 + i % 6)
                    ),
                    body: "b".into(),
                    project: None,
                    anchors: Vec::new(),
                    source_key: None,
                    aliases: Vec::new(),
                };
                gate::write(&store, &new, gate::Approval::Explicit).unwrap();
            }
        }
        let text = start("s3").unwrap();
        assert!(text.starts_with(crate::inject::HEADER), "{text}");
        let (memories, line) = text.rsplit_once('\n').unwrap();
        assert!(line.starts_with("Last session"), "{text}");
        let budget = Policy::default_for(Trigger::SessionStart).budget;
        let line_cost = estimate_tokens(line) + 1;
        // Precondition: without the line ("s1" is the logged session itself,
        // so it gets none) the memories alone would not leave room for it.
        let alone = estimate_tokens(&start("s1").unwrap());
        assert!(
            alone + line_cost > budget,
            "test cannot tell: {alone} + {line_cost} <= {budget}"
        );
        assert!(
            estimate_tokens(memories) + line_cost <= budget,
            "line not paid for out of the budget"
        );
    }

    #[test]
    fn input_ignores_unknown_fields() {
        let input: HookInput = serde_json::from_str(
            r#"{"session_id":"s","hook_event_name":"SessionStart","source":"startup","effort":{"level":"high"},"new_field":[1,2]}"#,
        )
        .unwrap();
        assert_eq!(input.session_id.as_deref(), Some("s"));
        assert_eq!(input.source.as_deref(), Some("startup"));
    }
}
