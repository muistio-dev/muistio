//! Other coding agents' hooks, translated to and from Claude Code's.
//!
//! `muistio hook <Event> --agent <name>` reads that agent's hook JSON,
//! turns it into one or more Claude Code-shaped calls of [`crate::hook`],
//! and writes the answer in the agent's own shape. The core never learns
//! about other agents. Contracts as documented on 2026-12-18:
//!
//! * **Codex CLI** (`~/.codex/hooks.json`): Claude Code's events, fields
//!   and output. File edits come as `apply_patch` with the patch text in
//!   `tool_input.command`; the files are its `*** Update/Add/Delete File:`
//!   lines.
//! * **Gemini CLI** (`hooks` in `~/.gemini/settings.json`): `SessionStart`,
//!   `BeforeAgent` (a prompt), `AfterTool` (a file tool ran: context can
//!   be added only after a tool, not before), `AfterAgent` (turn end,
//!   `prompt_response`). Output: `hookSpecificOutput.additionalContext`.
//! * **Cursor** (`~/.cursor/hooks.json`): `sessionStart` and `postToolUse`
//!   take `additional_context`; `afterFileEdit` is recorded in the work
//!   log; `stop` refreshes the work log's commits. Cursor offers no way to
//!   add context when a prompt is sent, so prompts get no memories. Ids
//!   come as `conversation_id`, the folder as `workspace_roots[0]`.

use std::fmt;
use std::str::FromStr;

use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    Gemini,
    Cursor,
}

impl FromStr for Agent {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Ok(Agent::Claude),
            "codex" => Ok(Agent::Codex),
            "gemini" => Ok(Agent::Gemini),
            "cursor" => Ok(Agent::Cursor),
            other => Err(format!(
                "unknown agent '{other}' (claude, codex, gemini, cursor)"
            )),
        }
    }
}

impl Agent {
    /// The agent's name as its users know it, for text they read.
    pub fn display_name(self) -> &'static str {
        match self {
            Agent::Claude => "Claude",
            Agent::Codex => "Codex",
            Agent::Gemini => "Gemini",
            Agent::Cursor => "Cursor",
        }
    }
}

impl fmt::Display for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Gemini => "gemini",
            Agent::Cursor => "cursor",
        })
    }
}

/// Internal event that only records an edit in the work log (no output).
pub const RECORD_EDIT: &str = "RecordEdit";

/// One Claude Code-shaped call: the event and its input.
pub type Call = (&'static str, Value);

/// Paths named in a Codex `apply_patch` text.
pub fn patch_paths(patch: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in patch.lines() {
        let line = line.trim();
        for prefix in [
            "*** Update File:",
            "*** Add File:",
            "*** Delete File:",
            "*** Move to:",
        ] {
            if let Some(p) = line.strip_prefix(prefix) {
                let p = p.trim().to_string();
                if !p.is_empty() && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

fn get_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// A file tool's path, under any of the keys agents use.
fn file_of(tool_input: &Value) -> Option<String> {
    [
        "file_path",
        "path",
        "target_file",
        "notebook_path",
        "filePath",
    ]
    .iter()
    .find_map(|k| get_str(tool_input, k))
    .map(str::to_string)
}

fn with(base: &Map<String, Value>, extra: Value) -> Value {
    let mut m = base.clone();
    if let Value::Object(e) = extra {
        m.extend(e);
    }
    Value::Object(m)
}

/// The common fields of a Claude Code hook input.
fn base(session: Option<&str>, cwd: Option<&str>) -> Map<String, Value> {
    let mut m = Map::new();
    if let Some(s) = session {
        m.insert("session_id".into(), json!(s));
    }
    if let Some(c) = cwd {
        m.insert("cwd".into(), json!(c));
    }
    m
}

/// Translate an agent's hook call into Claude Code-shaped calls. An empty
/// list means: nothing for Muistio to do.
pub fn calls(agent: Agent, event: &str, input: &Value) -> Vec<Call> {
    match agent {
        Agent::Claude => Vec::new(),
        Agent::Codex => codex(event, input),
        Agent::Gemini => gemini(event, input),
        Agent::Cursor => cursor(event, input),
    }
}

fn codex(event: &str, input: &Value) -> Vec<Call> {
    let ev: &'static str = match event {
        "SessionStart" => "SessionStart",
        "UserPromptSubmit" => "UserPromptSubmit",
        "PreToolUse" => "PreToolUse",
        "Stop" => "Stop",
        _ => return Vec::new(),
    };
    if ev != "PreToolUse" {
        return vec![(ev, input.clone())];
    }
    let tool_input = input.get("tool_input").cloned().unwrap_or(Value::Null);
    if file_of(&tool_input).is_some() {
        return vec![(ev, input.clone())];
    }
    let Some(patch) = get_str(&tool_input, "command").or_else(|| get_str(&tool_input, "patch"))
    else {
        return Vec::new();
    };
    let base = input.as_object().cloned().unwrap_or_default();
    patch_paths(patch)
        .into_iter()
        .map(|p| {
            (
                "PreToolUse",
                with(
                    &base,
                    json!({ "tool_name": "Edit", "tool_input": { "file_path": p } }),
                ),
            )
        })
        .collect()
}

/// Gemini's file tools that write.
const GEMINI_WRITE_TOOLS: &[&str] = &["write_file", "replace"];

fn gemini(event: &str, input: &Value) -> Vec<Call> {
    let base = base(get_str(input, "session_id"), get_str(input, "cwd"));
    match event {
        "SessionStart" => vec![(
            "SessionStart",
            with(
                &base,
                json!({ "source": get_str(input, "source").unwrap_or("startup") }),
            ),
        )],
        "BeforeAgent" => match get_str(input, "prompt") {
            Some(p) => vec![("UserPromptSubmit", with(&base, json!({ "prompt": p })))],
            None => Vec::new(),
        },
        "AfterTool" => {
            let tool = get_str(input, "tool_name").unwrap_or("");
            let Some(path) = input.get("tool_input").and_then(file_of) else {
                return Vec::new();
            };
            let name = if GEMINI_WRITE_TOOLS.contains(&tool) {
                "Edit"
            } else {
                "Read"
            };
            vec![(
                "PreToolUse",
                with(
                    &base,
                    json!({ "tool_name": name, "tool_input": { "file_path": path } }),
                ),
            )]
        }
        "AfterAgent" => vec![(
            "Stop",
            with(
                &base,
                json!({
                    "stop_hook_active": input.get("stop_hook_active").and_then(Value::as_bool).unwrap_or(false),
                    "last_assistant_message": get_str(input, "prompt_response"),
                }),
            ),
        )],
        _ => Vec::new(),
    }
}

fn cursor(event: &str, input: &Value) -> Vec<Call> {
    let session = get_str(input, "conversation_id").or_else(|| get_str(input, "session_id"));
    let cwd = get_str(input, "cwd").or_else(|| {
        input
            .get("workspace_roots")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
    });
    let base = base(session, cwd);
    match event {
        "sessionStart" => vec![("SessionStart", with(&base, json!({ "source": "startup" })))],
        "postToolUse" => {
            let Some(path) = input.get("tool_input").and_then(file_of) else {
                return Vec::new();
            };
            let name = match get_str(input, "tool_name") {
                Some("Write") => "Write",
                _ => "Read",
            };
            vec![(
                "PreToolUse",
                with(
                    &base,
                    json!({ "tool_name": name, "tool_input": { "file_path": path } }),
                ),
            )]
        }
        "afterFileEdit" => match get_str(input, "file_path") {
            Some(p) => vec![(
                RECORD_EDIT,
                with(
                    &base,
                    json!({ "tool_name": "Edit", "tool_input": { "file_path": p } }),
                ),
            )],
            None => Vec::new(),
        },
        "stop" => vec![("Stop", with(&base, json!({ "stop_hook_active": false })))],
        _ => Vec::new(),
    }
}

/// Write Claude Code-shaped outputs in the agent's shape. `outputs` are
/// the answers of the calls, in order; `None` means print nothing.
pub fn render(agent: Agent, event: &str, outputs: &[Value]) -> Option<Value> {
    let context: Vec<&str> = outputs
        .iter()
        .filter_map(|o| {
            o.pointer("/hookSpecificOutput/additionalContext")
                .and_then(Value::as_str)
        })
        .collect();
    let messages: Vec<&str> = outputs
        .iter()
        .filter_map(|o| o.get("systemMessage").and_then(Value::as_str))
        .collect();
    let context = (!context.is_empty()).then(|| context.join("\n"));
    let message = (!messages.is_empty()).then(|| messages.join("\n"));
    match agent {
        Agent::Claude => outputs.first().cloned(),
        Agent::Codex | Agent::Gemini => {
            let mut out = Map::new();
            if let Some(c) = context {
                out.insert(
                    "hookSpecificOutput".into(),
                    json!({ "hookEventName": event, "additionalContext": c }),
                );
            }
            if let Some(m) = message {
                out.insert("systemMessage".into(), json!(m));
            }
            (!out.is_empty()).then_some(Value::Object(out))
        }
        Agent::Cursor => context.map(|c| json!({ "additional_context": c })),
    }
}

/// How `agent` must name this program in a hook command. Codex, Gemini
/// and Cursor run hook commands through PowerShell on Windows, where a
/// quoted path is a string, not a command: the hook fails, silently. A
/// path without spaces goes bare; one with spaces gets PowerShell's call
/// operator there, and quotes everywhere else (Claude Code runs hooks
/// through a POSIX shell).
pub fn invocation(agent: Agent, command: &str, windows: bool) -> String {
    if !command.chars().any(char::is_whitespace) {
        command.to_string()
    } else if windows && agent != Agent::Claude {
        format!("& '{}'", command.replace('\'', "''"))
    } else {
        format!("\"{command}\"")
    }
}

/// The hook configuration to add for `agent`, with `command` the path of
/// this program.
pub fn config(agent: Agent, command: &str) -> Value {
    let program = invocation(agent, command, cfg!(windows));
    let cmd = |event: &str| format!("{program} hook {event} --agent {agent}");
    match agent {
        Agent::Claude => {
            let h = |e: &str| json!([{ "hooks": [{ "type": "command", "command": format!("{program} hook {e}") }] }]);
            json!({ "hooks": {
                "SessionStart": h("SessionStart"),
                "UserPromptSubmit": h("UserPromptSubmit"),
                "PreToolUse": [{ "matcher": "Read|Edit|Write|MultiEdit|NotebookEdit", "hooks": [{ "type": "command", "command": format!("{program} hook PreToolUse") }] }],
                "Stop": h("Stop"),
            }})
        }
        Agent::Codex => {
            let h = |e: &str| json!([{ "hooks": [{ "type": "command", "command": cmd(e), "timeout": 10 }] }]);
            json!({ "hooks": {
                "SessionStart": h("SessionStart"),
                "UserPromptSubmit": h("UserPromptSubmit"),
                "PreToolUse": [{ "matcher": "Edit|Write", "hooks": [{ "type": "command", "command": cmd("PreToolUse"), "timeout": 10 }] }],
                "Stop": h("Stop"),
            }})
        }
        Agent::Gemini => {
            let h = |e: &str| json!([{ "hooks": [{ "type": "command", "name": "muistio", "command": cmd(e), "timeout": 10000 }] }]);
            json!({ "hooks": {
                "SessionStart": h("SessionStart"),
                "BeforeAgent": h("BeforeAgent"),
                "AfterTool": [{ "matcher": "read_file|write_file|replace", "hooks": [{ "type": "command", "name": "muistio", "command": cmd("AfterTool"), "timeout": 10000 }] }],
                "AfterAgent": h("AfterAgent"),
            }})
        }
        Agent::Cursor => {
            let h = |e: &str| json!([{ "command": cmd(e), "timeout": 10 }]);
            json!({ "version": 1, "hooks": {
                "sessionStart": h("sessionStart"),
                "postToolUse": [{ "matcher": "Read|Write", "command": cmd("postToolUse"), "timeout": 10 }],
                "afterFileEdit": h("afterFileEdit"),
                "stop": h("stop"),
            }})
        }
    }
}

/// What the owner still has to do, or know, after `muistio install`.
pub fn install_note(agent: Agent) -> Option<&'static str> {
    match agent {
        Agent::Codex => Some(
            "Codex runs new hooks only once you have reviewed and trusted them: open Codex \
             and run /hooks.",
        ),
        Agent::Cursor => Some(
            "Cursor cannot add context when a prompt is sent, so prompts get no memories; \
             session start and file tools do.",
        ),
        Agent::Claude | Agent::Gemini => None,
    }
}

/// Where `agent` reads the configuration from `config`, and how to add
/// the MCP server.
pub fn config_help(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => {
            "Merge into ~/.claude/settings.json. MCP: claude mcp add --scope user muistio -- muistio mcp"
        }
        Agent::Codex => {
            "Merge into ~/.codex/hooks.json, then review and trust the hooks with /hooks. \
             MCP: codex mcp add muistio -- muistio mcp"
        }
        Agent::Gemini => {
            "Merge into ~/.gemini/settings.json. MCP: add \"mcpServers\": {\"muistio\": \
             {\"command\": \"muistio\", \"args\": [\"mcp\"]}} to the same file"
        }
        Agent::Cursor => {
            "Merge into ~/.cursor/hooks.json. MCP: add \"mcpServers\": {\"muistio\": \
             {\"type\": \"stdio\", \"command\": \"muistio\", \"args\": [\"mcp\"]}} to ~/.cursor/mcp.json. \
             Cursor cannot add context when a prompt is sent, so prompts get no memories."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_patches_name_every_file_they_touch() {
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-x\n+y\n*** Add File: docs/new.md\n+hi\n\
                     *** Update File: src/a.rs\n*** Move to: src/b.rs\n*** End Patch";
        assert_eq!(
            patch_paths(patch),
            vec!["src/a.rs", "docs/new.md", "src/b.rs"]
        );
        let input = json!({ "session_id": "s", "cwd": "/w", "tool_name": "apply_patch",
                            "tool_input": { "command": patch } });
        let calls = calls(Agent::Codex, "PreToolUse", &input);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[1].1["tool_input"]["file_path"], "docs/new.md");
        assert_eq!(calls[1].1["tool_name"], "Edit");
        assert_eq!(calls[1].1["session_id"], "s");
        // A shell command is not a file.
        let shell = json!({ "tool_name": "Bash", "tool_input": { "command": "ls -la" } });
        assert!(super::calls(Agent::Codex, "PreToolUse", &shell).is_empty());
    }

    #[test]
    fn gemini_and_cursor_map_to_claude_events() {
        let g = calls(
            Agent::Gemini,
            "AfterAgent",
            &json!({ "session_id": "s", "cwd": "/w", "prompt_response": "Lesson: x y z w v u" }),
        );
        assert_eq!(g[0].0, "Stop");
        assert_eq!(g[0].1["last_assistant_message"], "Lesson: x y z w v u");
        let g = calls(
            Agent::Gemini,
            "AfterTool",
            &json!({ "session_id": "s", "tool_name": "replace", "tool_input": { "file_path": "/w/a.rs" } }),
        );
        assert_eq!(
            (g[0].0, g[0].1["tool_name"].as_str()),
            ("PreToolUse", Some("Edit"))
        );

        let c = calls(
            Agent::Cursor,
            "afterFileEdit",
            &json!({ "conversation_id": "c1", "workspace_roots": ["/w"], "file_path": "/w/a.rs" }),
        );
        assert_eq!(c[0].0, RECORD_EDIT);
        assert_eq!(c[0].1["session_id"], "c1");
        assert_eq!(c[0].1["cwd"], "/w");
        assert!(
            calls(
                Agent::Cursor,
                "beforeSubmitPrompt",
                &json!({ "prompt": "p" })
            )
            .is_empty()
        );
    }

    #[test]
    fn hook_commands_run_under_powershell_on_windows() {
        // Seen with Codex CLI 0.166 on Windows: a quoted path never ran.
        let bare = "C:/Users/a/.cargo/bin/muistio.exe";
        let spaced = "C:/Program Files/It's/muistio.exe";
        for agent in [Agent::Codex, Agent::Gemini, Agent::Cursor, Agent::Claude] {
            assert_eq!(invocation(agent, bare, true), bare);
        }
        assert_eq!(
            invocation(Agent::Codex, spaced, true),
            "& 'C:/Program Files/It''s/muistio.exe'"
        );
        assert_eq!(
            invocation(Agent::Codex, spaced, false),
            format!("\"{spaced}\"")
        );
        assert_eq!(
            invocation(Agent::Claude, spaced, true),
            format!("\"{spaced}\"")
        );
        let cfg = config(Agent::Codex, bare).to_string();
        assert!(
            cfg.contains(&format!("{bare} hook Stop --agent codex")),
            "{cfg}"
        );
        assert!(!cfg.contains("\\\""), "no quoted path: {cfg}");
    }

    #[test]
    fn answers_come_back_in_each_agents_shape() {
        let a = json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "additionalContext": "one" } });
        let b = json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "additionalContext": "two" } });
        assert_eq!(
            render(Agent::Codex, "PreToolUse", &[a.clone(), b.clone()]).unwrap(),
            json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "additionalContext": "one\ntwo" } })
        );
        assert_eq!(
            render(Agent::Gemini, "AfterTool", std::slice::from_ref(&a)).unwrap()["hookSpecificOutput"]
                ["hookEventName"],
            "AfterTool"
        );
        assert_eq!(
            render(Agent::Cursor, "postToolUse", &[a]).unwrap(),
            json!({ "additional_context": "one" })
        );
        let stop = json!({ "systemMessage": "suggests" });
        assert_eq!(
            render(Agent::Gemini, "AfterAgent", std::slice::from_ref(&stop)).unwrap(),
            stop
        );
        assert_eq!(
            render(Agent::Cursor, "stop", &[stop]),
            None,
            "Cursor's stop has no message"
        );
        assert_eq!(render(Agent::Codex, "Stop", &[]), None);
    }

    /// Run `muistio hook <event> --agent <agent>` on `input`.
    fn hook(agent: Agent, event: &str, db: &std::path::Path, input: Value) -> Option<Value> {
        let mut out = Vec::new();
        let raw = input.to_string();
        let _ = crate::hook::main(event, agent, Some(db), &mut raw.as_bytes(), &mut out);
        (!out.is_empty()).then(|| serde_json::from_slice(&out).unwrap())
    }

    #[test]
    fn every_agent_gets_memories_in_its_own_shape_and_its_edits_logged() {
        use crate::gate::{self, Approval};
        use crate::model::{Kind, NewMemory};
        use crate::store::Store;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/billing.rs"), "fn invoice() {}\n").unwrap();
        let db = dir.path().join("m.db");
        let cwd = repo.to_string_lossy().to_string();
        {
            let store = Store::open(&db).unwrap();
            let new = NewMemory {
                kind: Kind::Rule,
                title: "Invoice rounding happens once, at the total".into(),
                body: "Round invoice totals once; never round each line.".into(),
                project: None,
                anchors: vec![crate::anchor::resolve("src/billing.rs", &repo).unwrap()],
                source_key: None,
                aliases: Vec::new(),
            };
            gate::write(&store, &new, Approval::Explicit).unwrap();
        }

        // Codex: a patch edits the anchored file and a new one.
        let patch = "*** Begin Patch\n*** Update File: src/billing.rs\n*** Add File: src/new.rs\n*** End Patch";
        let out = hook(
            Agent::Codex,
            "PreToolUse",
            &db,
            json!({
            "session_id": "codex-1", "cwd": cwd, "hook_event_name": "PreToolUse", "turn_id": "t",
            "tool_name": "apply_patch", "tool_input": { "command": patch } }),
        )
        .unwrap();
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert!(
            out["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .contains("Invoice rounding")
        );

        // Gemini: the prompt gets the memory, under Gemini's event name.
        let out = hook(
            Agent::Gemini,
            "BeforeAgent",
            &db,
            json!({
            "session_id": "gem-1", "cwd": cwd, "hook_event_name": "BeforeAgent",
            "prompt": "how do we round the invoice totals?" }),
        )
        .unwrap();
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], "BeforeAgent");
        assert!(
            out["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .contains("Invoice rounding")
        );

        // Cursor: an edit is logged and answered with nothing; a read after
        // the tool gets the memory as additional_context.
        let base = json!({ "conversation_id": "cur-1", "workspace_roots": [cwd] });
        let edit = with(
            base.as_object().unwrap(),
            json!({ "file_path": repo.join("src/other.rs").to_string_lossy() }),
        );
        assert_eq!(hook(Agent::Cursor, "afterFileEdit", &db, edit), None);
        let read = with(
            base.as_object().unwrap(),
            json!({
            "tool_name": "Read", "tool_input": { "file_path": repo.join("src/billing.rs").to_string_lossy() } }),
        );
        let out = hook(Agent::Cursor, "postToolUse", &db, read).unwrap();
        assert!(
            out["additional_context"]
                .as_str()
                .unwrap()
                .contains("Invoice rounding"),
            "{out}"
        );

        let store = Store::open(&db).unwrap();
        let logged = |s: &str| -> Vec<String> {
            crate::worklog::sessions(&store, None, 7.0, None, 10)
                .unwrap()
                .into_iter()
                .filter(|w| w.session_id == s)
                .flat_map(|w| w.files.into_iter().map(|(_, p)| p))
                .collect()
        };
        let mut codex = logged("codex-1");
        codex.sort();
        assert_eq!(codex, vec!["src/billing.rs", "src/new.rs"]);
        assert_eq!(
            logged("cur-1"),
            vec!["src/other.rs"],
            "a read is not an edit"
        );
    }

    #[test]
    fn only_panics_inside_a_hook_are_swallowed() {
        let dir = tempfile::tempdir().unwrap();
        let _ = crate::hook::main(
            "SessionStart",
            Agent::Codex,
            Some(&dir.path().join("m.db")),
            &mut "{}".as_bytes(),
            &mut Vec::new(),
        );
        // A panic outside a hook still unwinds as a panic, with the hook
        // flag off (the logger only writes while the flag is on).
        assert!(!crate::hook::in_hook());
        assert!(std::panic::catch_unwind(|| panic!("outside")).is_err());
    }
}
