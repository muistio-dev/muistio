//! Building the text a hook injects into Claude's context.
//!
//! 1. Rank candidates for the trigger (session start, a prompt, a file about
//!    to be touched) and keep the best [`CANDIDATE_POOL`] above the threshold.
//! 2. For prompts and files, drop memories already injected in this session.
//! 3. Check those candidates' anchors cheaply (stat, maybe read; never git),
//!    so a memory whose source just changed is flagged now, not next verify.
//! 4. Render each memory as one line and let [`budget::select`] choose.
//! 5. Log every injected memory in `injection_log`.

use std::collections::HashMap;

use anyhow::Result;

use crate::budget::{self, Candidate, estimate_tokens};
use crate::model::{Memory, Scope, Status};
use crate::search::{self, Ranked};
use crate::store::Store;
use crate::verify::{Depth, verify_memories};

/// Most candidates considered (and cheaply verified) per hook call.
pub const CANDIDATE_POOL: usize = 40;

/// Relevance given to a memory anchored to the very file a tool touches.
pub const ANCHORED_FILE_RELEVANCE: f64 = 10.0;

pub const HEADER: &str = "Muistio memories (best first; SUSPECT = its source changed since it \
was written, check before relying on it; full text: `muistio show <id>`; a selection: for more, \
Muistio's `search` tool or `muistio search <words>`):";

/// What triggered the injection.
#[derive(Clone, Copy, Debug)]
pub enum Trigger<'a> {
    SessionStart,
    Prompt(&'a str),
    /// A tool is about to touch this file (normalized path).
    File(&'a str),
}

impl Trigger<'_> {
    pub fn hook_name(&self) -> &'static str {
        match self {
            Trigger::SessionStart => "SessionStart",
            Trigger::Prompt(_) => "UserPromptSubmit",
            Trigger::File(_) => "PreToolUse",
        }
    }
}

/// Budget, threshold and excerpt length for one hook.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub budget: u32,
    pub threshold: f64,
    pub excerpt_chars: usize,
    /// A prompt-triggered memory must match at least this many distinct
    /// query concepts (fewer when the query has fewer). One rare word shared
    /// by chance clears any relevance threshold on its own; two seldom do.
    pub min_concepts: u32,
}

impl Policy {
    /// Defaults: session start 1500 tokens, prompt 600, pre-tool 300 (and the
    /// pre-tool hook only ever considers memories anchored to the file).
    pub fn default_for(trigger: Trigger<'_>) -> Self {
        match trigger {
            Trigger::SessionStart => Self {
                budget: 1500,
                threshold: 1.0,
                // Titles only: an imported note's title is its one-line
                // rule, and its body starts by repeating it. Without
                // excerpts about twice as many rules fit the budget; the
                // body is one `muistio show` away.
                excerpt_chars: 0,
                min_concepts: 0,
            },
            Trigger::Prompt(_) => Self {
                budget: 600,
                threshold: 3.0,
                excerpt_chars: 400,
                min_concepts: 2,
            },
            Trigger::File(_) => Self {
                budget: 300,
                threshold: 1.0,
                excerpt_chars: 300,
                min_concepts: 0,
            },
        }
    }

    /// Defaults overridden by `MUISTIO_BUDGET_<HOOK>` and
    /// `MUISTIO_THRESHOLD_<HOOK>` (hook name upper-cased, e.g.
    /// `MUISTIO_BUDGET_SESSIONSTART=0` turns session-start injection off).
    pub fn from_env(trigger: Trigger<'_>) -> Self {
        let mut p = Self::default_for(trigger);
        let name = trigger.hook_name().to_ascii_uppercase();
        if let Some(b) = env_parse::<u32>(&format!("MUISTIO_BUDGET_{name}")) {
            p.budget = b;
        }
        if let Some(t) = env_parse::<f64>(&format!("MUISTIO_THRESHOLD_{name}")) {
            p.threshold = t;
        }
        if let Some(m) = env_parse::<u32>(&format!("MUISTIO_MIN_CONCEPTS_{name}")) {
            p.min_concepts = m;
        }
        p
    }
}

fn env_parse<T: std::str::FromStr>(key: &str) -> Option<T> {
    std::env::var(key).ok()?.trim().parse().ok()
}

/// First `max` characters of `s` on one line, with an ellipsis when cut.
pub fn clip(s: &str, max: usize) -> String {
    // Join words with single spaces, stopping once past `max`: bodies can be
    // long, and only the start is shown.
    let mut one_line = String::new();
    let mut chars = 0;
    for word in s.split_whitespace() {
        if chars > 0 {
            one_line.push(' ');
            chars += 1;
        }
        one_line.push_str(word);
        chars += word.chars().count();
        if chars > max {
            break;
        }
    }
    if chars <= max {
        one_line
    } else {
        let cut: String = one_line.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

/// `reason` with every absolute file path cut to its last two parts
/// (`…/src/rates.rs`): the model needs which file, not the whole path,
/// which costs tokens in every injection (`muistio show` has it in full).
fn short_paths(reason: &str) -> String {
    reason
        .split(' ')
        .map(|w| {
            let parts: Vec<&str> = w.split('/').collect();
            let absolute = w.starts_with('/') || w.get(1..3) == Some(":/");
            if absolute && parts.len() > 3 {
                format!("…/{}", parts[parts.len() - 2..].join("/"))
            } else {
                w.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One memory as an injected line.
pub fn render(m: &Memory, excerpt_chars: usize) -> String {
    let mut tag = format!("{} #{}", m.kind, m.id);
    if m.status == Status::Suspect {
        let reason = m.status_reason.as_deref().unwrap_or("source changed");
        tag.push_str(&format!(", SUSPECT: {}", clip(&short_paths(reason), 140)));
    }
    let title = clip(&m.title, 200);
    if excerpt_chars == 0 {
        return format!("- [{tag}] {title}");
    }
    let body = clip(&m.body, excerpt_chars);
    if body.is_empty() || title.starts_with(&body) {
        format!("- [{tag}] {title}")
    } else {
        format!("- [{tag}] {title}: {body}")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Injection {
    pub text: String,
    /// (memory id, estimated tokens), in injection order.
    pub items: Vec<(i64, u32)>,
    pub total_tokens: u32,
}

/// Whether a ranked memory matched enough of the query: `min_concepts`, or
/// every concept when the query has fewer (a one-word prompt can still hit).
/// A concept found in the title or an alias is enough on its own: a word
/// that names the note is signal, the same word deep in a body is chance.
/// That also keeps cross-language hits, where a lexicon group is one concept.
fn enough_concepts(r: &Ranked, policy: &Policy) -> bool {
    r.matched >= policy.min_concepts.min(r.query_concepts) || r.matched_in_title >= 1
}

/// Whether a ranked memory is relevant enough to inject: above the
/// threshold, or with two distinct query concepts in its title or aliases.
/// A note named by two of the prompt's words is the note asked about even
/// when the words are common in the store ("Acme" in an Acme-heavy store)
/// and their idf stays low.
fn relevant_enough(r: &Ranked, policy: &Policy) -> bool {
    r.relevance >= policy.threshold || r.matched_in_title >= 2
}

/// A write an injection makes along the way (usage, the injection log, the
/// cheap anchor check) that must not cost the session its memories: on a
/// read-only or locked store the error is logged and the memories are
/// still shown.
fn bookkeeping<T>(what: &str, result: Result<T>) {
    if let Err(e) = result {
        crate::paths::log_line(&format!("{what}: {e:#}"));
    }
}

/// Build (and log) the injection for a trigger, or `None` if nothing is
/// relevant enough or the budget is 0.
pub fn build(
    store: &Store,
    trigger: Trigger<'_>,
    project: &str,
    session_id: &str,
    now: f64,
    policy: &Policy,
) -> Result<Option<Injection>> {
    if policy.budget == 0 {
        return Ok(None);
    }
    let scope = Scope::Project(project.to_string());
    let mut ranked: Vec<Ranked> = match trigger {
        Trigger::SessionStart => search::session_candidates(store, project, now, CANDIDATE_POOL)?,
        Trigger::Prompt(text) => search::search(store, text, &scope, now, CANDIDATE_POOL)?,
        Trigger::File(path) => {
            let ids = store.memories_anchored_at(path, &scope)?;
            let with_rel: Vec<(i64, f64)> = ids
                .into_iter()
                .map(|id| (id, ANCHORED_FILE_RELEVANCE))
                .collect();
            let mut r = search::rank_ids(store, &with_rel, now)?;
            r.truncate(CANDIDATE_POOL);
            r
        }
    };
    let seen = store.injected_in_session(session_id)?;
    if matches!(trigger, Trigger::SessionStart) {
        // A resumed session still has the earlier start set in its
        // transcript; after compact or clear the hook resets the context
        // first, so `seen` is empty and the whole set comes back.
        ranked.retain(|r| !seen.contains(&r.id));
    } else {
        // Injected earlier and relevant again now: that injection was used.
        let reused: Vec<i64> = ranked
            .iter()
            .filter(|r| {
                seen.contains(&r.id) && relevant_enough(r, policy) && enough_concepts(r, policy)
            })
            .map(|r| r.id)
            .collect();
        bookkeeping("mark used", store.mark_used(session_id, &reused));
        ranked.retain(|r| !seen.contains(&r.id));
    }
    ranked.retain(|r| relevant_enough(r, policy) && enough_concepts(r, policy));
    if ranked.is_empty() {
        return Ok(None);
    }

    let ids: Vec<i64> = ranked.iter().map(|r| r.id).collect();
    bookkeeping("check anchors", verify_memories(store, &ids, Depth::Cheap));
    let fresh: HashMap<i64, Memory> = store
        .get_many(&ids)?
        .into_iter()
        .map(|m| (m.id, m))
        .collect();

    let candidates: Vec<Candidate> = ranked
        .iter()
        .filter_map(|r| {
            let m = fresh.get(&r.id)?;
            // Re-weight in case the cheap check just changed the status.
            let score = r.score / r.status.weight() * m.status.weight();
            Some(Candidate {
                id: r.id,
                // Past the gate above; the budget compares it again.
                relevance: r.relevance.max(policy.threshold),
                score,
                text: format!("\n{}", render(m, policy.excerpt_chars)),
            })
        })
        .collect();
    let selection = budget::select(
        &candidates,
        policy.budget,
        policy.threshold,
        estimate_tokens(HEADER),
    );
    if selection.items.is_empty() {
        return Ok(None);
    }
    let by_id: HashMap<i64, &Candidate> = candidates.iter().map(|c| (c.id, c)).collect();
    let mut text = HEADER.to_string();
    for (id, _) in &selection.items {
        text.push_str(&by_id[id].text);
    }
    bookkeeping(
        "log injection",
        store.log_injection(session_id, trigger.hook_name(), &selection.items),
    );
    Ok(Some(Injection {
        text,
        items: selection.items,
        total_tokens: selection.total_tokens,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspect_reasons_name_the_file_not_the_whole_path() {
        assert_eq!(
            short_paths("line 3 of c:/users/me/work/app/src/rates.rs changed"),
            "line 3 of …/src/rates.rs changed"
        );
        assert_eq!(
            short_paths("/home/me/app/rates.rs now has 2 lines; lines 4-5 are gone"),
            "…/app/rates.rs now has 2 lines; lines 4-5 are gone"
        );
        assert_eq!(
            short_paths("lines 1-2 of x changed"),
            "lines 1-2 of x changed"
        );
        assert_eq!(
            short_paths("see https://a.b/c/d/e"),
            "see https://a.b/c/d/e"
        );
    }

    #[test]
    fn relevant_again_marks_used_and_used_memories_lead_the_next_session() {
        let store = Store::open_in_memory().unwrap();
        // Written together, as an import does: same day, same kind.
        let a = add(
            &store,
            Kind::Rule,
            "Keep commits small",
            "Small commits review faster.",
            None,
        );
        let b = add(
            &store,
            Kind::Rule,
            "Run the backup drill",
            "Restore the nightly backup monthly.",
            None,
        );
        for i in 0..20 {
            add(
                &store,
                Kind::Fact,
                &format!("Filler note {i}"),
                "Nothing relevant here.",
                None,
            );
        }
        let now = julian_now();
        let start = |session: &str| -> Vec<i64> {
            let got = build(
                &store,
                Trigger::SessionStart,
                "/p",
                session,
                now,
                &policy(1500, 0.0),
            )
            .unwrap()
            .unwrap();
            got.items.iter().map(|(id, _)| *id).collect()
        };
        let first = start("s1");
        assert!(first.iter().position(|&x| x == a) < first.iter().position(|&x| x == b));

        // Later in s1 a prompt is about the backup: injected earlier, relevant
        // again now. Nothing new to inject, but the earlier injection counts.
        let p = policy(600, 1.0);
        assert_eq!(
            build(
                &store,
                Trigger::Prompt("backup drill restore"),
                "/p",
                "s1",
                now,
                &p
            )
            .unwrap(),
            None
        );
        assert_eq!(store.usage_counts().unwrap().get(&b), Some(&1));
        // A prompt in another session where b was never injected marks nothing.
        build(
            &store,
            Trigger::Prompt("backup drill restore"),
            "/p",
            "s2",
            now,
            &p,
        )
        .unwrap();
        assert_eq!(store.usage_counts().unwrap().get(&b), Some(&1));

        let next = start("s3");
        assert!(
            next.iter().position(|&x| x == b) < next.iter().position(|&x| x == a),
            "the used rule now comes first: {next:?}"
        );
        assert_eq!(start("s4"), start("s5"), "deterministic");
    }

    #[test]
    fn clip_reads_only_the_start_of_long_text() {
        let long = "word ".repeat(100_000);
        let got = clip(&long, 12);
        assert_eq!(
            got, "word word w…",
            "same cut as before: max - 1 characters"
        );
        assert_eq!(clip("a  b\n c", 10), "a b c");
        assert_eq!(clip("exactly10!", 10), "exactly10!");
    }
    use crate::anchor::resolve;
    use crate::gate::{Approval, write};
    use crate::model::{Kind, NewMemory};
    use crate::store::julian_now;

    fn add(store: &Store, kind: Kind, title: &str, body: &str, project: Option<&str>) -> i64 {
        let m = NewMemory {
            kind,
            title: title.into(),
            body: body.into(),
            project: project.map(Into::into),
            anchors: Vec::new(),
            source_key: None,
            aliases: Vec::new(),
        };
        write(store, &m, Approval::Explicit).unwrap().id()
    }

    fn policy(budget: u32, threshold: f64) -> Policy {
        Policy {
            budget,
            threshold,
            excerpt_chars: 400,
            min_concepts: 2,
        }
    }

    #[test]
    fn a_new_users_few_notes_are_injected_for_a_one_word_prompt() {
        let store = Store::open_in_memory().unwrap();
        let invoice = add(
            &store,
            Kind::Rule,
            "Invoice numbers are never reused",
            "a cancelled invoice keeps its number",
            None,
        );
        add(
            &store,
            Kind::Fact,
            "Staging deploys on push",
            "main only",
            None,
        );
        for prompt in ["invoice", "fatura", "laskun"] {
            let t = Trigger::Prompt(prompt);
            let got = build(
                &store,
                t,
                "/p",
                prompt,
                julian_now(),
                &Policy::default_for(t),
            )
            .unwrap()
            .unwrap_or_else(|| panic!("{prompt}: nothing injected"));
            assert_eq!(
                got.items.iter().map(|i| i.0).collect::<Vec<_>>(),
                vec![invoice]
            );
        }
        let t = Trigger::Prompt("thanks, looks good");
        assert_eq!(
            build(
                &store,
                t,
                "/p",
                "chat",
                julian_now(),
                &Policy::default_for(t)
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn empty_database_injects_nothing() {
        let store = Store::open_in_memory().unwrap();
        for t in [
            Trigger::SessionStart,
            Trigger::Prompt("anything at all"),
            Trigger::File("/x"),
        ] {
            let got = build(&store, t, "/p", "s", julian_now(), &Policy::default_for(t)).unwrap();
            assert_eq!(got, None);
        }
        assert_eq!(store.injection_count().unwrap(), 0);
    }

    #[test]
    fn session_start_respects_budget_puts_rules_first_and_logs() {
        let store = Store::open_in_memory().unwrap();
        let mut rules = Vec::new();
        for i in 0..50 {
            add(
                &store,
                Kind::Fact,
                &format!("fact {i}"),
                &"detail ".repeat(30),
                None,
            );
            rules.push(add(
                &store,
                Kind::Rule,
                &format!("rule {i}"),
                &"why ".repeat(30),
                None,
            ));
        }
        let inj = build(
            &store,
            Trigger::SessionStart,
            "/p",
            "s1",
            julian_now(),
            &policy(1500, 1.0),
        )
        .unwrap()
        .unwrap();
        assert!(inj.total_tokens <= 1500);
        assert!(estimate_tokens(&inj.text) <= inj.total_tokens);
        assert!(
            inj.items.iter().all(|(id, _)| rules.contains(id)),
            "rules outrank facts"
        );
        assert!(inj.text.starts_with(HEADER));
        assert_eq!(store.injection_count().unwrap(), inj.items.len() as i64);
    }

    #[test]
    fn prompt_injects_only_relevant_and_not_twice_per_session() {
        let store = Store::open_in_memory().unwrap();
        for i in 0..20 {
            add(
                &store,
                Kind::Fact,
                &format!("unrelated note {i}"),
                "kitchen printer paper",
                None,
            );
        }
        let id = add(
            &store,
            Kind::Rule,
            "Invoice numbers never reused",
            "Finnish invoice series must be continuous",
            None,
        );
        let now = julian_now();
        let p = policy(600, 3.0);
        let none = build(
            &store,
            Trigger::Prompt("deploy the website"),
            "/p",
            "s",
            now,
            &p,
        )
        .unwrap();
        assert_eq!(none, None, "nothing relevant, nothing injected");

        let inj = build(
            &store,
            Trigger::Prompt("why are invoice numbers continuous?"),
            "/p",
            "s",
            now,
            &p,
        )
        .unwrap()
        .unwrap();
        assert_eq!(inj.items.iter().map(|i| i.0).collect::<Vec<_>>(), vec![id]);
        let again = build(
            &store,
            Trigger::Prompt("invoice numbers continuous"),
            "/p",
            "s",
            now,
            &p,
        )
        .unwrap();
        assert_eq!(again, None, "already in this session's context");
        let other = build(
            &store,
            Trigger::Prompt("invoice numbers continuous"),
            "/p",
            "s2",
            now,
            &p,
        )
        .unwrap();
        assert!(other.is_some(), "a new session gets it again");
    }

    #[test]
    fn one_word_shared_by_chance_in_a_body_injects_nothing() {
        // A prompt about one thing shares one rare body word with a note
        // about another: that alone clears the relevance threshold, so the
        // prompt must match two of its concepts, or one in the title.
        let store = Store::open_in_memory().unwrap();
        for i in 0..60 {
            add(
                &store,
                Kind::Fact,
                &format!("filler {i}"),
                "kitchen paper",
                None,
            );
        }
        let laptop = add(&store, Kind::Fact, "New laptop", "Old paths gone", None);
        let titled = add(&store, Kind::Rule, "Rollback drills", "Monthly", None);
        let now = julian_now();
        let p = policy(600, 3.0);
        let scope = Scope::Project("/p".into());

        let prompt = "deploy timing paths";
        let hits = search::search(&store, prompt, &scope, now, 10).unwrap();
        let hit = hits.iter().find(|r| r.id == laptop).unwrap();
        assert!(hit.relevance >= p.threshold, "precondition: {hit:?}");
        assert_eq!((hit.matched, hit.matched_in_title), (1, 0));
        let inj = build(&store, Trigger::Prompt(prompt), "/p", "s1", now, &p).unwrap();
        assert_eq!(inj, None, "one body word of three is chance");

        let inj = build(
            &store,
            Trigger::Prompt("deploy rollback timing"),
            "/p",
            "s2",
            now,
            &p,
        )
        .unwrap()
        .unwrap();
        let ids: Vec<i64> = inj.items.iter().map(|i| i.0).collect();
        assert_eq!(ids, vec![titled], "one concept in the title is enough");

        let inj = build(&store, Trigger::Prompt("old paths"), "/p", "s3", now, &p)
            .unwrap()
            .unwrap();
        assert_eq!(
            inj.items[0].0, laptop,
            "two concepts in the body are enough"
        );
    }

    #[test]
    fn two_common_words_naming_a_note_inject_it_below_the_threshold() {
        // "acme" is in half the store, so its idf is low; "deploy" alone is
        // not rare either. Together they name one note.
        let store = Store::open_in_memory().unwrap();
        for i in 0..30 {
            add(
                &store,
                Kind::Fact,
                &format!("Acme note {i}"),
                "kitchen paper",
                None,
            );
        }
        for i in 0..8 {
            add(
                &store,
                Kind::Fact,
                &format!("Other {i}"),
                "deploy script logs",
                None,
            );
        }
        let id = add(
            &store,
            Kind::Rule,
            "Acme deploy is mine",
            "after the tests pass",
            None,
        );
        let now = julian_now();
        let p = policy(600, 3.0);
        let scope = Scope::Project("/p".into());
        let hit = search::search(&store, "acme deploy", &scope, now, 5).unwrap();
        let hit = hit.iter().find(|r| r.id == id).unwrap();
        assert!(hit.relevance < p.threshold, "precondition: {hit:?}");
        assert_eq!(hit.matched_in_title, 2);
        let inj = build(&store, Trigger::Prompt("acme deploy"), "/p", "s", now, &p)
            .unwrap()
            .unwrap();
        assert_eq!(inj.items[0].0, id);
    }

    #[test]
    fn a_request_made_only_of_chat_words_injects_nothing() {
        let store = Store::open_in_memory().unwrap();
        for i in 0..20 {
            add(
                &store,
                Kind::Fact,
                &format!("filler {i}"),
                "kitchen paper",
                None,
            );
        }
        add(
            &store,
            Kind::Rule,
            "Gereksiz kayıt yok",
            "Her düzeltme teşekkürler sonrası eklemesini yapar, güzel olmuş",
            None,
        );
        let p = policy(600, 3.0);
        for prompt in [
            "gereksiz not eklemesini de düzelt",
            "teşekkürler, güzel olmuş",
            "ok thanks, fix it",
        ] {
            let inj = build(
                &store,
                Trigger::Prompt(prompt),
                "/p",
                prompt,
                julian_now(),
                &p,
            )
            .unwrap();
            assert_eq!(inj, None, "{prompt}");
        }
    }

    #[test]
    fn file_trigger_flags_a_freshly_changed_source_as_suspect() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rates.rs");
        std::fs::write(&file, "const R: u32 = 1350;\n").unwrap();
        let store = Store::open_in_memory().unwrap();
        let new = NewMemory {
            kind: Kind::Fact,
            title: "Reduced VAT is 13.5".into(),
            body: "since 2026".into(),
            project: None,
            anchors: vec![resolve("rates.rs:1", dir.path()).unwrap()],
            source_key: None,
            aliases: Vec::new(),
        };
        let id = write(&store, &new, Approval::Explicit).unwrap().id();
        let path = new.anchors[0].path.clone().unwrap();

        std::fs::write(&file, "const R: u32 = 1400;\n").unwrap();
        let t = Trigger::File(&path);
        let inj = build(&store, t, "/p", "s", julian_now(), &Policy::default_for(t))
            .unwrap()
            .unwrap();
        assert_eq!(inj.items[0].0, id);
        assert!(inj.text.contains("SUSPECT: line 1 of"), "{}", inj.text);
        assert_eq!(store.get(id).unwrap().unwrap().status, Status::Suspect);

        let other = Trigger::File("/somewhere/else.rs");
        assert_eq!(
            build(
                &store,
                other,
                "/p",
                "s9",
                julian_now(),
                &Policy::default_for(other)
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn zero_budget_turns_a_hook_off() {
        let store = Store::open_in_memory().unwrap();
        add(&store, Kind::Rule, "r", "r", None);
        let got = build(
            &store,
            Trigger::SessionStart,
            "/p",
            "s",
            julian_now(),
            &policy(0, 0.0),
        )
        .unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn render_marks_suspect_and_skips_a_body_equal_to_the_title() {
        let store = Store::open_in_memory().unwrap();
        let id = add(&store, Kind::Rule, "Same text", "Same text", None);
        store
            .set_status(id, Status::Suspect, Some("lines 1-2 of x changed"))
            .unwrap();
        let m = store.get(id).unwrap().unwrap();
        assert_eq!(
            render(&m, 100),
            format!("- [rule #{id}, SUSPECT: lines 1-2 of x changed] Same text")
        );
    }

    #[test]
    fn session_start_renders_titles_only() {
        let store = Store::open_in_memory().unwrap();
        add(
            &store,
            Kind::Rule,
            "Never force-push main",
            "Because history is shared.",
            None,
        );
        let p = Policy::default_for(Trigger::SessionStart);
        let inj = build(&store, Trigger::SessionStart, "/p", "s", julian_now(), &p)
            .unwrap()
            .unwrap();
        assert!(
            inj.text.trim_end().ends_with("] Never force-push main"),
            "{}",
            inj.text
        );
        assert!(!inj.text.contains("history is shared"), "{}", inj.text);
    }

    #[test]
    fn clip_cuts_on_characters_not_bytes() {
        assert_eq!(clip("äää ööö", 5), "äää…");
        assert_eq!(clip("a\n  b", 10), "a b");
    }
}
