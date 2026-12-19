use std::path::Path;

use assert_cmd::Command;

fn muistio(db: &Path) -> Command {
    let mut cmd = Command::cargo_bin("muistio").unwrap();
    cmd.arg("--db").arg(db);
    cmd.env("MUISTIO_LOG", db.with_extension("log"));
    cmd
}

fn stdout(cmd: &mut Command) -> String {
    String::from_utf8(cmd.assert().success().get_output().stdout.clone()).unwrap()
}

fn remembered_id(text: &str) -> i64 {
    text.trim()
        .strip_prefix("remembered #")
        .unwrap_or_else(|| panic!("unexpected output: {text}"))
        .parse()
        .unwrap()
}

#[test]
fn doctor_creates_the_database_and_reports_healthy() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("nested").join("muistio.db");
    let text = stdout(muistio(&db).arg("doctor"));
    assert!(text.contains("fts5     : ok"), "{text}");
    assert!(text.contains("memories : 0"), "{text}");
    assert!(db.exists());
}

#[test]
fn remember_search_show_list_forget_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let id = remembered_id(&stdout(muistio(&db).current_dir(dir.path()).args([
        "remember",
        "--kind",
        "rule",
        "--title",
        "Never reuse invoice numbers",
        "--body",
        "Finnish law requires a continuous invoice number series.",
    ])));
    stdout(muistio(&db).current_dir(dir.path()).args([
        "remember",
        "-k",
        "event",
        "-t",
        "Deployed beta",
        "--global",
    ]));

    let found = stdout(
        muistio(&db)
            .current_dir(dir.path())
            .args(["search", "invoice", "numbers"]),
    );
    assert!(found.contains(&format!("#{id}")), "{found}");
    assert!(!found.contains("Deployed beta"), "{found}");

    let shown = stdout(muistio(&db).args(["show", &id.to_string()]));
    assert!(
        shown.contains("continuous invoice number series"),
        "{shown}"
    );
    assert!(shown.contains("origin  : manual"), "{shown}");

    let listed = stdout(muistio(&db).current_dir(dir.path()).arg("list"));
    assert!(
        listed.contains("Never reuse") && listed.contains("Deployed beta"),
        "{listed}"
    );

    let out = stdout(muistio(&db).args(["forget", &id.to_string(), "--reason", "obsolete"]));
    assert!(out.contains("retired"), "{out}");
    let found = stdout(
        muistio(&db)
            .current_dir(dir.path())
            .args(["search", "invoice"]),
    );
    assert!(found.contains("no matching memories"), "{found}");
    // Retired memories are still visible on purpose.
    let shown = stdout(muistio(&db).args(["show", &id.to_string()]));
    assert!(
        shown.contains("[retired]") && shown.contains("obsolete"),
        "{shown}"
    );
    let listed = stdout(
        muistio(&db)
            .current_dir(dir.path())
            .args(["list", "--retired"]),
    );
    assert!(listed.contains("retired"), "{listed}");

    stdout(muistio(&db).args(["forget", &id.to_string(), "--hard"]));
    muistio(&db)
        .args(["show", &id.to_string()])
        .assert()
        .failure();
    muistio(&db)
        .args(["forget", &id.to_string(), "--hard"])
        .assert()
        .failure();
}

#[test]
fn remember_reads_body_from_stdin_and_stores_anchors() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    std::fs::write(dir.path().join("rates.rs"), "a\nb\nc\n").unwrap();
    let id = remembered_id(&stdout(
        muistio(&db)
            .current_dir(dir.path())
            .args([
                "remember",
                "-k",
                "fact",
                "-t",
                "Session expiry",
                "-b",
                "-",
                "-a",
                "rates.rs:2-3",
                "-a",
                "https://example.org/rates",
            ])
            .write_stdin("Tokens expire after 15 minutes.\n"),
    ));
    let shown = stdout(muistio(&db).args(["show", &id.to_string()]));
    assert!(shown.contains("Tokens expire after 15 minutes."), "{shown}");
    assert!(
        shown.contains("file_span") && shown.contains("rates.rs:2-3 [ok]"),
        "{shown}"
    );
    assert!(
        shown.contains("url https://example.org/rates [unverifiable]"),
        "{shown}"
    );
}

#[test]
fn remember_rejects_bad_input_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    muistio(&db)
        .args(["remember", "-k", "lesson", "-t", "x"])
        .assert()
        .failure();
    muistio(&db)
        .current_dir(dir.path())
        .args(["remember", "-k", "rule", "-t", "x", "-a", "nope.rs:1-2"])
        .assert()
        .failure();
    muistio(&db)
        .args(["remember", "-k", "rule", "-t", "  "])
        .assert()
        .failure();
    let text = stdout(muistio(&db).arg("doctor"));
    assert!(text.contains("memories : 0"), "{text}");
}

#[test]
fn projects_are_kept_apart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    for p in [&a, &b] {
        std::fs::create_dir_all(p.join(".git")).unwrap();
    }
    stdout(muistio(&db).current_dir(&a).args([
        "remember",
        "-k",
        "fact",
        "-t",
        "router lives in app",
    ]));
    let in_b = stdout(muistio(&db).current_dir(&b).args(["search", "router"]));
    assert!(in_b.contains("no matching"), "{in_b}");
    let all = stdout(
        muistio(&db)
            .current_dir(&b)
            .args(["search", "router", "--all-projects"]),
    );
    assert!(all.contains("router lives in app"), "{all}");
}

#[test]
fn newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    stdout(muistio(&db).arg("doctor"));
    // Simulate a database written by a future muistio.
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.pragma_update(None, "user_version", 999).unwrap();
    drop(conn);
    let out = muistio(&db).arg("doctor").assert().failure();
    let err = String::from_utf8(out.get_output().stderr.clone()).unwrap();
    assert!(err.contains("newer"), "{err}");
}

#[test]
fn eval_is_not_implemented_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    muistio(&dir.path().join("m.db"))
        .arg("eval")
        .assert()
        .code(2);
}

#[test]
fn verify_catches_an_edited_fixture_and_clears_when_reverted() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let src = "pub const REDUCED: u32 = 1350;\npub const LOW: u32 = 1000;\n";
    let file = dir.path().join("rates.rs");
    std::fs::write(&file, src).unwrap();
    let id = remembered_id(&stdout(muistio(&db).current_dir(dir.path()).args([
        "remember",
        "-k",
        "fact",
        "-t",
        "Reduced VAT is 13.5",
        "-a",
        "rates.rs:1",
    ])));

    let out = stdout(muistio(&db).current_dir(dir.path()).arg("verify"));
    assert!(
        out.contains("in 1 memories") && !out.contains("suspect"),
        "{out}"
    );

    std::fs::write(&file, src.replace("1350", "1400")).unwrap();
    let out = stdout(muistio(&db).current_dir(dir.path()).arg("verify"));
    assert!(
        out.contains(&format!("suspect      #{id}: line 1 of")),
        "{out}"
    );
    let shown = stdout(muistio(&db).args(["show", &id.to_string()]));
    assert!(
        shown.contains("[SUSPECT]") && shown.contains("[changed]"),
        "{shown}"
    );
    let listed = stdout(
        muistio(&db)
            .current_dir(dir.path())
            .args(["list", "--suspect"]),
    );
    assert!(listed.contains(&format!("#{id}")), "{listed}");

    std::fs::write(&file, src.replace('\n', "\r\n")).unwrap();
    let out = stdout(muistio(&db).current_dir(dir.path()).arg("verify"));
    assert!(out.contains(&format!("active again #{id}")), "{out}");
}

fn fixture_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-memory")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

fn dir_snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

#[test]
fn import_dry_run_writes_nothing_and_reports_the_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let notes = dir.path().join("notes");
    copy_dir(&fixture_dir(), &notes);
    let before = dir_snapshot(&notes);
    let out = stdout(muistio(&db).arg("import").arg(&notes).arg("--dry-run"));
    assert!(
        out.starts_with("DRY RUN, nothing written. 6 note files"),
        "{out}"
    );
    assert!(
        out.contains("would create 5, would update 0, unchanged 0, skipped 1"),
        "{out}"
    );
    assert!(out.contains("type feedback  -> rule 1"), "{out}");
    assert!(
        out.contains("type project   -> decision 1, fact 1"),
        "{out}"
    );
    assert!(out.contains("type reference -> fact 1"), "{out}");
    assert!(out.contains("type user      -> fact 1"), "{out}");
    assert!(
        out.contains("skipped  : scratch-note.md: no frontmatter"),
        "{out}"
    );
    assert!(
        out.contains("links 5 notes; 1 note files are not linked"),
        "{out}"
    );
    // Relative path and bare sha in driver-app-release.md are ambiguous: no anchors.
    assert!(out.contains("anchors  : 0"), "{out}");
    let doctor = stdout(muistio(&db).arg("doctor"));
    assert!(doctor.contains("memories : 0"), "{doctor}");
    assert_eq!(
        dir_snapshot(&notes),
        before,
        "the source directory is never modified"
    );
}

#[test]
fn quiet_import_prints_nothing_so_a_session_start_hook_adds_no_context() {
    // In a SessionStart hook stdout becomes model context: a report there
    // would be injected into every session.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let notes = dir.path().join("notes");
    copy_dir(&fixture_dir(), &notes);
    let assert = muistio(&db)
        .arg("import")
        .arg(&notes)
        .arg("--quiet")
        .assert()
        .success();
    let output = assert.get_output();
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
    let err = String::from_utf8(output.stderr.clone()).unwrap();
    assert!(err.contains("muistio import: skipped"), "{err}");
    let out = stdout(muistio(&db).arg("import").arg(&notes));
    assert!(
        out.contains("result   : create 0, update 0, unchanged 5"),
        "{out}"
    );
}

#[test]
fn import_is_idempotent_and_updates_changed_notes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let notes = dir.path().join("notes");
    copy_dir(&fixture_dir(), &notes);
    let out = stdout(muistio(&db).arg("import").arg(&notes));
    assert!(
        out.contains("result   : create 5, update 0, unchanged 0, skipped 1"),
        "{out}"
    );
    let out = stdout(muistio(&db).arg("import").arg(&notes));
    assert!(
        out.contains("result   : create 0, update 0, unchanged 5"),
        "{out}"
    );

    let vat = notes.join("freight-vat-rates.md");
    let text = std::fs::read_to_string(&vat).unwrap();
    std::fs::write(&vat, text.replace("since 1.1.2026", "since 1 January 2026")).unwrap();
    let out = stdout(muistio(&db).arg("import").arg(&notes));
    assert!(
        out.contains("result   : create 0, update 1, unchanged 4"),
        "{out}"
    );
    let doctor = stdout(muistio(&db).arg("doctor"));
    assert!(doctor.contains("memories : 5"), "{doctor}");

    // Imported memories are global and searchable from anywhere.
    let found = stdout(
        muistio(&db)
            .current_dir(dir.path())
            .args(["search", "vat", "rates"]),
    );
    assert!(found.contains("Freight VAT rates"), "{found}");
    let rules = stdout(
        muistio(&db)
            .current_dir(dir.path())
            .args(["list", "--kind", "rule"]),
    );
    assert!(rules.contains("regression test that fails"), "{rules}");

    // A retired import stays retired when imported again.
    let id = found
        .split('#')
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    stdout(muistio(&db).args(["forget", &id]));
    std::fs::write(&vat, text).unwrap();
    stdout(muistio(&db).arg("import").arg(&notes));
    let shown = stdout(muistio(&db).args(["show", &id]));
    assert!(
        shown.contains("[retired]") && shown.contains("since 1.1.2026"),
        "{shown}"
    );

    std::fs::remove_file(notes.join("dispatcher-shift.md")).unwrap();
    let out = stdout(muistio(&db).arg("import").arg(&notes));
    assert!(
        out.contains("1 imported memories no longer have a file here"),
        "{out}"
    );
}

#[test]
fn import_of_a_missing_directory_fails() {
    let dir = tempfile::tempdir().unwrap();
    muistio(&dir.path().join("m.db"))
        .arg("import")
        .arg(dir.path().join("nope"))
        .assert()
        .failure();
}

fn synthetic_eval() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("eval/synthetic/cases.json")
}

#[test]
fn synthetic_eval_meets_its_thresholds() {
    let dir = tempfile::tempdir().unwrap();
    let out = stdout(
        muistio(&dir.path().join("m.db"))
            .arg("eval")
            .arg(synthetic_eval()),
    );
    assert!(out.contains("thresholds: met"), "{out}");
    assert!(out.contains("UserPromptSubmit"), "{out}");
}

#[test]
fn multilingual_eval_meets_its_thresholds() {
    // Also checks `background`: its notes are loaded and can be expected.
    let dir = tempfile::tempdir().unwrap();
    let out = stdout(
        muistio(&dir.path().join("m.db"))
            .arg("eval")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("eval/multilingual/cases.json")),
    );
    assert!(out.contains("thresholds: met"), "{out}");
    assert!(out.contains("(96 memories)"), "{out}");
}

#[test]
fn eval_below_a_threshold_exits_1_and_json_is_parseable() {
    let dir = tempfile::tempdir().unwrap();
    let assert = muistio(&dir.path().join("m.db"))
        .arg("eval")
        .arg(synthetic_eval())
        .args(["--min-recall", "1.0", "--json"])
        .assert()
        .code(1);
    let report: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert!(report["total"]["recall"].as_f64().unwrap() < 1.0);
    assert!(
        report["failures"][0]
            .as_str()
            .unwrap()
            .starts_with("recall")
    );
}

#[test]
fn eval_against_a_database_never_changes_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let id = remembered_id(&stdout(muistio(&db).current_dir(dir.path()).args([
        "remember",
        "-k",
        "rule",
        "-t",
        "Invoice numbers form one continuous series",
        "--global",
    ])));
    {
        // Enough other memories for the prompt threshold to make sense.
        let store = muistio::store::Store::open(&db).unwrap();
        for i in 0..9 {
            let m = muistio::model::NewMemory {
                kind: muistio::model::Kind::Fact,
                title: format!("Kitchen printer paper {i}"),
                body: "rolls".into(),
                project: None,
                anchors: Vec::new(),
                source_key: None,
                aliases: Vec::new(),
            };
            muistio::gate::write(&store, &m, muistio::gate::Approval::Explicit).unwrap();
        }
    }
    let cases = dir.path().join("cases.json");
    std::fs::write(
        &cases,
        format!(
            r##"{{"cases": [{{"id": "a", "hook": "UserPromptSubmit",
                "prompt": "how are invoice numbers assigned?", "expect": ["#{id}"]}}],
               "thresholds": {{"min_recall": 1.0}}}}"##
        ),
    )
    .unwrap();
    let out = stdout(muistio(&db).arg("eval").arg(&cases));
    assert!(out.contains("thresholds: met"), "{out}");
    let store = muistio::store::Store::open(&db).unwrap();
    assert_eq!(
        store.injection_count().unwrap(),
        0,
        "the eval ran on a copy"
    );
}

#[test]
fn remember_with_aliases_and_the_alias_command() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let id = remembered_id(&stdout(muistio(&db).current_dir(dir.path()).args([
        "remember",
        "-k",
        "rule",
        "-t",
        "Orders after 14:00 ship next day",
        "--alias",
        "tilausraja",
    ])));
    let shown = stdout(muistio(&db).args(["show", &id.to_string()]));
    assert!(shown.contains("aliases : tilausraja"), "{shown}");
    let out = stdout(muistio(&db).args(["alias", &id.to_string(), "sipariş saati"]));
    assert_eq!(
        out.trim(),
        format!("#{id} aliases: tilausraja, sipariş saati")
    );
    let found = stdout(
        muistio(&db)
            .current_dir(dir.path())
            .args(["search", "tilausraja"]),
    );
    assert!(found.contains(&format!("#{id}")), "{found}");
    let out = stdout(muistio(&db).args(["alias", &id.to_string(), "--clear"]));
    assert_eq!(out.trim(), format!("#{id} has no aliases"));
}

#[test]
fn doctor_lists_findings_and_merge_and_retire_act_on_them() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("eval/synthetic/corpus");
    stdout(muistio(&db).arg("import").arg(&corpus));
    let out = stdout(muistio(&db).arg("doctor"));
    assert!(out.contains("near-duplicates: 3"), "{out}");
    assert!(out.contains("contradiction candidates:"), "{out}");
    let line = out
        .lines()
        .find(|l| l.contains(" ~ #"))
        .unwrap()
        .trim()
        .to_string();
    let ids: Vec<&str> = line.split_whitespace().take(3).collect();
    let (a, b) = (&ids[0][1..], &ids[2][1..]);
    let merged = stdout(muistio(&db).args(["merge", a, b]));
    assert_eq!(merged.trim(), format!("merged #{b} into #{a}"));
    let out = stdout(muistio(&db).arg("doctor"));
    assert!(out.contains("near-duplicates: 2"), "{out}");
    let retired = stdout(muistio(&db).args(["retire", a, "--reason", "obsolete"]));
    assert_eq!(retired.trim(), format!("retired #{a}"));
    muistio(&db).args(["retire", a]).assert().failure();
}

#[test]
fn serve_answers_on_loopback_with_the_launch_token_only() {
    use std::io::{BufRead, BufReader, Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    muistio(&db)
        .args([
            "remember",
            "-k",
            "rule",
            "-t",
            "Panel test memory",
            "--global",
        ])
        .assert()
        .success();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_muistio"))
        .arg("--db")
        .arg(&db)
        .env("MUISTIO_LOG", db.with_extension("log"))
        .args(["serve", "--port", "0"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    stdout.read_line(&mut first).unwrap();
    // Like `muistio serve | head -1`: the panel outlives its closed stdout.
    drop(stdout);
    let url = first.trim().rsplit(' ').next().unwrap().to_string();
    let (port, token) = url
        .strip_prefix("http://127.0.0.1:")
        .and_then(|r| r.split_once("/#t="))
        .unwrap_or_else(|| panic!("unexpected first line: {first}"));
    let port: u16 = port.parse().unwrap();
    let ask = |req: String| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    };
    let data = ask(format!(
        "GET /api/data HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Muistio-Token: {token}\r\n\r\n"
    ));
    let refused = ask(format!(
        "GET /api/data HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
    ));
    let rebound = ask(format!(
        "GET /api/data HTTP/1.1\r\nHost: attacker.example:{port}\r\nX-Muistio-Token: {token}\r\n\r\n"
    ));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(data.starts_with("HTTP/1.1 200"), "{data}");
    assert!(data.contains("Panel test memory"), "{data}");
    assert!(refused.starts_with("HTTP/1.1 403"), "{refused}");
    assert!(!refused.contains("Panel test memory"));
    assert!(rebound.starts_with("HTTP/1.1 403"), "{rebound}");
}

#[test]
fn install_then_uninstall_in_a_fresh_home() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("m.db");
    let run = |args: &[&str]| {
        stdout(
            muistio(&db)
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .args(args),
        )
    };
    let settings = home.path().join(".claude").join("settings.json");

    let dry = run(&["install", "--no-mcp", "--dry-run"]);
    assert!(dry.contains("would change"), "{dry}");
    assert!(!settings.exists(), "a dry run writes nothing");

    let first = run(&["install", "--no-mcp"]);
    assert!(first.contains("Installed:"), "{first}");
    let text = std::fs::read_to_string(&settings).unwrap();
    for event in ["SessionStart", "UserPromptSubmit", "PreToolUse", "Stop"] {
        assert!(text.contains(&format!("hook {event}")), "{text}");
    }

    let second = run(&["install", "--no-mcp"]);
    assert!(
        second.contains("unchanged") && second.contains("Already installed:"),
        "{second}"
    );
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), text);

    run(&["uninstall", "--no-mcp"]);
    let after = std::fs::read_to_string(&settings).unwrap();
    assert!(!after.contains("hook "), "{after}");
    assert!(
        !db.exists(),
        "install and uninstall never open the database"
    );
}

#[test]
fn a_reader_that_stops_early_is_not_an_error() {
    use std::io::{BufRead, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let memories: Vec<serde_json::Value> = (0..300)
        .map(|i| {
            serde_json::json!({
                "kind": "fact",
                "title": format!("Note {i}"),
                "body": "a long enough body ".repeat(20),
                "status": "active",
            })
        })
        .collect();
    let file = dir.path().join("in.json");
    std::fs::write(
        &file,
        serde_json::json!({"format": "muistio-export", "version": 1, "memories": memories})
            .to_string(),
    )
    .unwrap();
    muistio(&db).arg("restore").arg(&file).assert().success();
    // Like `muistio export | head -1`: far more than a pipe buffer holds.
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_muistio"))
        .arg("--db")
        .arg(&db)
        .env("MUISTIO_LOG", db.with_extension("log"))
        .arg("export")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
