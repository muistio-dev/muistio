//! `muistio install` and `muistio uninstall`: add (or remove) Muistio's
//! hooks and MCP server in an agent's own configuration files.
//!
//! The hook entries come from [`crate::agents::config`], the same source
//! `muistio hook-config` prints, so there is one definition of what Muistio
//! installs. Merging touches only entries whose command runs this program's
//! `hook` subcommand: every other setting, hook and server is kept as it
//! was, in its order. Running install twice changes nothing the second
//! time. Before a file is changed it is copied to `<file>.muistio-backup`,
//! and the new text is written to a temporary file and renamed over it.
//! The database is never touched.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::agents::Agent;

/// What `install` or `uninstall` did (or, with dry run, would do) to one file.
#[derive(Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: PathBuf,
    /// The file's new text, or `None` when it stays as it is.
    pub new_text: Option<String>,
}

/// Whether a hook command runs Muistio's `hook` subcommand: its program
/// (first word, quotes and PowerShell's `&` removed) is named `muistio` or
/// `muistio.exe`, and its next word is `hook`.
pub fn is_muistio_hook(command: &str) -> bool {
    hook_program(command).is_some()
}

/// The program a Muistio hook command runs (as written, unquoted), or
/// `None` when the command is not a Muistio hook.
pub fn hook_program(command: &str) -> Option<&str> {
    let rest = command.trim_start().trim_start_matches('&').trim_start();
    let (program, after) = if let Some(q) = rest.strip_prefix('"') {
        match q.split_once('"') {
            Some((p, a)) => (p, a),
            None => return None,
        }
    } else if let Some(q) = rest.strip_prefix('\'') {
        match q.split_once('\'') {
            Some((p, a)) => (p, a),
            None => return None,
        }
    } else {
        rest.split_once(char::is_whitespace).unwrap_or((rest, ""))
    };
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    ((name == "muistio" || name == "muistio.exe")
        && after.split_whitespace().next() == Some("hook"))
    .then_some(program)
}

/// The hook command of an entry: Claude Code, Codex and Gemini nest it in
/// `hooks[]`; Cursor puts it on the entry itself.
fn entry_is_ours(entry: &Value) -> bool {
    entry.get(KEEP).is_none()
        && entry
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(is_muistio_hook)
}

/// Marks the entry an install updates in place, so the removal of older
/// Muistio entries passes over it; removed before the file is written.
const KEEP: &str = "__muistio_keep";

/// In `list` (one event's entries), the first Muistio entry in a group
/// with the same matcher as `group` (Muistio's own), as (group, hook)
/// indexes; the hook index is `None` in Cursor's flat shape.
fn find_ours(list: &[Value], group: &Value) -> Option<(usize, Option<usize>)> {
    let matcher = group.get("matcher");
    list.iter().enumerate().find_map(|(gi, g)| {
        if g.get("matcher") != matcher {
            return None;
        }
        if entry_is_ours(g) {
            return Some((gi, None));
        }
        let hooks = g.get("hooks")?.as_array()?;
        hooks
            .iter()
            .position(entry_is_ours)
            .map(|hi| (gi, Some(hi)))
    })
}

/// Remove Muistio's hook entries from one event's list. Groups left with no
/// hooks are dropped. Returns whether anything was removed.
fn remove_from_event(list: &mut Vec<Value>) -> bool {
    let before = serde_json::to_string(list).unwrap_or_default();
    list.retain_mut(|group| {
        if entry_is_ours(group) {
            return false; // Cursor shape: the entry is the hook
        }
        if let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) {
            let had = hooks.len();
            hooks.retain(|h| !entry_is_ours(h));
            return !(had > 0 && hooks.is_empty());
        }
        true
    });
    serde_json::to_string(list).unwrap_or_default() != before
}

/// Remove every Muistio hook from `settings` (events left empty are
/// dropped, and `hooks` itself when nothing remains in it).
pub fn remove_hooks(settings: &mut Value) {
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    let events: Vec<String> = hooks.keys().cloned().collect();
    for event in events {
        if let Some(list) = hooks.get_mut(&event).and_then(Value::as_array_mut)
            && remove_from_event(list)
            && list.is_empty()
        {
            hooks.remove(&event);
        }
    }
    if hooks.is_empty()
        && let Some(obj) = settings.as_object_mut()
    {
        obj.remove("hooks");
    }
}

/// Put Muistio's hooks (`ours`, as [`crate::agents::config`] gives them)
/// into `settings`, replacing any Muistio hooks already there.
pub fn merge_hooks(settings: &mut Value, ours: &Value) -> Result<()> {
    if !settings.is_object() {
        bail!("the settings file does not hold a JSON object");
    }
    let ours_hooks = ours["hooks"].as_object().cloned().unwrap_or_default();
    // An entry already there is updated where it is, so the owner's order
    // of hooks survives a reinstall or an upgrade.
    if let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) {
        for (event, groups) in &ours_hooks {
            let (Some(list), Some(group)) = (
                hooks.get_mut(event).and_then(Value::as_array_mut),
                groups.get(0),
            ) else {
                continue;
            };
            let Some((gi, hi)) = find_ours(list, group) else {
                continue;
            };
            let mut entry = match hi {
                Some(_) => group["hooks"][0].clone(),
                None => group.clone(),
            };
            entry[KEEP] = Value::Bool(true);
            match hi {
                Some(hi) => list[gi]["hooks"][hi] = entry,
                None => list[gi] = entry,
            }
        }
    }
    remove_hooks(settings);
    let obj = settings.as_object_mut().expect("checked above");
    if let Some(version) = ours.get("version") {
        obj.entry("version").or_insert_with(|| version.clone());
    }
    let hooks = obj
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("\"hooks\" in the settings file is not an object")?;
    for (event, groups) in &ours_hooks {
        let list = hooks
            .entry(event.clone())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .with_context(|| format!("\"hooks.{event}\" in the settings file is not a list"))?;
        let mut kept = false;
        for g in list.iter_mut() {
            if let Some(o) = g.as_object_mut()
                && o.remove(KEEP).is_some()
            {
                kept = true;
            }
            for e in g
                .get_mut("hooks")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if let Some(o) = e.as_object_mut()
                    && o.remove(KEEP).is_some()
                {
                    kept = true;
                }
            }
        }
        if !kept {
            list.extend(groups.as_array().into_iter().flatten().cloned());
        }
    }
    Ok(())
}

/// The MCP server entry for files that list servers under `mcpServers`.
fn mcp_entry(agent: Agent, exe: &str) -> Value {
    match agent {
        Agent::Cursor => json!({ "type": "stdio", "command": exe, "args": ["mcp"] }),
        _ => json!({ "command": exe, "args": ["mcp"] }),
    }
}

fn set_mcp(settings: &mut Value, entry: Option<Value>) -> Result<()> {
    let obj = settings
        .as_object_mut()
        .context("the settings file does not hold a JSON object")?;
    match entry {
        Some(e) => {
            obj.entry("mcpServers")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .context("\"mcpServers\" is not an object")?
                .insert("muistio".into(), e);
        }
        None => {
            if let Some(servers) = obj.get_mut("mcpServers").and_then(Value::as_object_mut) {
                servers.remove("muistio");
                if servers.is_empty() {
                    obj.remove("mcpServers");
                }
            }
        }
    }
    Ok(())
}

/// The file an agent reads its hooks from, under `home`.
pub fn hooks_file(agent: Agent, home: &Path) -> PathBuf {
    match agent {
        Agent::Claude => home.join(".claude").join("settings.json"),
        Agent::Codex => home.join(".codex").join("hooks.json"),
        Agent::Gemini => home.join(".gemini").join("settings.json"),
        Agent::Cursor => home.join(".cursor").join("hooks.json"),
    }
}

/// The file an agent reads MCP servers from when Muistio writes it itself
/// (Gemini, Cursor). Claude Code and Codex are told through their CLIs.
pub fn mcp_file(agent: Agent, home: &Path) -> Option<PathBuf> {
    match agent {
        Agent::Gemini => Some(home.join(".gemini").join("settings.json")),
        Agent::Cursor => Some(home.join(".cursor").join("mcp.json")),
        Agent::Claude | Agent::Codex => None,
    }
}

fn read_json(path: &Path) -> Result<(Option<String>, Value)> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok((Some(text), json!({}))),
        Ok(text) => {
            let v: Value = serde_json::from_str(&text).with_context(|| {
                format!(
                    "{} is not valid JSON; fix it by hand, nothing was changed",
                    path.display()
                )
            })?;
            Ok((Some(text), v))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((None, json!({}))),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Apply `edit` to the JSON file at `path` and report the new text when it
/// differs (the file is not written here).
fn plan_edit(path: &Path, edit: impl FnOnce(&mut Value) -> Result<()>) -> Result<FileChange> {
    let (old, mut value) = read_json(path)?;
    let before = value.clone();
    edit(&mut value)?;
    let changed = value != before || (old.is_none() && value != json!({}));
    let new_text = changed
        .then(|| serde_json::to_string_pretty(&value).map(|t| format!("{t}\n")))
        .transpose()?;
    // A file that did not exist and would stay empty is not created.
    let new_text = new_text.filter(|_| old.is_some() || value != json!({}));
    Ok(FileChange {
        path: path.to_path_buf(),
        new_text,
    })
}

/// Write one planned change: back up the old file, write a temporary file
/// next to it, rename it into place.
pub fn write_change(change: &FileChange) -> Result<()> {
    let Some(text) = &change.new_text else {
        return Ok(());
    };
    let path = &change.path;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    if path.exists() {
        let backup = backup_path(path);
        std::fs::copy(path, &backup).with_context(|| {
            format!("cannot back up {} to {}", path.display(), backup.display())
        })?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".muistio-tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

/// Where [`write_change`] keeps the previous version of `path`.
pub fn backup_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(".muistio-backup");
    PathBuf::from(p)
}

/// The file changes `install` makes for `agent` (hooks, and the MCP server
/// for agents configured through a file), with `exe` this program's path.
pub fn plan_install(agent: Agent, home: &Path, exe: &str, mcp: bool) -> Result<Vec<FileChange>> {
    let ours = crate::agents::config(agent, exe);
    let hooks_path = hooks_file(agent, home);
    let mcp_path = mcp.then(|| mcp_file(agent, home)).flatten();
    if mcp_path.as_deref() == Some(hooks_path.as_path()) {
        let entry = mcp_entry(agent, exe);
        return Ok(vec![plan_edit(&hooks_path, |v| {
            merge_hooks(v, &ours)?;
            set_mcp(v, Some(entry))
        })?]);
    }
    let mut changes = vec![plan_edit(&hooks_path, |v| merge_hooks(v, &ours))?];
    if let Some(path) = mcp_path {
        let entry = mcp_entry(agent, exe);
        changes.push(plan_edit(&path, |v| set_mcp(v, Some(entry)))?);
    }
    Ok(changes)
}

/// The file changes `uninstall` makes for `agent`.
pub fn plan_uninstall(agent: Agent, home: &Path, mcp: bool) -> Result<Vec<FileChange>> {
    let hooks_path = hooks_file(agent, home);
    let mcp_path = mcp.then(|| mcp_file(agent, home)).flatten();
    if !hooks_path.exists() && mcp_path.as_ref().is_none_or(|p| !p.exists()) {
        return Ok(Vec::new());
    }
    if mcp_path.as_deref() == Some(hooks_path.as_path()) {
        return Ok(vec![plan_edit(&hooks_path, |v| {
            remove_hooks(v);
            set_mcp(v, None)
        })?]);
    }
    let mut changes = Vec::new();
    if hooks_path.exists() {
        changes.push(plan_edit(&hooks_path, |v| {
            remove_hooks(v);
            Ok(())
        })?);
    }
    if let Some(path) = mcp_path.filter(|p| p.exists()) {
        changes.push(plan_edit(&path, |v| set_mcp(v, None))?);
    }
    Ok(changes)
}

/// The command line that registers (or removes) the MCP server for agents
/// that manage servers through their own CLI.
pub fn mcp_cli(agent: Agent, exe: &str, add: bool) -> Option<Vec<String>> {
    let owned = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    match (agent, add) {
        (Agent::Claude, true) => Some(owned(&[
            "claude", "mcp", "add", "--scope", "user", "muistio", "--", exe, "mcp",
        ])),
        (Agent::Claude, false) => Some(owned(&[
            "claude", "mcp", "remove", "--scope", "user", "muistio",
        ])),
        (Agent::Codex, true) => Some(owned(&["codex", "mcp", "add", "muistio", "--", exe, "mcp"])),
        (Agent::Codex, false) => Some(owned(&["codex", "mcp", "remove", "muistio"])),
        _ => None,
    }
}

/// Whether Muistio's hooks for `agent` are in its hooks file, and which
/// program they run: for `muistio doctor`.
pub fn installed_hooks(agent: Agent, home: &Path) -> Result<Vec<String>> {
    let (_, v) = read_json(&hooks_file(agent, home))?;
    let mut commands = Vec::new();
    for list in v["hooks"].as_object().into_iter().flatten().map(|(_, l)| l) {
        for group in list.as_array().into_iter().flatten() {
            if entry_is_ours(group) {
                commands.push(group["command"].as_str().unwrap_or_default().to_string());
            }
            for h in group["hooks"].as_array().into_iter().flatten() {
                if entry_is_ours(h) {
                    commands.push(h["command"].as_str().unwrap_or_default().to_string());
                }
            }
        }
    }
    Ok(commands)
}

/// One agent's setup, as `muistio doctor` reports it.
#[derive(Debug, PartialEq, Eq)]
pub struct Setup {
    pub agent: Agent,
    /// Events Muistio installs that have a Muistio hook.
    pub events_found: Vec<String>,
    /// Events Muistio installs that have none.
    pub events_missing: Vec<String>,
    /// Each distinct program the hooks run.
    pub programs: Vec<String>,
    /// Programs given as a path that does not exist.
    pub missing_programs: Vec<String>,
    /// `Some(true)` registered, `Some(false)` not, `None` unknown.
    pub mcp: Option<bool>,
}

impl Setup {
    /// Every problem, in words; empty when the setup is sound for `exe`.
    pub fn problems(&self, exe: &str) -> Vec<String> {
        let mut p = Vec::new();
        if !self.events_missing.is_empty() {
            p.push(format!(
                "no hook for {} (run `muistio install --agent {}`)",
                self.events_missing.join(", "),
                self.agent
            ));
        }
        for m in &self.missing_programs {
            p.push(format!(
                "hooks run {m}, which does not exist (run `muistio install --agent {}`)",
                self.agent
            ));
        }
        let norm = |s: &str| s.replace('\\', "/").to_ascii_lowercase();
        for o in self
            .programs
            .iter()
            .filter(|pr| pr.contains(['/', '\\']) && norm(pr) != norm(exe))
            .filter(|pr| !self.missing_programs.contains(pr))
        {
            p.push(format!("hooks run {o}, not this program ({exe})"));
        }
        if self.mcp == Some(false) {
            p.push(format!(
                "MCP server not registered (run `muistio install --agent {}`)",
                self.agent
            ));
        }
        p
    }
}

/// Whether the MCP server is registered for `agent`: read from the file
/// the agent keeps it in (Claude Code: `~/.claude.json`, user scope;
/// Codex: `~/.codex/config.toml`).
fn mcp_registered(agent: Agent, home: &Path) -> Option<bool> {
    let read = |path: &Path| -> Option<Value> {
        // A missing file says nothing: the server may be registered
        // another way (a project's .mcp.json, a plugin).
        path.exists()
            .then(|| read_json(path).ok().map(|(_, v)| v))
            .flatten()
    };
    match agent {
        Agent::Claude => {
            let v = read(&home.join(".claude.json"))?;
            Some(v["mcpServers"].get("muistio").is_some())
        }
        Agent::Codex => {
            let text = std::fs::read_to_string(home.join(".codex").join("config.toml")).ok()?;
            Some(text.lines().any(|l| {
                let l = l.trim();
                l == "[mcp_servers.muistio]" || l == "[mcp_servers.\"muistio\"]"
            }))
        }
        Agent::Gemini | Agent::Cursor => {
            let v = read(&mcp_file(agent, home)?)?;
            Some(v["mcpServers"].get("muistio").is_some())
        }
    }
}

/// The setup of every agent that has Muistio hooks, and of Claude Code
/// always (the default agent), for `muistio doctor`.
pub fn setups(home: &Path) -> Vec<Setup> {
    [Agent::Claude, Agent::Codex, Agent::Gemini, Agent::Cursor]
        .into_iter()
        .filter_map(|agent| {
            let commands = installed_hooks(agent, home).unwrap_or_default();
            if commands.is_empty() && agent != Agent::Claude {
                return None;
            }
            let expected: Vec<String> = crate::agents::config(agent, "muistio")["hooks"]
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            let (_, settings) = read_json(&hooks_file(agent, home)).unwrap_or((None, json!({})));
            let has = |event: &str| {
                settings["hooks"][event]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|g| {
                        entry_is_ours(g)
                            || g["hooks"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .any(entry_is_ours)
                    })
            };
            let (events_found, events_missing) = expected.into_iter().partition(|e| has(e));
            let mut programs: Vec<String> = commands
                .iter()
                .filter_map(|c| hook_program(c).map(str::to_string))
                .collect();
            programs.sort();
            programs.dedup();
            let missing_programs = programs
                .iter()
                .filter(|p| p.contains(['/', '\\']) && !Path::new(p.as_str()).exists())
                .cloned()
                .collect();
            Some(Setup {
                agent,
                events_found,
                events_missing,
                programs,
                missing_programs,
                mcp: mcp_registered(agent, home),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = "/opt/bin/muistio";

    #[test]
    fn recognises_muistio_hook_commands_only() {
        for yes in [
            "muistio hook Stop",
            "/home/a/.cargo/bin/muistio hook SessionStart",
            "C:/Users/a/.cargo/bin/muistio.exe hook PreToolUse",
            "\"C:/Program Files/muistio/muistio.exe\" hook Stop",
            "& 'C:/Program Files/muistio/muistio.exe' hook Stop --agent codex",
            "MUISTIO.EXE hook Stop",
        ] {
            assert!(is_muistio_hook(yes), "{yes}");
        }
        for no in [
            "muistio import ~/notes --quiet",
            "muistio statusline",
            "other-tool hook Stop",
            "npx muistio-like hook Stop",
            "echo muistio hook Stop",
            "",
        ] {
            assert!(!is_muistio_hook(no), "{no}");
        }
    }

    #[test]
    fn install_keeps_everything_else_and_is_idempotent() {
        let home = tempfile::tempdir().unwrap();
        let path = hooks_file(Agent::Claude, home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{
  "theme": "dark",
  "hooks": {
    "SessionStart": [
      { "hooks": [
        { "type": "command", "command": "/old/muistio hook SessionStart" },
        { "type": "command", "command": "muistio import /notes --quiet" }
      ] }
    ],
    "Stop": [ { "hooks": [ { "type": "command", "command": "notify-send done" } ] } ]
  },
  "model": "x"
}
"#;
        std::fs::write(&path, original).unwrap();
        let changes = plan_install(Agent::Claude, home.path(), EXE, true).unwrap();
        assert_eq!(changes.len(), 1, "Claude's MCP goes through its CLI");
        write_change(&changes[0]).unwrap();
        assert_eq!(
            std::fs::read_to_string(backup_path(&path)).unwrap(),
            original
        );

        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["theme", "hooks", "model"], "order kept");
        let all = installed_hooks(Agent::Claude, home.path()).unwrap();
        assert_eq!(all.len(), 4, "{all:?}");
        assert!(
            all.iter().all(|c| c.starts_with(EXE)),
            "old path replaced: {all:?}"
        );
        let text = v.to_string();
        assert!(text.contains("muistio import /notes --quiet"), "{text}");
        assert!(text.contains("notify-send done"), "{text}");

        let starts: Vec<&str> = v["hooks"]["SessionStart"][0]["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["command"].as_str().unwrap())
            .collect();
        assert_eq!(
            starts,
            [
                format!("{EXE} hook SessionStart").as_str(),
                "muistio import /notes --quiet"
            ],
            "updated where it was"
        );
        assert!(!text.contains(KEEP), "{text}");

        let again = plan_install(Agent::Claude, home.path(), EXE, true).unwrap();
        assert_eq!(again[0].new_text, None, "a second install changes nothing");
    }

    #[test]
    fn uninstall_removes_only_muistio_and_restores_the_rest() {
        let home = tempfile::tempdir().unwrap();
        let path = hooks_file(Agent::Claude, home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"notify-send done"}]}]}}"#,
        )
        .unwrap();
        for c in plan_install(Agent::Claude, home.path(), EXE, true).unwrap() {
            write_change(&c).unwrap();
        }
        for c in plan_uninstall(Agent::Claude, home.path(), true).unwrap() {
            write_change(&c).unwrap();
        }
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v,
            json!({"hooks":{"Stop":[{"hooks":[{"type":"command","command":"notify-send done"}]}]}})
        );
    }

    #[test]
    fn install_creates_missing_files_and_cursor_mcp() {
        let home = tempfile::tempdir().unwrap();
        for c in plan_install(Agent::Cursor, home.path(), EXE, true).unwrap() {
            write_change(&c).unwrap();
        }
        let hooks: Value = serde_json::from_str(
            &std::fs::read_to_string(hooks_file(Agent::Cursor, home.path())).unwrap(),
        )
        .unwrap();
        assert_eq!(hooks["version"], 1);
        assert_eq!(
            installed_hooks(Agent::Cursor, home.path()).unwrap().len(),
            4
        );
        let mcp: Value = serde_json::from_str(
            &std::fs::read_to_string(home.path().join(".cursor").join("mcp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(mcp["mcpServers"]["muistio"]["command"], EXE);

        for c in plan_uninstall(Agent::Cursor, home.path(), true).unwrap() {
            write_change(&c).unwrap();
        }
        assert!(
            installed_hooks(Agent::Cursor, home.path())
                .unwrap()
                .is_empty()
        );
        let mcp: Value = serde_json::from_str(
            &std::fs::read_to_string(home.path().join(".cursor").join("mcp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(mcp, json!({}));
    }

    #[test]
    fn gemini_hooks_and_server_share_one_file() {
        let home = tempfile::tempdir().unwrap();
        let changes = plan_install(Agent::Gemini, home.path(), EXE, true).unwrap();
        assert_eq!(changes.len(), 1);
        write_change(&changes[0]).unwrap();
        let v: Value = serde_json::from_str(
            &std::fs::read_to_string(hooks_file(Agent::Gemini, home.path())).unwrap(),
        )
        .unwrap();
        assert_eq!(v["mcpServers"]["muistio"]["args"], json!(["mcp"]));
        assert_eq!(
            installed_hooks(Agent::Gemini, home.path()).unwrap().len(),
            4
        );
    }

    #[test]
    fn invalid_json_is_refused_and_left_alone() {
        let home = tempfile::tempdir().unwrap();
        let path = hooks_file(Agent::Claude, home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        let err = plan_install(Agent::Claude, home.path(), EXE, true).unwrap_err();
        assert!(format!("{err:#}").contains("not valid JSON"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn setup_reports_what_is_missing_or_stale() {
        let home = tempfile::tempdir().unwrap();
        let s = &setups(home.path())[0];
        assert_eq!(s.agent, Agent::Claude);
        assert_eq!(s.events_found.len(), 0);
        assert_eq!(s.mcp, None, "no ~/.claude.json: unknown");
        assert!(!s.problems(EXE).is_empty());

        // Installed with this program, MCP registered: sound.
        let exe = home.path().join("muistio.exe");
        std::fs::write(&exe, "").unwrap();
        let exe = exe.to_string_lossy().replace('\\', "/");
        for c in plan_install(Agent::Claude, home.path(), &exe, true).unwrap() {
            write_change(&c).unwrap();
        }
        std::fs::write(
            home.path().join(".claude.json"),
            r#"{"mcpServers":{"muistio":{"command":"x","args":["mcp"]}}}"#,
        )
        .unwrap();
        let all = setups(home.path());
        assert_eq!(all.len(), 1, "agents without hooks are left out");
        assert_eq!(all[0].events_found.len(), 4);
        assert_eq!(all[0].problems(&exe), Vec::<String>::new());

        // Run from somewhere else: the hooks point at another program.
        assert_eq!(all[0].problems("/other/muistio").len(), 1);

        // The program is gone.
        std::fs::remove_file(&exe).unwrap();
        let p = setups(home.path())[0].problems(&exe);
        assert!(p.iter().any(|m| m.contains("does not exist")), "{p:?}");
    }

    #[test]
    fn uninstall_with_nothing_installed_changes_nothing() {
        let home = tempfile::tempdir().unwrap();
        assert!(
            plan_uninstall(Agent::Claude, home.path(), true)
                .unwrap()
                .is_empty()
        );
    }
}
