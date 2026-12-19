//! `muistio doctor` findings on the synthetic corpus, and the commands that
//! act on them.

use std::collections::BTreeSet;
use std::path::Path;

use muistio::doctor::analyse;
use muistio::eval::{Keys, load_corpus};
use muistio::gate::{self, Approval};
use muistio::model::{Kind, NewMemory, Status};
use muistio::store::{Store, julian_now};

fn synthetic() -> (Store, Keys) {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("eval/synthetic");
    let store = load_corpus(&base.join("corpus"), &base, None, &Default::default()).unwrap();
    let keys = Keys::new(&store).unwrap();
    (store, keys)
}

fn pair(keys: &Keys, a: i64, b: i64) -> BTreeSet<String> {
    [keys.name(a), keys.name(b)].into_iter().collect()
}

fn set(a: &str, b: &str) -> BTreeSet<String> {
    [a.to_string(), b.to_string()].into_iter().collect()
}

#[test]
fn doctor_finds_the_planted_duplicates_and_contradictions() {
    let (store, keys) = synthetic();
    let f = analyse(&store, julian_now(), 30.0).unwrap();
    let dups: Vec<BTreeSet<String>> = f.duplicates.iter().map(|p| pair(&keys, p.a, p.b)).collect();
    for want in [
        set("money-as-integer-cents", "money-integer-cents-dup"),
        set("invoice-reminders", "invoice-reminders-dup"),
        set("no-force-push-main", "no-force-push-dup"),
    ] {
        assert!(
            dups.contains(&want),
            "missing duplicate {want:?} in {dups:?}"
        );
    }
    assert_eq!(dups.len(), 3, "no other pair is a duplicate: {dups:?}");

    let contra: Vec<BTreeSet<String>> = f
        .contradictions
        .iter()
        .map(|p| pair(&keys, p.a, p.b))
        .collect();
    for want in [
        set("git-rebase-before-merge", "git-merge-commits"),
        set("backup-nightly", "backup-time-changed"),
        set("utc-in-database", "local-time-route-stops"),
    ] {
        assert!(
            contra.contains(&want),
            "missing contradiction {want:?} in {contra:?}"
        );
    }
    assert!(contra.len() <= 4, "at most one false flag: {contra:?}");
    assert!(f.retire.is_empty());
}

fn remember(store: &Store, title: &str, anchors: Vec<muistio::model::NewAnchor>) -> i64 {
    let m = NewMemory {
        kind: Kind::Fact,
        title: title.into(),
        body: title.into(),
        project: None,
        anchors,
        source_key: None,
        aliases: Vec::new(),
    };
    gate::write(store, &m, Approval::Explicit).unwrap().id()
}

#[test]
fn missing_sources_and_long_suspects_are_retirement_candidates() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"), "one\ntwo\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "one\ntwo\n").unwrap();
    let store = Store::open_in_memory().unwrap();
    let gone = remember(
        &store,
        "Uses a.rs",
        vec![muistio::anchor::resolve("a.rs:1", dir.path()).unwrap()],
    );
    let changed = remember(
        &store,
        "Uses b.rs",
        vec![muistio::anchor::resolve("b.rs:1", dir.path()).unwrap()],
    );
    remember(&store, "Unanchored", Vec::new());
    std::fs::remove_file(dir.path().join("a.rs")).unwrap();
    std::fs::write(dir.path().join("b.rs"), "uno\ntwo\n").unwrap();
    muistio::verify::verify_memories(&store, &[gone, changed], muistio::verify::Depth::Full)
        .unwrap();

    let ids = |days: f64| -> Vec<i64> {
        analyse(&store, julian_now(), days)
            .unwrap()
            .retire
            .iter()
            .map(|c| c.id)
            .collect()
    };
    assert_eq!(
        ids(30.0),
        vec![gone],
        "a missing source is a candidate at once"
    );

    // Changed 40 days ago and never injected since.
    store
        .connection()
        .execute(
            "UPDATE anchor SET verified_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-40 days') \
             WHERE memory_id = ?1",
            [changed],
        )
        .unwrap();
    assert_eq!(ids(30.0), vec![gone, changed]);
    assert_eq!(ids(60.0), vec![gone]);
    // Injected recently: still in use, not a candidate.
    store
        .log_injection("s", "UserPromptSubmit", &[(changed, 10)])
        .unwrap();
    assert_eq!(ids(30.0), vec![gone]);
}

#[test]
fn merge_moves_anchors_and_aliases_retires_and_links() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("m.rs"), "x\n").unwrap();
    let store = Store::open_in_memory().unwrap();
    let keep = remember(&store, "Money is integer cents", Vec::new());
    let other = remember(
        &store,
        "Store amounts as cents",
        vec![muistio::anchor::resolve("m.rs:1", dir.path()).unwrap()],
    );
    gate::edit_aliases(&store, other, &["rahasumma".into()], &[], false).unwrap();

    gate::merge(&store, keep, &[other]).unwrap();
    let k = store.get(keep).unwrap().unwrap();
    assert_eq!(k.anchors.len(), 1);
    assert_eq!(k.aliases, vec!["Store amounts as cents", "rahasumma"]);
    let o = store.get(other).unwrap().unwrap();
    assert_eq!(o.status, Status::Retired);
    assert_eq!(
        o.status_reason.as_deref(),
        Some(&*gate::merged_reason(&k.title)),
        "a title, not a number: the reason syncs to other machines"
    );
    assert_eq!(
        store.links_from(keep).unwrap(),
        vec![("supersedes".to_string(), other)]
    );
    // Nothing half-done on errors.
    assert!(
        gate::merge(&store, keep, &[other]).is_err(),
        "already retired"
    );
    assert!(gate::merge(&store, keep, &[keep]).is_err());
    assert!(gate::merge(&store, keep, &[999]).is_err());
}

#[test]
fn doctor_stays_fast_on_a_big_store() {
    // Folding the whole stopword list on every word once made `doctor` take
    // five minutes on 6,000 notes. 1,500 generated notes of 40 words each
    // take well under a second now, even unoptimized; the old code took
    // tens of seconds here.
    let store = Store::open_in_memory().unwrap();
    let vocab = [
        "invoice",
        "reminder",
        "database",
        "migration",
        "backup",
        "driver",
        "route",
        "customer",
        "release",
        "staging",
        "payment",
        "receipt",
        "warehouse",
        "shift",
        "schedule",
        "password",
        "logging",
        "currency",
        "timezone",
        "deploy",
    ];
    for i in 0..1500usize {
        let words: Vec<String> = (0..40)
            .map(|k| format!("{}{}", vocab[(i * 7 + k * 3) % vocab.len()], (i + k) % 97))
            .collect();
        let m = NewMemory {
            kind: Kind::Fact,
            title: format!("Note {i} about {}", vocab[i % vocab.len()]),
            body: words.join(" "),
            project: None,
            anchors: Vec::new(),
            source_key: None,
            aliases: Vec::new(),
        };
        gate::write(&store, &m, Approval::Explicit).unwrap();
    }
    let start = std::time::Instant::now();
    analyse(&store, julian_now(), 30.0).unwrap();
    let took = start.elapsed();
    assert!(took.as_secs() < 15, "doctor took {took:?} on 1,500 notes");
}
