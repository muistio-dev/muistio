//! Hook latency with a 1 000-memory database, measured as Claude Code sees
//! it: wall time of spawning `muistio hook <Event>` until it exits.
//!
//! Ignored by default (it is a measurement, not a check). Run it on a release
//! build:
//!
//! ```sh
//! cargo test --release --test latency -- --ignored --nocapture
//! ```

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use muistio::anchor::resolve;
use muistio::gate::{Approval, write};
use muistio::model::{Kind, NewMemory};
use muistio::paths::detect_project;
use muistio::store::Store;

const MEMORIES: usize = 1_000;
const RUNS: usize = 60;

const WORDS: &[&str] = &[
    "invoice",
    "receipt",
    "vat",
    "deploy",
    "beta",
    "prod",
    "migration",
    "schema",
    "printer",
    "kitchen",
    "payment",
    "terminal",
    "refund",
    "session",
    "cache",
    "export",
    "import",
    "anchor",
    "budget",
    "token",
    "hook",
    "rule",
    "decision",
    "nginx",
    "postgres",
    "sqlite",
    "backup",
    "release",
    "android",
    "ios",
    "locale",
    "finnish",
    "turkish",
    "currency",
    "date",
    "format",
    "audit",
    "ledger",
    "stock",
    "supplier",
    "warehouse",
    "menu",
    "table",
    "order",
    "kiosk",
    "worker",
    "queue",
    "redis",
    "search",
    "index",
];

fn text(seed: usize, len: usize) -> String {
    (0..len)
        .map(|i| WORDS[(seed * 31 + i * 17 + i * i) % WORDS.len()])
        .collect::<Vec<_>>()
        .join(" ")
}

fn populate(db: &Path, project_dir: &Path) {
    let store = Store::open(db).unwrap();
    let project = detect_project(project_dir);
    let kinds = [Kind::Rule, Kind::Decision, Kind::Fact, Kind::Event];
    for i in 0..MEMORIES {
        let mut anchors = Vec::new();
        if i % 10 == 0 {
            let file = project_dir.join(format!("src_{i}.rs"));
            std::fs::write(
                &file,
                format!("{}\n{}\n{}\n", text(i, 8), text(i + 1, 8), text(i + 2, 8)),
            )
            .unwrap();
            anchors.push(resolve(&format!("src_{i}.rs:1-2"), project_dir).unwrap());
        }
        let new = NewMemory {
            kind: kinds[i % 4],
            title: text(i, 8),
            body: text(i + 7, 120),
            project: (i % 3 != 0).then(|| project.clone()),
            anchors,
            source_key: None,
            aliases: Vec::new(),
        };
        write(&store, &new, Approval::Explicit).unwrap();
    }
}

fn run(bin: &Path, db: &Path, args: &[&str], stdin: &str) -> (Duration, usize) {
    let start = Instant::now();
    let mut child = Command::new(bin)
        .arg("--db")
        .arg(db)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let elapsed = start.elapsed();
    assert!(out.status.success());
    (elapsed, out.stdout.len())
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx]
}

fn measure(label: &str, bin: &Path, db: &Path, args: &[&str], stdin: &str) -> Duration {
    // Warm-up: first spawn pays for disk cache and AV scanning.
    run(bin, db, args, &stdin.replace("{SID}", "warmup"));
    let mut times = Vec::with_capacity(RUNS);
    let mut bytes = 0;
    for n in 0..RUNS {
        // A fresh session id per run, so prompt-time dedupe never short-cuts.
        let (t, b) = run(bin, db, args, &stdin.replace("{SID}", &format!("s{n}")));
        times.push(t);
        bytes = b;
    }
    times.sort();
    let p95 = percentile(&times, 0.95);
    println!(
        "{label:<34} p50 {:>6.1} ms   p95 {:>6.1} ms   max {:>6.1} ms   stdout {bytes} B",
        percentile(&times, 0.5).as_secs_f64() * 1e3,
        p95.as_secs_f64() * 1e3,
        times.last().unwrap().as_secs_f64() * 1e3,
    );
    p95
}

#[test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
fn hook_latency_with_1000_memories() {
    let dir = tempfile::tempdir().unwrap();
    // MUISTIO_LATENCY_KEEP=1 keeps the database and project for profiling.
    let dir_path = if std::env::var_os("MUISTIO_LATENCY_KEEP").is_some() {
        let kept = dir.path().to_path_buf();
        std::mem::forget(dir);
        eprintln!("keeping {}", kept.display());
        kept
    } else {
        dir.path().to_path_buf()
    };
    let dir = DirPath(dir_path);
    let project_dir = dir.path().join("proj");
    std::fs::create_dir_all(project_dir.join(".git")).unwrap();
    let db = dir.path().join("m.db");
    populate(&db, &project_dir);

    let bin = assert_cmd::cargo::cargo_bin("muistio");
    let cwd = project_dir.to_string_lossy();
    let session = serde_json::json!({
        "session_id": "{SID}", "cwd": cwd, "hook_event_name": "SessionStart", "source": "startup"
    })
    .to_string();
    let prompt = serde_json::json!({
        "session_id": "{SID}", "cwd": cwd, "hook_event_name": "UserPromptSubmit",
        "prompt": "why does the invoice export fail after the postgres migration on beta?"
    })
    .to_string();
    let tool = serde_json::json!({
        "session_id": "{SID}", "cwd": cwd, "hook_event_name": "PreToolUse",
        "tool_name": "Edit", "tool_input": {"file_path": project_dir.join("src_10.rs")}
    })
    .to_string();

    println!(
        "{MEMORIES} memories, {RUNS} runs each, {}",
        std::env::consts::OS
    );
    measure("baseline: muistio --version", &bin, &db, &["--version"], "");
    let p95 = measure(
        "hook SessionStart",
        &bin,
        &db,
        &["hook", "SessionStart"],
        &session,
    );
    measure(
        "hook UserPromptSubmit",
        &bin,
        &db,
        &["hook", "UserPromptSubmit"],
        &prompt,
    );
    measure(
        "hook PreToolUse (anchored file)",
        &bin,
        &db,
        &["hook", "PreToolUse"],
        &tool,
    );
    measure(
        "hook Stop (no lesson)",
        &bin,
        &db,
        &["hook", "Stop"],
        r#"{"session_id":"{SID}","last_assistant_message":"done"}"#,
    );
    assert!(p95 < Duration::from_secs(2), "sanity bound only");
}

/// A directory path with the `path()` accessor `tempfile::TempDir` has.
struct DirPath(std::path::PathBuf);

impl DirPath {
    fn path(&self) -> &Path {
        &self.0
    }
}
