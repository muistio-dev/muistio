//! `muistio hook <Event>` as Claude Code runs it: JSON on stdin, JSON (or
//! nothing) on stdout, always exit 0.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::{Value, json};

struct Env {
    dir: tempfile::TempDir,
    db: PathBuf,
    log: PathBuf,
    project: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        Env {
            db: dir.path().join("m.db"),
            log: dir.path().join("muistio.log"),
            project,
            dir,
        }
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::cargo_bin("muistio").unwrap();
        cmd.arg("--db").arg(&self.db);
        cmd.env("MUISTIO_LOG", &self.log);
        // A debug build on a loaded machine can pass the default limit; the
        // tests of the limit set their own.
        cmd.env("MUISTIO_HOOK_LIMIT_MS", "120000");
        // Nor is a slow run an error: tests that read the log expect it empty.
        cmd.env("MUISTIO_HOOK_SLOW_MS", "0");
        cmd.current_dir(&self.project);
        // A test store never starts a panel unless the test asks.
        cmd.env_remove("MUISTIO_PANEL");
        cmd.env_remove("MUISTIO_PANEL_PORT");
        for v in ["SESSIONSTART", "USERPROMPTSUBMIT", "PRETOOLUSE"] {
            cmd.env_remove(format!("MUISTIO_BUDGET_{v}"));
            cmd.env_remove(format!("MUISTIO_THRESHOLD_{v}"));
        }
        cmd
    }

    fn remember(&self, args: &[&str]) -> i64 {
        let out = self.cmd().arg("remember").args(args).assert().success();
        let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
        text.trim()
            .strip_prefix("remembered #")
            .unwrap()
            .parse()
            .unwrap()
    }

    /// Run a hook; assert exit 0; return stdout.
    fn hook_raw(&self, event: &str, stdin: &str) -> String {
        let out = self
            .cmd()
            .args(["hook", event])
            .write_stdin(stdin.to_string())
            .assert()
            .code(0);
        String::from_utf8(out.get_output().stdout.clone()).unwrap()
    }

    fn hook(&self, event: &str, input: Value) -> Option<Value> {
        let out = self.hook_raw(event, &input.to_string());
        (!out.trim().is_empty()).then(|| serde_json::from_str(&out).expect("stdout is JSON"))
    }

    fn input(&self, event: &str, session: &str, extra: Value) -> Value {
        let mut v = json!({
            "session_id": session,
            "transcript_path": "/tmp/t.jsonl",
            "cwd": self.project.to_string_lossy(),
            "permission_mode": "default",
            "hook_event_name": event,
        });
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

fn context_of(out: &Value, event: &str) -> String {
    assert_eq!(out["hookSpecificOutput"]["hookEventName"], event, "{out}");
    out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn session_start_is_silent_on_an_empty_database() {
    let env = Env::new();
    let input = env.input("SessionStart", "s", json!({"source": "startup"}));
    assert_eq!(env.hook("SessionStart", input), None);
    assert_eq!(env.log_text(), "", "no error was logged");
}

#[test]
fn session_start_injects_project_and_global_rules() {
    let env = Env::new();
    let id = env.remember(&["-k", "rule", "-t", "Deploy to beta before prod"]);
    let global = env.remember(&["-k", "rule", "-t", "Dates are dd.MM.yyyy", "--global"]);
    let input = env.input(
        "SessionStart",
        "s",
        json!({"source": "startup", "model": "x"}),
    );
    let out = env.hook("SessionStart", input).expect("context");
    let ctx = context_of(&out, "SessionStart");
    assert!(
        ctx.contains(&format!("[rule #{id}] Deploy to beta before prod")),
        "{ctx}"
    );
    assert!(ctx.contains(&format!("#{global}]")), "{ctx}");
}

#[test]
fn prompt_injects_only_what_is_relevant() {
    let env = Env::new();
    for i in 0..10 {
        env.remember(&["-k", "fact", "-t", &format!("kitchen printer note {i}")]);
    }
    let id = env.remember(&[
        "-k",
        "rule",
        "-t",
        "Invoice numbers are never reused",
        "-b",
        "Finnish invoice series must be continuous.",
    ]);
    let irrelevant = env.input(
        "UserPromptSubmit",
        "s",
        json!({"prompt": "rename the logo file"}),
    );
    assert_eq!(env.hook("UserPromptSubmit", irrelevant), None);

    let relevant = env.input(
        "UserPromptSubmit",
        "s",
        json!({"prompt": "Can an invoice number be reused after a credit note?"}),
    );
    let out = env
        .hook("UserPromptSubmit", relevant.clone())
        .expect("context");
    let ctx = context_of(&out, "UserPromptSubmit");
    assert!(ctx.contains(&format!("#{id}]")), "{ctx}");
    assert!(!ctx.contains("kitchen"), "{ctx}");
    // Same session, same memory: not injected twice.
    assert_eq!(env.hook("UserPromptSubmit", relevant), None);
}

#[test]
fn pre_tool_use_speaks_only_about_anchored_files() {
    let env = Env::new();
    let file = env.project.join("rates.rs");
    std::fs::write(&file, "pub const REDUCED: u32 = 1350;\n").unwrap();
    let id = env.remember(&[
        "-k",
        "fact",
        "-t",
        "Reduced VAT is 13.5",
        "-a",
        "rates.rs:1",
    ]);

    let bash = env.input(
        "PreToolUse",
        "s",
        json!({"tool_name": "Bash", "tool_input": {"command": "cat rates.rs"}, "tool_use_id": "t1"}),
    );
    assert_eq!(env.hook("PreToolUse", bash), None);

    let other = env.input(
        "PreToolUse",
        "s",
        json!({"tool_name": "Read", "tool_input": {"file_path": env.project.join("main.rs")}}),
    );
    assert_eq!(env.hook("PreToolUse", other), None);

    std::fs::write(&file, "pub const REDUCED: u32 = 1400;\n").unwrap();
    let edit = env.input(
        "PreToolUse",
        "s",
        json!({"tool_name": "Edit", "tool_input": {"file_path": file, "old_string": "a", "new_string": "b"}}),
    );
    let out = env.hook("PreToolUse", edit).expect("context");
    let ctx = context_of(&out, "PreToolUse");
    assert!(ctx.contains(&format!("fact #{id}, SUSPECT")), "{ctx}");
    assert!(
        out.get("hookSpecificOutput")
            .unwrap()
            .get("permissionDecision")
            .is_none()
    );
}

#[test]
fn stop_suggests_lessons_and_only_approval_writes_them() {
    let env = Env::new();
    let msg = "Fixed it.\n\nLesson: run `prisma generate` after changing an enum.\n";
    let input = env.input(
        "Stop",
        "s",
        json!({"stop_hook_active": false, "last_assistant_message": msg}),
    );
    let out = env
        .hook("Stop", input.clone())
        .expect("a suggestion message");
    assert!(out.get("decision").is_none(), "never blocks stopping");
    let message = out["systemMessage"].as_str().unwrap();
    assert!(message.contains("muistio approve 1"), "{message}");

    // Nothing was written yet.
    let doctor = env.cmd().arg("doctor").assert().success();
    let text = String::from_utf8(doctor.get_output().stdout.clone()).unwrap();
    assert!(text.contains("memories : 0"), "{text}");
    // The same lesson is not suggested twice.
    assert_eq!(env.hook("Stop", input), None);

    let pending = env.cmd().arg("suggestions").assert().success();
    let text = String::from_utf8(pending.get_output().stdout.clone()).unwrap();
    assert!(text.contains("prisma generate"), "{text}");

    env.cmd().args(["approve", "1"]).assert().success();
    let shown = env.cmd().args(["show", "1"]).assert().success();
    let text = String::from_utf8(shown.get_output().stdout.clone()).unwrap();
    assert!(text.contains("origin  : approved_suggestion"), "{text}");
    env.cmd().args(["approve", "1"]).assert().failure();
}

#[test]
fn stop_does_nothing_when_already_continuing() {
    let env = Env::new();
    let input = env.input(
        "Stop",
        "s",
        json!({"stop_hook_active": true, "last_assistant_message": "Lesson: something long enough"}),
    );
    assert_eq!(env.hook("Stop", input), None);
}

#[test]
fn corrupt_stdin_exits_zero_silently_and_logs() {
    let env = Env::new();
    for garbage in ["", "{not json", "[1,2,3]", "\u{0}\u{1}binary"] {
        assert_eq!(env.hook_raw("SessionStart", garbage), "");
    }
    let log = env.log_text();
    assert!(log.contains("hook SessionStart failed"), "{log}");
}

#[test]
fn unknown_events_are_ignored() {
    let env = Env::new();
    let input = env.input("Notification", "s", json!({"message": "hi"}));
    assert_eq!(env.hook("Notification", input), None);
    assert_eq!(env.log_text(), "");
}

#[test]
fn missing_database_directory_is_created() {
    let env = Env::new();
    let db = env.dir.path().join("a").join("b").join("m.db");
    let input = env.input("SessionStart", "s", json!({"source": "startup"}));
    Command::cargo_bin("muistio")
        .unwrap()
        .arg("--db")
        .arg(&db)
        .env("MUISTIO_LOG", &env.log)
        .env("MUISTIO_HOOK_LIMIT_MS", "120000")
        .env("MUISTIO_HOOK_SLOW_MS", "0")
        .args(["hook", "SessionStart"])
        .write_stdin(input.to_string())
        .assert()
        .code(0)
        .stdout("");
    assert!(db.exists());
}

#[test]
fn unusable_database_path_exits_zero_and_logs() {
    let env = Env::new();
    // A regular file where the database directory should be.
    let blocker = env.dir.path().join("blocker");
    std::fs::write(&blocker, "x").unwrap();
    let db = blocker.join("m.db");
    let input = env.input("SessionStart", "s", json!({"source": "startup"}));
    Command::cargo_bin("muistio")
        .unwrap()
        .arg("--db")
        .arg(&db)
        .env("MUISTIO_LOG", &env.log)
        .env("MUISTIO_HOOK_LIMIT_MS", "120000")
        .env("MUISTIO_HOOK_SLOW_MS", "0")
        .args(["hook", "SessionStart"])
        .write_stdin(input.to_string())
        .assert()
        .code(0)
        .stdout("");
    assert!(env.log_text().contains("failed"), "{}", env.log_text());
}

#[test]
fn newer_schema_exits_zero_and_logs() {
    let env = Env::new();
    env.remember(&["-k", "rule", "-t", "something"]);
    let conn = rusqlite::Connection::open(&env.db).unwrap();
    conn.pragma_update(None, "user_version", 999).unwrap();
    drop(conn);
    let input = env.input("SessionStart", "s", json!({"source": "startup"}));
    assert_eq!(env.hook("SessionStart", input), None);
    assert!(env.log_text().contains("newer"), "{}", env.log_text());
}

#[test]
fn budget_zero_turns_a_hook_off() {
    let env = Env::new();
    env.remember(&["-k", "rule", "-t", "Deploy to beta before prod"]);
    let input = env.input("SessionStart", "s", json!({"source": "startup"}));
    let out = env
        .cmd()
        .env("MUISTIO_BUDGET_SESSIONSTART", "0")
        .args(["hook", "SessionStart"])
        .write_stdin(input.to_string())
        .assert()
        .code(0);
    assert!(out.get_output().stdout.is_empty());
}

#[test]
fn sample_plugin_hooks_file_matches_the_events_we_handle() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("integrations/claude-code/hooks/hooks.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for event in ["SessionStart", "UserPromptSubmit", "PreToolUse", "Stop"] {
        let cmd = v["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert_eq!(cmd, format!("muistio hook {event}"));
    }
}

/// A session start with no panel running begins one in the background and
/// shows its link, and the hook returns at once: the panel must not hold
/// the pipes the agent reads the hook's answer from (on Windows, inherited
/// handles would make the agent wait until the panel exits).
#[test]
fn session_start_starts_a_panel_and_does_not_wait_for_it() {
    let env = Env::new();
    env.remember(&["-k", "rule", "-t", "Always run the linter", "--global"]);
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let input = json!({
        "session_id": "s1",
        "cwd": env.project.to_string_lossy(),
        "hook_event_name": "SessionStart",
        "source": "startup",
    })
    .to_string();
    // Read the hook's answer to its end on a thread: if the panel held the
    // pipe, the read would never end, so wait a bounded time and fail.
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("muistio"))
        .arg("--db")
        .arg(&env.db)
        .env("MUISTIO_LOG", &env.log)
        .current_dir(&env.project)
        .env("MUISTIO_PANEL", "on")
        .env("MUISTIO_PANEL_PORT", port.to_string())
        .args(["hook", "SessionStart"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
    }
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        let _ = tx.send(text);
    });
    let answer = rx.recv_timeout(std::time::Duration::from_secs(15));
    let _ = child.wait();
    // Stop it before any assertion can fail and leave it running.
    let stopped = env.cmd().args(["serve", "--stop"]).output().unwrap();
    let text = answer.expect("the hook's output never ended: the panel holds its pipe");
    let v: Value = serde_json::from_str(text.trim()).unwrap();
    let shown = v["systemMessage"].as_str().unwrap();
    let link = format!("http://127.0.0.1:{port}/#t=");
    assert!(shown.contains(&link), "{shown}");
    let context = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(!context.contains(&link), "the link never reaches the model");
    assert!(
        String::from_utf8_lossy(&stopped.stdout).contains("stopped"),
        "{stopped:?}"
    );
    // Stopped: the next start begins a new one only when asked, and a
    // store given with --db is not asked by default.
    let again = env.hook_raw("SessionStart", &input);
    assert!(!again.contains(&link), "{again}");

    // `MUISTIO_BANNER=0`: the panel still starts, but nothing is shown.
    let quiet = env
        .cmd()
        .env("MUISTIO_PANEL", "on")
        .env("MUISTIO_PANEL_PORT", port.to_string())
        .env("MUISTIO_BANNER", "0")
        .args(["hook", "SessionStart"])
        .write_stdin(input.clone())
        .timeout(std::time::Duration::from_secs(20))
        .output()
        .unwrap();
    let stopped = env.cmd().args(["serve", "--stop"]).output().unwrap();
    let quiet = String::from_utf8(quiet.stdout).unwrap();
    assert!(!quiet.contains("systemMessage"), "{quiet}");
    assert!(
        String::from_utf8_lossy(&stopped.stdout).contains("stopped"),
        "it did start: {stopped:?}"
    );
}

/// An agent that never closes the hook's stdin used to hold the hook until
/// the agent killed it, with nothing in the log. The hook now ends itself
/// within its own limit, exits 0 with no output, and names the stage.
#[test]
fn a_hook_whose_input_never_ends_gives_up_within_its_limit_and_says_where() {
    use std::process::Stdio;
    let env = Env::new();
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("muistio"))
        .arg("--db")
        .arg(&env.db)
        .args(["hook", "UserPromptSubmit"])
        .env("MUISTIO_LOG", &env.log)
        .env("MUISTIO_HOOK_LIMIT_MS", "300")
        .current_dir(&env.project)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Held open and never written to, as a stuck agent would.
    let held_open = child.stdin.take().unwrap();
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > std::time::Duration::from_secs(30) {
            let _ = child.kill();
            panic!("the hook was still waiting for its input after 30 s");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    drop(held_open);
    assert!(status.success(), "a hook that gives up still exits 0");
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut stdout).unwrap();
    assert_eq!(stdout, "", "and prints nothing");
    let log = env.log_text();
    assert!(
        log.contains("hook UserPromptSubmit gave up after") && log.contains("in stage \"input\""),
        "the log names the stage: {log}"
    );
}

/// An agent's hook input is complete at its closing brace. The end of the
/// pipe can come much later: on Windows a process started beside the hook
/// can hold a copy of its other end. The hook answers without waiting.
#[test]
fn a_hook_answers_when_its_input_is_complete_though_the_pipe_stays_open() {
    use std::io::Write as _;
    use std::process::Stdio;
    let env = Env::new();
    env.remember(&["-k", "rule", "-t", "Answer before the pipe closes"]);
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("muistio"))
        .arg("--db")
        .arg(&env.db)
        .args(["hook", "SessionStart"])
        .env("MUISTIO_LOG", &env.log)
        .env("MUISTIO_HOOK_LIMIT_MS", "120000")
        .env("MUISTIO_HOOK_SLOW_MS", "0")
        .env("MUISTIO_PANEL", "0")
        .current_dir(&env.project)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let input = env.input("SessionStart", "s", json!({"source": "startup"}));
    let mut held_open = child.stdin.take().unwrap();
    held_open.write_all(input.to_string().as_bytes()).unwrap();
    held_open.flush().unwrap();
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > std::time::Duration::from_secs(30) {
            let _ = child.kill();
            panic!("the hook was still waiting for the end of its input after 30 s");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    drop(held_open);
    assert!(status.success());
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut stdout).unwrap();
    assert!(
        stdout.contains("Answer before the pipe closes"),
        "the memory is given: {stdout}"
    );
    assert_eq!(env.log_text(), "", "and nothing went wrong");
}

/// SQLite's timeout is per statement, and a prompt hook makes several small
/// writes: while another process held the write lock each waited two
/// seconds in turn, the hook ran past the agent's five, and its answer was
/// thrown away. The waits now share one short budget, the memories are
/// still given, and the log says what was in the way.
#[test]
fn a_hook_answers_while_another_process_holds_the_write_lock() {
    let env = Env::new();
    let id = env.remember(&["-k", "rule", "-t", "Deploy to staging before production"]);
    let holder = rusqlite::Connection::open(&env.db).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    let out = env.hook(
        "UserPromptSubmit",
        env.input(
            "UserPromptSubmit",
            "s",
            json!({"prompt": "how do we deploy to staging and then production"}),
        ),
    );
    let took = started.elapsed();
    holder.execute_batch("ROLLBACK").unwrap();
    let out = out.expect("the memories are given although nothing could be written");
    let ctx = context_of(&out, "UserPromptSubmit");
    assert!(ctx.contains(&format!("#{id}]")), "{ctx}");
    let log = env.log_text();
    assert!(
        log.contains("another process held the store's write lock: waited 400 ms"),
        "the log says what was in the way: {log}"
    );
    // The hook's own figure, not the wall clock, which is mostly a debug
    // build starting up.
    let inside: u64 = log
        .split("hook UserPromptSubmit took ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|ms| ms.parse().ok())
        .unwrap_or_else(|| panic!("no timing line: {log}"));
    assert!(
        inside < 2000,
        "the waits share one budget instead of adding up: {inside} ms ({took:?} in all)"
    );
}

/// A lesson at the end of a turn is nothing but a write, so the Stop hook
/// waits longer for the lock than a prompt hook does, and the lesson is
/// stored once the other process lets go.
#[test]
fn a_lesson_is_still_stored_when_the_lock_is_held_briefly() {
    let env = Env::new();
    env.remember(&["-k", "fact", "-t", "placeholder so the store exists"]);
    let holder = rusqlite::Connection::open(&env.db).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        // Longer than a prompt hook's budget, shorter than the Stop hook's.
        std::thread::sleep(std::time::Duration::from_millis(900));
        holder.execute_batch("ROLLBACK").unwrap();
    });
    let out = env.hook(
        "Stop",
        env.input(
            "Stop",
            "s",
            json!({"last_assistant_message": "Done.\n\nLesson: check the lock before a long import."}),
        ),
    );
    release.join().unwrap();
    let out = out.expect("the suggestion is reported");
    assert!(
        out["systemMessage"]
            .as_str()
            .unwrap()
            .contains("Muistio suggests remembering"),
        "{out}"
    );
}

/// When the limit passes while the hook waits for the lock, the line that
/// says it gave up also says what it was waiting for.
#[test]
fn a_hook_that_gives_up_waiting_for_the_lock_says_so() {
    let env = Env::new();
    env.remember(&["-k", "fact", "-t", "placeholder so the store exists"]);
    let holder = rusqlite::Connection::open(&env.db).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let input = env.input(
        "Stop",
        "s",
        json!({"last_assistant_message": "Done.\n\nLesson: check the lock before a long import."}),
    );
    // The Stop hook would wait two seconds for the lock; its limit is shorter.
    let out = env
        .cmd()
        .env("MUISTIO_HOOK_LIMIT_MS", "1500")
        .args(["hook", "Stop"])
        .write_stdin(input.to_string())
        .assert()
        .code(0);
    holder.execute_batch("ROLLBACK").unwrap();
    assert_eq!(out.get_output().stdout, b"", "nothing is printed");
    let log = env.log_text();
    assert!(
        log.contains("hook Stop gave up after")
            && log.contains("for another process's write to the store"),
        "{log}"
    );
}
