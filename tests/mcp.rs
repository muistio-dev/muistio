//! Speaks JSON-RPC (MCP over stdio, newline-delimited) to `muistio mcp`.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use serde_json::{Value, json};

struct Client {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: i64,
}

impl Client {
    fn start(db: &std::path::Path, cwd: &std::path::Path) -> Self {
        let mut child = Command::new(assert_cmd::cargo::cargo_bin("muistio"))
            .arg("--db")
            .arg(db)
            .arg("mcp")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut client = Client {
            child,
            stdin,
            lines,
            next_id: 1,
        };
        let init = client.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "muistio-test", "version": "0"}
            }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "muistio", "{init}");
        assert!(
            init["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("remember")
        );
        // An agent with several memory tools uses the one that says when:
        // the instructions name the questions and say to start here.
        let said = init["result"]["instructions"].as_str().unwrap();
        assert!(
            said.contains("call Muistio's `search` tool first")
                && said.contains("not the whole store"),
            "{said}"
        );
        client.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        client
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(20))
                .expect("server answered in time");
            let msg: Value = serde_json::from_str(&line).expect("server writes JSON lines");
            if msg["id"] == id {
                return msg;
            }
        }
    }

    /// Call a tool; return (text, is_error).
    fn call(&mut self, name: &str, args: Value) -> (String, bool) {
        let resp = self.request("tools/call", json!({"name": name, "arguments": args}));
        let result = &resp["result"];
        assert!(result.is_object(), "{resp}");
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        (text, result["isError"].as_bool().unwrap_or(false))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_tools_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::write(project.join("rates.rs"), "pub const REDUCED: u32 = 1350;\n").unwrap();
    let db = dir.path().join("m.db");
    let mut c = Client::start(&db, &project);

    let tools = c.request("tools/list", json!({}));
    let mut names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "forget", "remember", "search", "show", "timeline", "verify", "worklog"
        ]
    );
    let remember_schema = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "remember")
        .unwrap()["inputSchema"]
        .clone();
    assert!(
        remember_schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("kind"))
    );

    let (text, err) = c.call(
        "remember",
        json!({"kind": "fact", "title": "Reduced VAT rate is 13.5", "anchors": ["rates.rs:1"]}),
    );
    assert!(!err, "{text}");
    assert!(text.contains("#1"), "{text}");

    let (text, err) = c.call("remember", json!({"kind": "lesson", "title": "x"}));
    assert!(err, "unknown kind is a tool error, not a crash: {text}");
    let (text, err) = c.call(
        "remember",
        json!({"kind": "fact", "title": "x", "anchors": ["missing.rs:1-2"]}),
    );
    assert!(err && text.contains("missing.rs"), "{text}");

    let (text, _) = c.call("search", json!({"query": "reduced vat"}));
    assert!(
        text.contains("[fact #1, ~8 tokens in full] Reduced VAT rate is 13.5\n"),
        "{text}"
    );
    let (text, err) = c.call(
        "remember",
        json!({"kind": "decision", "title": "Rates live in one file"}),
    );
    assert!(!err, "{text}");
    let (text, err) = c.call("timeline", json!({"id": 1}));
    assert!(!err, "{text}");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(
        lines[0].starts_with("> ") && lines[0].contains("[fact #1,"),
        "{text}"
    );
    assert!(lines[1].contains("[decision #2,"), "{text}");
    let (text, err) = c.call("timeline", json!({"id": 99}));
    assert!(err && text.contains("no memory #99"), "{text}");

    std::fs::write(project.join("rates.rs"), "pub const REDUCED: u32 = 1400;\n").unwrap();
    let (text, _) = c.call("verify", json!({}));
    assert!(text.contains("#1 is now SUSPECT"), "{text}");
    let (text, _) = c.call("search", json!({"query": "reduced vat"}));
    assert!(text.contains("SUSPECT"), "{text}");

    let (text, err) = c.call("show", json!({"id": 1}));
    assert!(!err && text.contains("anchor  : file_span"), "{text}");
    let (text, err) = c.call("show", json!({"id": 99}));
    assert!(err && text.contains("no memory #99"), "{text}");

    let (text, err) = c.call("forget", json!({"id": 1, "reason": "rate changed"}));
    assert!(!err, "{text}");
    let (text, _) = c.call("search", json!({"query": "reduced vat"}));
    assert_eq!(text, "No matching memories.");
    let (_, err) = c.call("forget", json!({"id": 1}));
    assert!(err, "retiring twice is an error");
}

#[test]
fn unknown_tool_is_an_error_response_not_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Client::start(&dir.path().join("m.db"), dir.path());
    let resp = c.request(
        "tools/call",
        json!({"name": "approve", "arguments": {"id": 1}}),
    );
    assert!(resp.get("error").is_some(), "{resp}");
    // Still alive.
    let tools = c.request("tools/list", json!({}));
    assert!(tools["result"]["tools"].is_array());
}
