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

#[test]
fn an_event_is_never_in_a_pair_not_even_beside_the_note_it_records() {
    let store = Store::open_in_memory().unwrap();
    let write = |kind: Kind, title: &str| {
        let m = NewMemory {
            kind,
            title: title.into(),
            body: "Release checklist ran: tagged the build, uploaded the binaries, posted notes"
                .into(),
            project: None,
            anchors: Vec::new(),
            source_key: None,
            aliases: Vec::new(),
        };
        gate::write(&store, &m, Approval::Explicit).unwrap().id()
    };
    let first = write(Kind::Event, "Release checklist ran on Monday");
    let second = write(Kind::Event, "Release checklist ran on Tuesday");
    let f = analyse(&store, julian_now(), 30.0).unwrap();
    assert!(f.duplicates.is_empty(), "{:?}", f.duplicates);

    // A rule and the event that records it being written ("rule saved")
    // say the same; the event is history, not a second rule.
    let fact = write(Kind::Fact, "Release checklist runs each Monday");
    let f = analyse(&store, julian_now(), 30.0).unwrap();
    assert!(
        f.duplicates.is_empty() && f.contradictions.is_empty(),
        "{f:?}"
    );

    // Two notes saying it are still a pair.
    let rule = write(Kind::Rule, "Release checklist runs every Monday");
    let f = analyse(&store, julian_now(), 30.0).unwrap();
    let pairs: BTreeSet<(i64, i64)> = f.duplicates.iter().map(|p| (p.a, p.b)).collect();
    assert_eq!(
        pairs,
        [(fact, rule)].into_iter().collect(),
        "{first} {second}"
    );
}

#[test]
fn a_pile_of_events_does_not_hide_two_rules_that_say_the_same() {
    // How common a word is counts only the notes: hundreds of imported
    // events using the same words must not push a duplicate pair of rules
    // past the cutoff.
    let store = Store::open_in_memory().unwrap();
    let note = |kind: Kind, title: &str, body: &str| NewMemory {
        kind,
        title: title.into(),
        body: body.into(),
        project: None,
        anchors: Vec::new(),
        source_key: None,
        aliases: Vec::new(),
    };
    let body = "Rotate the staging certificate before the vendor window closes";
    let a = gate::write(
        &store,
        &note(Kind::Rule, "Rotate staging certificate early", body),
        Approval::Explicit,
    )
    .unwrap()
    .id();
    let b = gate::write(
        &store,
        &note(Kind::Rule, "Staging certificate rotation comes early", body),
        Approval::Explicit,
    )
    .unwrap()
    .id();
    for i in 0..400 {
        let e = note(
            Kind::Event,
            &format!("Session {i} looked at the staging certificate rotation"),
            &format!("Run {i}: certificate staging rotation vendor window closes early"),
        );
        gate::write(&store, &e, Approval::Explicit).unwrap();
    }
    let f = analyse(&store, julian_now(), 30.0).unwrap();
    assert!(
        f.duplicates
            .iter()
            .any(|d| (d.a.min(d.b), d.a.max(d.b)) == (a.min(b), a.max(b))),
        "{:?}",
        f.duplicates
    );
}

#[test]
fn many_events_on_one_file_stay_fast_and_pair_with_nothing() {
    use muistio::model::{AnchorKind, AnchorState, NewAnchor};
    let store = Store::open_in_memory().unwrap();
    let anchor = |line: u32| NewAnchor {
        kind: AnchorKind::FileSpan,
        target: format!("src/ledger.rs:{line}"),
        path: Some("src/ledger.rs".into()),
        line_start: Some(line),
        line_end: Some(line + 5),
        fingerprint: String::new(),
        file_size: None,
        file_mtime: None,
        state: AnchorState::Ok,
        reason: None,
    };
    let note = |kind: Kind, title: String, body: &str, line: u32| NewMemory {
        kind,
        title,
        body: body.into(),
        project: None,
        anchors: vec![anchor(line)],
        source_key: None,
        aliases: Vec::new(),
    };
    let rule = gate::write(
        &store,
        &note(
            Kind::Rule,
            "Ledger totals are rounded once".into(),
            "Round ledger totals once at the end",
            1,
        ),
        Approval::Explicit,
    )
    .unwrap()
    .id();
    for i in 0..6000u32 {
        let e = note(
            Kind::Event,
            format!("Session {i} touched the ledger"),
            "Round ledger totals once at the end",
            1,
        );
        gate::write(&store, &e, Approval::Explicit).unwrap();
    }
    let start = std::time::Instant::now();
    let f = analyse(&store, julian_now(), 30.0).unwrap();
    let took = start.elapsed();
    assert!(
        took.as_secs() < 10,
        "doctor took {took:?} on 6,000 anchored events"
    );
    assert!(
        f.duplicates.is_empty() && f.contradictions.is_empty(),
        "events beside rule #{rule} pair with nothing"
    );
}

fn note(store: &Store, title: &str, body: &str) -> i64 {
    let m = NewMemory {
        kind: Kind::Fact,
        title: title.into(),
        body: body.into(),
        project: None,
        anchors: Vec::new(),
        source_key: None,
        aliases: Vec::new(),
    };
    gate::write(store, &m, Approval::Explicit).unwrap().id()
}

type Pairs = BTreeSet<(i64, i64)>;

/// (duplicate pairs, contradiction pairs) by id.
fn flagged(store: &Store) -> (Pairs, Pairs) {
    let f = analyse(store, julian_now(), 30.0).unwrap();
    (
        f.duplicates.iter().map(|p| (p.a, p.b)).collect(),
        f.contradictions.iter().map(|p| (p.a, p.b)).collect(),
    )
}

const SHIPPED: &str = "Shipped to production: squash merge, rollback floor recorded, \
     database snapshot taken before, pure code with no migration, web restart only. \
     Verified: typecheck clean, lint clean, 2140 tests green, residual grep clean, \
     staging build answered 307. Deploy waited for the owner's approval.";

#[test]
fn numbered_items_of_one_series_are_not_duplicates_but_a_note_saved_twice_is() {
    let store = Store::open_in_memory().unwrap();
    let a = note(
        &store,
        "QA-4 search filters localized — shipped 2026-03-02 @ 4c1e9aa",
        &format!("Search filter labels moved to message keys. {SHIPPED}"),
    );
    let b = note(
        &store,
        "QA-5 report screens localized — shipped 2026-03-02 @ 7d20b3f",
        &format!("Report screen headings moved to message keys. {SHIPPED}"),
    );
    // The same note saved again after a redeploy: only the hash changed.
    let c = note(
        &store,
        "Nightly export job moved to the worker queue @ 4c1e9aa",
        "The nightly export job now runs on the worker queue, not the web process.",
    );
    let d = note(
        &store,
        "Nightly export job moved to the worker queue @ 7d20b3f",
        "The nightly export job now runs on the worker queue, not the web process.",
    );
    let (dups, contra) = flagged(&store);
    assert!(
        !dups.contains(&(a, b)) && !contra.contains(&(a, b)),
        "{dups:?}"
    );
    assert!(
        dups.contains(&(c, d)),
        "a hash is not a series number: {dups:?}"
    );
}

/// Unrelated notes, so words two notes share weigh what they would in a
/// store of many notes.
fn filler(store: &Store) {
    for (t, b) in [
        (
            "Coffee beans are ordered on Mondays",
            "The roaster delivers on Wednesday mornings.",
        ),
        (
            "Office plants are watered weekly",
            "The ficus needs less water in winter.",
        ),
        (
            "Bike shed code changes each quarter",
            "The facilities team posts the code.",
        ),
        (
            "Printer toner sits in cabinet three",
            "Order more when two cartridges remain.",
        ),
        (
            "Parking permits renew in January",
            "Renewal forms go to the front desk.",
        ),
        (
            "Fire drill happens every spring",
            "Meet at the car park by the gate.",
        ),
        (
            "Holiday calendar lives on the wiki",
            "Regional holidays are marked in green.",
        ),
        (
            "Visitor badges are kept at reception",
            "Return badges before leaving.",
        ),
    ] {
        note(store, t, b);
    }
}

#[test]
fn a_rule_quoted_in_a_title_is_not_a_statement_that_clashes() {
    let store = Store::open_in_memory().unwrap();
    filler(&store);
    let a = note(
        &store,
        "Indent source code with spaces, never tabs",
        "Editors are set to four spaces.",
    );
    let b = note(
        &store,
        "New repositories drop the old \"indent source code with tabs\" rule",
        "Templates were cleaned up last spring.",
    );
    let (_, contra) = flagged(&store);
    assert!(!contra.contains(&(a, b)), "{contra:?}");
}

#[test]
fn a_negation_does_not_reach_past_a_comma() {
    let store = Store::open_in_memory().unwrap();
    filler(&store);
    let a = note(
        &store,
        "Fişte birim adı adet, kilo değil",
        "Tartılı ürünlerde de birim adet yazılır.",
    );
    let b = note(
        &store,
        "Fişte birim adı adet olarak basılır",
        "Kasa yazıcısı birim adını kısaltmaz.",
    );
    let (_, contra) = flagged(&store);
    assert!(!contra.contains(&(a, b)), "{contra:?}");
}

#[test]
fn a_title_that_contrasts_a_word_it_states_does_not_refuse_it() {
    let store = Store::open_in_memory().unwrap();
    filler(&store);
    let a = note(
        &store,
        "Use Postgres advisory locks for migrations, not a lock table",
        "Two deploys at once must not both migrate. Advisory locks release when the connection dies.",
    );
    let b = note(
        &store,
        "Migration lock timeout is 5 seconds",
        "Long enough for a busy table, short enough that a stuck deploy fails fast.",
    );
    // A note that refuses locks outright still clashes with one that uses them.
    let c = note(
        &store,
        "Never lock tables during migrations",
        "Migrations must not hold a lock on a busy table.",
    );
    let (_, contra) = flagged(&store);
    assert!(!contra.contains(&(a, b)), "{contra:?}");
    assert!(contra.contains(&(b, c)), "{contra:?}");
}

#[test]
fn notes_that_only_link_the_same_notes_are_not_alike() {
    let store = Store::open_in_memory().unwrap();
    filler(&store);
    let links = "See [[release-calendar-weekly]], [[store-review-timings]], \
                 [[mobile-signing-keystore]] and [[translation-freeze-window]].";
    let a = note(
        &store,
        "Android builds ship on Fridays",
        &format!("The phone build goes out Friday noon. {links}"),
    );
    let b = note(
        &store,
        "Invoices are archived yearly",
        &format!("Paper invoices move to the archive box in March. {links}"),
    );
    let (dups, contra) = flagged(&store);
    assert!(
        !dups.contains(&(a, b)) && !contra.contains(&(a, b)),
        "{dups:?}"
    );
}

#[test]
fn a_note_left_stale_on_an_older_version_is_still_a_duplicate() {
    let store = Store::open_in_memory().unwrap();
    filler(&store);
    let body = "Each upgrade backs up the database file first, then migrates in one transaction.";
    let a = note(&store, "Database schema is at v17 after the upgrade", body);
    let b = note(&store, "Database schema is at v18 after the upgrade", body);
    let (dups, _) = flagged(&store);
    assert!(dups.contains(&(a, b)), "{dups:?}");
}

#[test]
fn a_pair_kept_as_two_stays_hidden_until_either_is_edited() {
    let store = Store::open_in_memory().unwrap();
    filler(&store);
    let a = note(
        &store,
        "Invoice totals are printed net",
        "Customers see the sum before tax on the invoice.",
    );
    let b = note(
        &store,
        "Invoice totals are never printed net",
        "Customers see the sum with tax included.",
    );
    // Listed as a contradiction or, sharing this much, as a duplicate
    // with a note on the negation: either way, listed.
    let listed = |store: &Store| {
        let (dups, contra) = flagged(store);
        dups.contains(&(a, b)) || contra.contains(&(a, b))
    };
    assert!(listed(&store), "the pair is listed first");

    let fp = |store: &Store| {
        muistio::doctor::fingerprint(
            &store.get(a).unwrap().unwrap(),
            &store.get(b).unwrap().unwrap(),
        )
    };
    // Kept in either order: one pair.
    store.keep_pair(b, a, &fp(&store)).unwrap();
    assert!(!listed(&store));
    assert_eq!(analyse(&store, julian_now(), 30.0).unwrap().kept, 1);

    // What was checked is no longer there: listed again, with a note.
    store
        .connection()
        .execute(
            "UPDATE memory SET body = 'The gross sum is printed alone.' WHERE id = ?1",
            [b],
        )
        .unwrap();
    let f = analyse(&store, julian_now(), 30.0).unwrap();
    let p = f
        .contradictions
        .iter()
        .chain(&f.duplicates)
        .find(|p| (p.a, p.b) == (a, b))
        .expect("an edit brings the pair back");
    assert!(p.reason.contains("changed since"), "{}", p.reason);
    assert_eq!(f.kept, 0);

    // Kept again, then undone.
    store.keep_pair(a, b, &fp(&store)).unwrap();
    assert_eq!(analyse(&store, julian_now(), 30.0).unwrap().kept, 1);
    assert!(store.unkeep_pair(b, a).unwrap());
    assert!(!store.unkeep_pair(a, b).unwrap());
    assert!(listed(&store));
}

#[test]
fn a_kept_pair_goes_with_a_deleted_memory() {
    let store = Store::open_in_memory().unwrap();
    let a = note(
        &store,
        "Tea is brewed for four minutes",
        "Green tea for two.",
    );
    let b = note(
        &store,
        "Tea is never brewed for four minutes",
        "It turns bitter.",
    );
    let fp = muistio::doctor::fingerprint(
        &store.get(a).unwrap().unwrap(),
        &store.get(b).unwrap().unwrap(),
    );
    store.keep_pair(a, b, &fp).unwrap();
    store
        .connection()
        .execute("DELETE FROM memory WHERE id = ?1", [b])
        .unwrap();
    assert!(store.kept_pairs().unwrap().is_empty());
}

#[test]
fn events_change_nothing_doctor_says_about_notes() {
    // Imported events once counted in how rare a word is: thousands of
    // them made every word rare alike, so the few common words two long
    // notes share outweighed the many words only one of them has, and
    // notes that were no pair became duplicates after an import.
    let store = Store::open_in_memory().unwrap();
    filler(&store);
    let common = [
        "copper", "cobalt", "canyon", "cactus", "cinder", "cobble", "comet", "coral",
    ];
    let own = |tag: char, n: usize| -> Vec<String> {
        (0..n)
            .map(|k| {
                format!(
                    "zq{tag}{}{}",
                    (b'a' + (k / 26) as u8) as char,
                    (b'a' + (k % 26) as u8) as char
                )
            })
            .collect()
    };
    // The common words are in a dozen notes.
    for i in 0..12 {
        let words: Vec<&str> = common.iter().copied().skip(i % 2).step_by(2).collect();
        note(
            &store,
            &format!("Survey {i} of the old quarry"),
            &words.join(" "),
        );
    }
    let mut a: Vec<String> = common.iter().map(|w| w.to_string()).collect();
    a.extend(own('a', 4));
    let mut b: Vec<String> = common.iter().map(|w| w.to_string()).collect();
    b.extend(own('b', 4));
    let a = note(&store, "Kiln temperatures for the glaze", &a.join(" "));
    let b = note(&store, "Mapping the river delta", &b.join(" "));
    let before = flagged(&store);
    assert!(!before.0.contains(&(a, b)), "not alike among notes");
    for i in 0..3000 {
        let m = NewMemory {
            kind: Kind::Event,
            title: format!("Session {i} closed"),
            body: format!("Closed session number {i}"),
            project: None,
            anchors: Vec::new(),
            source_key: None,
            aliases: Vec::new(),
        };
        gate::write(&store, &m, Approval::Explicit).unwrap();
    }
    assert_eq!(flagged(&store), before);
}
