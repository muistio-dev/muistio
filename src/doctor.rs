//! `muistio doctor`: find memories that need a human decision.
//!
//! Nothing here changes the database. Doctor only lists:
//!
//! Similarity uses word sets: folded, cut to [`STEM`] characters, stopwords
//! and a few generic verbs removed.
//!
//! * **Contradiction candidates**: the titles clash (a word one title
//!   negates, as in "never rebase", "not UTC", "asla", "ei koskaan", the
//!   other title states) and the two are on the same topic (title or
//!   whole-text Jaccard at least [`TOPIC_JACCARD`], or anchored to
//!   overlapping lines of one file). Titles only, because bodies are full of
//!   examples and code (`ROUTE_NOT_FOUND`) that read as negations. A cheap
//!   lexical signal: it only flags, and a human decides (`muistio retire`,
//!   `muistio merge`, or `muistio keep-both`).
//! * **Near-duplicates**: no title clash, and whole-text Jaccard at least
//!   [`DUP_JACCARD`] or title Jaccard at least [`DUP_TITLE_JACCARD`]. Fix
//!   with `muistio merge <keep> <other>`.
//! * **Retirement candidates**: a memory whose anchored source is missing,
//!   or that has been suspect for more than `days` and was not injected in
//!   that time.
//!
//! A pair kept with `muistio keep-both` is left out (and counted) until
//! either memory's title or body changes.
//!
//! Only memories that can meet in one search are compared: the same project,
//! or one of them global. An event is not compared with anything: it is a
//! moment, not a statement. Retired memories are ignored.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use rusqlite::params;

use crate::lexicon::fold;
use crate::model::{AnchorState, Kind, Memory, Status};
use crate::search::is_stopword;
use crate::store::{ListFilter, Store};

/// Characters a word is cut to. Shorter than search's stem so `floats` and
/// `floating` meet.
pub const STEM: usize = 5;

/// Whole-text Jaccard at or above which two memories without a title clash
/// are near-duplicates. Tuned on `eval/synthetic`; see `tests/doctor.rs`.
pub const DUP_JACCARD: f64 = 0.2;

/// At or above this weighted Jaccard a pair is reported as a duplicate even
/// when the titles clash (with a note to check): that much shared text is
/// more often one rule worded twice, with the negation in different places,
/// than two rules that disagree. The synthetic contradictions share at most
/// 19%; a duplicate worded twice usually shares more.
pub const CLASH_DUP_JACCARD: f64 = 0.25;

/// Title Jaccard at or above which two memories without a title clash are
/// near-duplicates.
pub const DUP_TITLE_JACCARD: f64 = 0.5;

/// Jaccard (title or whole text) at or above which two memories share a
/// topic, for contradiction checks.
pub const TOPIC_JACCARD: f64 = 0.2;

/// Generic verbs that say nothing about a topic ("use", "make").
const GENERIC: &[&str] = &[
    "use", "used", "using", "make", "made", "get", "set", "run", "add", "keep", "take", "give",
    "work", "need", "want", "see", "show", "go", "goes", "come",
];

/// Negation words (folded). Most negate the words after them.
const NEGATIONS: &[&str] = &[
    // English
    "never", "not", "no", "dont", "don", "without", "instead", "avoid", "cannot", "nor",
    // Finnish
    "ei", "ala", "koskaan", "eika", "ilman", // Turkish
    "asla", "hicbir", "degil", "yok", "olmaz", "yasak",
];

/// Turkish negations that follow what they negate: "kopya yok" (no
/// copy), "doğru değil" (not right).
const NEGATES_BEFORE: &[&str] = &["degil", "yok", "olmaz", "yasak"];

/// How many following content words a negation covers.
const NEGATION_SPAN: usize = 2;

/// Content words of a text, in order: folded, stemmed, no stopwords. Short
/// words are kept when they contain a digit (`02`, `14`), so times compare.
pub fn words(text: &str) -> Vec<String> {
    crate::redact::searchable(text)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(fold)
        .filter(|w| {
            let n = w.chars().count();
            (n >= 3
                || (n >= 2 && w.chars().any(|c| c.is_ascii_digit()))
                || NEGATIONS.contains(&w.as_str()))
                && n <= 64
        })
        // A negation keeps its whole form: cut to the stem, `hicbir`,
        // `koskaan`, `without`, `instead` and `cannot` were never seen.
        .map(|w| {
            if is_negation(&w) {
                w
            } else {
                w.chars().take(STEM).collect()
            }
        })
        .collect()
}

/// Characters that end a clause in a title. A negation does not reach past
/// one: in "kahve, çay değil" only çay is negated.
const CLAUSE_ENDS: &[char] = &[
    ',', ';', '(', ')', '[', ']', '{', '}', '—', '–', '|', '!', '?',
];

/// Quote pairs whose content a title mentions rather than states, as in
/// "keeps the old \"tabs for indents\" setting".
const QUOTES: &[(char, char)] = &[('"', '"'), ('“', '”'), ('„', '“'), ('«', '»'), ('`', '`')];

/// The title without quoted spans: a quoted phrase is mentioned, so it
/// neither states nor negates anything. An unclosed quote is kept as text.
fn unquoted(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut rest = title;
    'outer: while let Some((i, c)) = rest
        .char_indices()
        .find(|(_, c)| QUOTES.iter().any(|q| q.0 == *c))
    {
        for &(open, close) in QUOTES.iter().filter(|q| q.0 == c) {
            let after = &rest[i + open.len_utf8()..];
            if let Some(j) = after.find(close) {
                out.push_str(&rest[..i]);
                out.push(' ');
                rest = &after[j + close.len_utf8()..];
                continue 'outer;
            }
        }
        out.push_str(&rest[..i + c.len_utf8()]);
        rest = &rest[i + c.len_utf8()..];
    }
    out.push_str(rest);
    out
}

/// Words a title negates and words it states, clause by clause, quoted
/// spans left out.
fn title_polarity(title: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut negated = BTreeSet::new();
    let mut stated = BTreeSet::new();
    let mut before: BTreeSet<String> = BTreeSet::new();
    for clause in unquoted(title).split(CLAUSE_ENDS) {
        let (mut n, s) = polarity(&words(clause));
        // A contrast, not a refusal: "advisory locks, not a lock table" is
        // about locks. A word stated in this clause or the one just before
        // is set against something else, so the negation does not refuse
        // it. ("Run at 03:30, not 02:00, because 02:00 collided" still
        // refuses 02:00: it is stated only after.)
        let near: BTreeSet<String> = before
            .iter()
            .chain(s.iter())
            .map(|w| singular(w).to_string())
            .collect();
        n.retain(|w| !near.contains(singular(w)));
        negated.extend(n);
        stated.extend(s.iter().cloned());
        if !s.is_empty() {
            before = s;
        }
    }
    (negated, stated)
}

/// A stem without a plural `s`, so `lock` and `locks` (cut to five
/// characters, `locks`) are one word when a title is checked against itself.
fn singular(w: &str) -> &str {
    match w.strip_suffix('s') {
        Some(base) if base.chars().count() >= 3 => base,
        _ => w,
    }
}

/// Numbered work items a title names: letters, a dash or underscore,
/// then a number, as in `QA-6` or `OPS_59`, as (prefix, number), folded.
/// A version (`v17`), a step (`S5`), a hash or `i18n` is not an item: two
/// notes on v17 and v18 can be one note left stale.
fn numbered(title: &str) -> BTreeSet<(String, String)> {
    title
        .split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
        .filter_map(|t| {
            let t = fold(t.trim_matches(|c: char| c == '-' || c == '_'));
            let (prefix, number) = t.split_once(['-', '_'])?;
            (prefix.chars().count() >= 2
                && prefix.chars().all(char::is_alphabetic)
                && !number.is_empty()
                && number.chars().all(|c| c.is_ascii_digit()))
            .then(|| (prefix.to_string(), number.to_string()))
        })
        .collect()
}

/// Two items of one series: the titles name the same kind of item with
/// different numbers (QA-2 and QA-3) and neither names the other's. Text
/// they share is the series' own wording, not one note written twice.
fn siblings(a: &BTreeSet<(String, String)>, b: &BTreeSet<(String, String)>) -> bool {
    a.is_disjoint(b)
        && a.iter()
            .any(|(p, n)| b.iter().any(|(q, m)| p == q && n != m))
}

/// Text for the word set: `[[name]]` links name another note, so two notes
/// linking the same one do not look alike for it.
fn without_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("[[") {
        match rest[i + 2..].find("]]") {
            Some(j) if !rest[i + 2..i + 2 + j].contains('\n') => {
                out.push_str(&rest[..i]);
                out.push(' ');
                rest = &rest[i + 2 + j + 2..];
            }
            _ => {
                out.push_str(&rest[..i + 2]);
                rest = &rest[i + 2..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn is_negation(w: &str) -> bool {
    NEGATIONS.contains(&w)
}

fn is_noise(w: &str) -> bool {
    static GENERIC_STEMS: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        GENERIC
            .iter()
            .map(|g| g.chars().take(STEM).collect())
            .collect()
    });
    is_stopword(w) || GENERIC_STEMS.iter().any(|g| g == w)
}

/// The word set used for similarity: content words without negations.
fn word_set(words: &[String]) -> BTreeSet<String> {
    words
        .iter()
        .filter(|w| !is_negation(w) && !is_noise(w))
        .cloned()
        .collect()
}

/// Words a text negates, and words it states outside any negation.
fn polarity(words: &[String]) -> (BTreeSet<String>, BTreeSet<String>) {
    // (word, negated) for content words, in order.
    let mut seq: Vec<(String, bool)> = Vec::new();
    let mut left = 0;
    for w in words {
        if is_negation(w) {
            if NEGATES_BEFORE.contains(&w.as_str()) {
                for item in seq.iter_mut().rev().take(NEGATION_SPAN) {
                    item.1 = true;
                }
            } else {
                left = NEGATION_SPAN;
            }
            continue;
        }
        if is_noise(w) {
            continue;
        }
        seq.push((w.clone(), left > 0));
        left = left.saturating_sub(1);
    }
    let mut negated = BTreeSet::new();
    let mut stated = BTreeSet::new();
    for (w, neg) in seq {
        if neg {
            negated.insert(w);
        } else {
            stated.insert(w);
        }
    }
    (negated, stated)
}

/// Jaccard similarity where each word weighs its inverse document
/// frequency: words every note in a project uses count little.
pub fn weighted_jaccard(
    a: &BTreeSet<String>,
    b: &BTreeSet<String>,
    idf: &HashMap<&str, f64>,
) -> f64 {
    let w = |x: &String| idf.get(x.as_str()).copied().unwrap_or(0.0);
    let shared: f64 = a.intersection(b).map(w).sum();
    let union: f64 = a.union(b).map(w).sum();
    if union > 0.0 { shared / union } else { 0.0 }
}

/// [`weighted_jaccard`] on word ids: `a` and `b` sorted, `weight` by id,
/// `total_a` and `total_b` the weight of each whole set. A merge of two
/// integer lists instead of hashing every word of both notes for every
/// pair: on a few hundred notes with long bodies, hashing made doctor take
/// seconds.
fn weighted_jaccard_ids(a: &[u32], b: &[u32], weight: &[f64], total_a: f64, total_b: f64) -> f64 {
    let (mut i, mut j, mut shared) = (0, 0, 0.0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                shared += weight[a[i] as usize];
                i += 1;
                j += 1;
            }
        }
    }
    let union = total_a + total_b - shared;
    if union > 0.0 { shared / union } else { 0.0 }
}

pub fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    inter as f64 / (a.len() + b.len() - inter) as f64
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub a: i64,
    pub b: i64,
    pub similarity: f64,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub id: i64,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Findings {
    pub duplicates: Vec<Pair>,
    pub contradictions: Vec<Pair>,
    pub retire: Vec<Candidate>,
    /// Pairs left out because someone checked them and kept both
    /// (`muistio keep-both`), and neither changed since.
    pub kept: usize,
}

/// What `keep-both` records of a pair: a hash of both memories' titles
/// and bodies, the lower id first. A pair kept is listed again once this
/// changes.
pub fn fingerprint(a: &Memory, b: &Memory) -> String {
    let (lo, hi) = if a.id < b.id { (a, b) } else { (b, a) };
    crate::sync::hash_hex(
        format!("{}\0{}\0{}\0{}", lo.title, lo.body, hi.title, hi.body).as_bytes(),
    )
}

struct Doc {
    m: Memory,
    set: BTreeSet<String>,
    title: BTreeSet<String>,
    negated: BTreeSet<String>,
    stated: BTreeSet<String>,
    items: BTreeSet<(String, String)>,
}

/// Words one title negates that the other states (not negated in both).
fn title_clash(a: &Doc, b: &Doc) -> Vec<String> {
    let mut clash: Vec<String> = a
        .negated
        .intersection(&b.stated)
        .chain(b.negated.intersection(&a.stated))
        .filter(|w| !(a.negated.contains(*w) && b.negated.contains(*w)))
        .cloned()
        .collect();
    clash.sort();
    clash.dedup();
    clash
}

fn comparable(a: &Memory, b: &Memory) -> bool {
    // An event is a moment, not a statement: nothing to merge and nothing
    // to contradict. Two events paired by the thousand after an import
    // from claude-mem, and an event beside the rule it records ("rule X
    // saved") was listed as that rule's duplicate, dozens of times.
    a.kind != Kind::Event
        && b.kind != Kind::Event
        && (a.project.is_none() || b.project.is_none() || a.project == b.project)
}

/// Overlapping line spans (or whole files) of the same file.
fn same_anchor(a: &Memory, b: &Memory) -> Option<String> {
    for x in &a.anchors {
        for y in &b.anchors {
            if x.path.is_none() || x.path != y.path {
                continue;
            }
            let overlap = match (x.line_start, x.line_end, y.line_start, y.line_end) {
                (Some(s1), Some(e1), Some(s2), Some(e2)) => s1 <= e2 && s2 <= e1,
                _ => true,
            };
            if overlap {
                return Some(x.target.clone());
            }
        }
    }
    None
}

/// Analyse every active or suspect memory.
pub fn analyse(store: &Store, now: f64, days: f64) -> Result<Findings> {
    let memories = store.list(&ListFilter {
        limit: usize::MAX >> 1,
        ..ListFilter::default()
    })?;
    let docs: Vec<Doc> = memories
        .into_iter()
        .map(|m| {
            let (negated, stated) = title_polarity(&m.title);
            Doc {
                set: word_set(&words(&without_links(&format!("{}\n{}", m.title, m.body)))),
                title: word_set(&words(&m.title)),
                negated,
                stated,
                items: numbered(&m.title),
                m,
            }
        })
        .collect();

    // Candidate pairs: share at least two words that are not everywhere.
    // Events (an import brings thousands) are never in a pair, and the
    // cutoff for a common word counts only the other notes, so a pile of
    // events neither costs a pass over pairs nor pushes a duplicate pair
    // of rules past the cutoff.
    let mut postings: HashMap<&str, (Vec<usize>, Vec<usize>)> = HashMap::new();
    for (i, d) in docs.iter().enumerate() {
        for w in &d.set {
            let (notes, events) = postings.entry(w.as_str()).or_default();
            if d.m.kind == Kind::Event {
                events.push(i);
            } else {
                notes.push(i);
            }
        }
    }
    // How rare a word is, among the notes only: events are in no pair, so
    // they weigh nothing either. Counted with them, thousands of imported
    // events made every word rare alike, and long notes that had never
    // been a pair became duplicates after a claude-mem import.
    let n = docs
        .iter()
        .filter(|d| d.m.kind != Kind::Event)
        .count()
        .max(1) as f64;
    let idf: HashMap<&str, f64> = postings
        .iter()
        .map(|(w, (notes, _))| {
            let df = notes.len().max(1) as f64;
            (*w, (n / df).ln().max(0.0) + 0.01)
        })
        .collect();
    // Each word as a number, each note as its sorted numbers and their
    // total weight, for [`weighted_jaccard_ids`].
    let mut id_of: HashMap<&str, u32> = HashMap::with_capacity(idf.len());
    let mut weight: Vec<f64> = Vec::with_capacity(idf.len());
    for (w, x) in &idf {
        id_of.insert(w, weight.len() as u32);
        weight.push(*x);
    }
    let ids: Vec<Vec<u32>> = docs
        .iter()
        .map(|d| {
            let mut v: Vec<u32> = d.set.iter().map(|w| id_of[w.as_str()]).collect();
            v.sort_unstable();
            v
        })
        .collect();
    let totals: Vec<f64> = ids
        .iter()
        .map(|v| v.iter().map(|&i| weight[i as usize]).sum())
        .collect();
    // Words in more than this many notes say little about duplication, and
    // would make the pair count quadratic on big stores.
    let notes = docs.iter().filter(|d| d.m.kind != Kind::Event).count();
    let common = (notes / 10).clamp(20, 50);
    let mut shared: HashMap<(usize, usize), usize> = HashMap::new();
    let mut pair = |i: usize, j: usize| *shared.entry((i.min(j), i.max(j))).or_default() += 1;
    for (notes, _) in postings.values().filter(|(l, _)| l.len() <= common) {
        for (x, &i) in notes.iter().enumerate() {
            for &j in &notes[x + 1..] {
                pair(i, j);
            }
        }
    }
    let mut pairs: BTreeSet<(usize, usize)> = shared
        .into_iter()
        .filter(|&(_, n)| n >= 2)
        .map(|(p, _)| p)
        .collect();
    // Memories anchored to the same file are always compared.
    let mut by_path: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    // Events are never in a pair (`comparable`), so they are left out
    // here: many events anchored to one file would otherwise make this
    // quadratic.
    for (i, d) in docs
        .iter()
        .enumerate()
        .filter(|(_, d)| d.m.kind != Kind::Event)
    {
        for a in &d.m.anchors {
            if let Some(p) = a.path.as_deref() {
                by_path.entry(p).or_default().push(i);
            }
        }
    }
    for list in by_path.values() {
        for (x, &i) in list.iter().enumerate() {
            for &j in &list[x + 1..] {
                if i != j && comparable(&docs[i].m, &docs[j].m) {
                    pairs.insert((i.min(j), i.max(j)));
                }
            }
        }
    }

    let kept: HashMap<(i64, i64), (String, String)> = store
        .kept_pairs()?
        .into_iter()
        .map(|(a, b, fp, at)| ((a, b), (fp, at)))
        .collect();
    let mut f = Findings::default();
    for (i, j) in pairs {
        let (a, b) = (&docs[i], &docs[j]);
        if !comparable(&a.m, &b.m) {
            continue;
        }
        let sim = weighted_jaccard_ids(&ids[i], &ids[j], &weight, totals[i], totals[j]);
        let tsim = jaccard(&a.title, &b.title);
        let (lo, hi) = if a.m.id < b.m.id { (a, b) } else { (b, a) };
        // Checked and kept: left out while both read as they did then.
        let (hidden, rekept) = match kept.get(&(lo.m.id, hi.m.id)) {
            Some((fp, _)) if *fp == fingerprint(&lo.m, &hi.m) => (true, None),
            Some((_, at)) => (
                false,
                Some(format!(
                    "; kept as two on {}, changed since",
                    at.get(..10).unwrap_or(at)
                )),
            ),
            None => (false, None),
        };
        let clash = title_clash(a, b);
        let similar =
            (sim >= DUP_JACCARD || tsim >= DUP_TITLE_JACCARD) && !siblings(&a.items, &b.items);
        if clash.is_empty() || sim >= CLASH_DUP_JACCARD {
            if similar && hidden {
                f.kept += 1;
            } else if similar {
                let mut reason = format!(
                    "{:.0}% of weighted words, {:.0}% of title words shared",
                    sim * 100.0,
                    tsim * 100.0
                );
                if !clash.is_empty() {
                    reason.push_str(&format!(
                        "; titles differ in negation ({}), check it is not a contradiction",
                        clash.join(", ")
                    ));
                }
                reason.push_str(rekept.as_deref().unwrap_or(""));
                f.duplicates.push(Pair {
                    a: lo.m.id,
                    b: hi.m.id,
                    similarity: sim.max(tsim),
                    reason,
                });
            }
            continue;
        }
        let anchor = same_anchor(&a.m, &b.m);
        if sim.max(tsim) < TOPIC_JACCARD && anchor.is_none() {
            continue;
        }
        if hidden {
            f.kept += 1;
            continue;
        }
        let mut reason = format!(
            "{:.0}% of weighted words shared; one title negates what the other states: {}",
            sim * 100.0,
            clash.join(", ")
        );
        if let Some(t) = anchor {
            reason.push_str(&format!("; both anchored to {t}"));
        }
        reason.push_str(rekept.as_deref().unwrap_or(""));
        f.contradictions.push(Pair {
            a: lo.m.id,
            b: hi.m.id,
            similarity: sim.max(tsim),
            reason,
        });
    }
    let by_score = |x: &Pair, y: &Pair| {
        y.similarity
            .total_cmp(&x.similarity)
            .then(x.a.cmp(&y.a))
            .then(x.b.cmp(&y.b))
    };
    f.duplicates.sort_by(by_score);
    f.contradictions.sort_by(by_score);
    f.retire = retirement_candidates(store, &docs, now, days)?;
    Ok(f)
}

fn retirement_candidates(
    store: &Store,
    docs: &[Doc],
    now: f64,
    days: f64,
) -> Result<Vec<Candidate>> {
    let mut out = Vec::new();
    let mut last_injected = store.connection().prepare_cached(
        "SELECT ?2 - julianday(max(a)) FROM (SELECT max(at) AS a FROM injection_log \
             WHERE memory_id = ?1 UNION ALL \
             SELECT last_at FROM injection_summary WHERE memory_id = ?1)",
    )?;
    for d in docs {
        let m = &d.m;
        let missing: Vec<&str> = m
            .anchors
            .iter()
            .filter(|a| a.state == AnchorState::Missing)
            .map(|a| a.target.as_str())
            .collect();
        if m.status == Status::Suspect && !missing.is_empty() {
            out.push(Candidate {
                id: m.id,
                reason: format!("source missing: {}", missing.join(", ")),
            });
            continue;
        }
        if m.status != Status::Suspect {
            continue;
        }
        // Suspect since the last time any broken anchor still matched.
        let since = m
            .anchors
            .iter()
            .filter(|a| a.state.is_broken())
            .map(|a| a.verified_at.as_str())
            .max();
        let Some(since) = since else { continue };
        let age: f64 = store.connection().query_row(
            "SELECT ?1 - julianday(?2)",
            params![now, since],
            |r| r.get(0),
        )?;
        if age <= days {
            continue;
        }
        let idle: Option<f64> = last_injected.query_row(params![m.id, now], |r| r.get(0))?;
        if idle.is_none_or(|i| i > days) {
            out.push(Candidate {
                id: m.id,
                reason: format!(
                    "suspect for {age:.0} days, {}",
                    match idle {
                        None => "never injected".to_string(),
                        Some(i) => format!("last injected {i:.0} days ago"),
                    }
                ),
            });
        }
    }
    out.sort_by_key(|c| c.id);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(t: &str) -> BTreeSet<String> {
        word_set(&words(t))
    }

    #[test]
    fn word_ids_give_the_same_similarity_as_words() {
        let texts = [
            "Backups run nightly at two, to the offsite bucket",
            "Nightly backups go to the offsite bucket at three now",
            "Invoices print the net sum and the tax beside it",
            "",
        ];
        let sets: Vec<BTreeSet<String>> = texts.iter().map(|t| set(t)).collect();
        let mut idf: HashMap<&str, f64> = HashMap::new();
        for (k, w) in sets.iter().flatten().enumerate() {
            idf.insert(w.as_str(), 0.01 + (k % 7) as f64 * 0.3);
        }
        let mut id_of: HashMap<&str, u32> = HashMap::new();
        let mut weight = Vec::new();
        for (w, x) in &idf {
            id_of.insert(w, weight.len() as u32);
            weight.push(*x);
        }
        let ids: Vec<Vec<u32>> = sets
            .iter()
            .map(|s| {
                let mut v: Vec<u32> = s.iter().map(|w| id_of[w.as_str()]).collect();
                v.sort_unstable();
                v
            })
            .collect();
        let total = |v: &Vec<u32>| v.iter().map(|&i| weight[i as usize]).sum::<f64>();
        for a in 0..sets.len() {
            for b in 0..sets.len() {
                let slow = weighted_jaccard(&sets[a], &sets[b], &idf);
                let fast =
                    weighted_jaccard_ids(&ids[a], &ids[b], &weight, total(&ids[a]), total(&ids[b]));
                assert!((slow - fast).abs() < 1e-9, "{a} {b}: {slow} vs {fast}");
            }
        }
    }

    #[test]
    fn words_fold_stem_and_keep_times() {
        assert_eq!(
            words("Backups run at 02:00, not Päivämäärä"),
            vec!["backu", "run", "02", "00", "not", "paiva"]
        );
        assert_eq!(
            words("Deploy key [REDACTED:github-token]"),
            vec!["deplo", "key"],
            "two notes sharing only placeholders are not alike"
        );
    }

    #[test]
    fn negation_covers_the_next_few_content_words() {
        let (neg, stated) = polarity(&words(
            "Merge with merge commits; never rebase shared branches",
        ));
        assert!(neg.contains("rebas") && neg.contains("share"));
        assert!(stated.contains("merge") && !stated.contains("rebas"));
    }

    #[test]
    fn turkish_yok_and_degil_negate_the_words_before_them() {
        let (neg, stated) = polarity(&words("Geçici çözüm yok; kök neden düzeltilir"));
        assert!(neg.contains("gecic") && neg.contains("cozum"), "{neg:?}");
        assert!(stated.contains("duzel"), "{stated:?}");
    }

    #[test]
    fn long_negations_are_not_cut_to_the_stem() {
        for (text, word) in [
            ("Hiçbir kahve tatlı olmaz", "kahve"),
            ("Ei koskaan käsin kirjattu", "kasin"),
            ("Deploy without staging", "stagi"),
        ] {
            let (neg, _) = polarity(&words(text));
            assert!(neg.contains(word), "{text}: {neg:?}");
        }
    }

    #[test]
    fn a_negation_stops_at_the_end_of_its_clause() {
        let (neg, stated) = title_polarity("Menüde adı kahve, çay değil");
        assert!(neg.contains("cay"), "{neg:?}");
        assert!(
            stated.contains("kahve") && !neg.contains("kahve"),
            "{neg:?}"
        );
        let (neg, stated) = title_polarity("Never squash, rebase instead");
        assert!(neg.contains("squas") && stated.contains("rebas"), "{neg:?}");
    }

    #[test]
    fn a_word_the_title_also_states_is_contrasted_not_negated() {
        let (neg, stated) =
            title_polarity("Use Postgres advisory locks for migrations, not a lock table");
        assert!(stated.contains("locks"), "{stated:?}");
        assert!(!neg.contains("lock") && neg.contains("table"), "{neg:?}");
        let (neg, _) = title_polarity("Cache responses, never cache errors");
        assert!(!neg.contains("cache") && neg.contains("error"), "{neg:?}");
        let (neg, _) = title_polarity("Never retry webhooks on our side");
        assert!(neg.contains("retry"), "an outright refusal stays: {neg:?}");
    }

    #[test]
    fn quoted_text_in_a_title_is_mentioned_not_stated() {
        assert_eq!(
            unquoted("replaces the \"tabs, never spaces\" rule"),
            "replaces the   rule"
        );
        assert_eq!(
            unquoted("a “quoted” `code` «x» word")
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["a", "word"]
        );
        assert_eq!(unquoted("an \"unclosed quote"), "an \"unclosed quote");
        let (neg, stated) = title_polarity("Use spaces; replaces the old \"never spaces\" rule");
        assert!(neg.is_empty() && stated.contains("space"), "{neg:?}");
    }

    #[test]
    fn numbered_items_are_prefix_and_number() {
        let items = numbered("QA-6 i18n done, OPS_59 S5 next @ 4c1e9aa v17 x-1");
        let want: BTreeSet<(String, String)> = [("qa", "6"), ("ops", "59")]
            .iter()
            .map(|(p, n)| (p.to_string(), n.to_string()))
            .collect();
        assert_eq!(items, want);
        assert!(siblings(&numbered("QA-2 export"), &numbered("QA-3 export")));
        assert!(!siblings(
            &numbered("QA-2 export"),
            &numbered("QA-2 export again")
        ));
        assert!(!siblings(
            &numbered("QA-2 export"),
            &numbered("OPS-3 export")
        ));
        assert!(!siblings(&numbered("@ 4c1e9aa"), &numbered("@ 7d20b3f")));
        assert!(!siblings(&numbered("schema v17"), &numbered("schema v18")));
    }

    #[test]
    fn links_are_left_out_of_the_word_set() {
        assert_eq!(without_links("see [[a-note]] and [[b]]."), "see   and  .");
        assert_eq!(without_links("open [[ only"), "open [[ only");
    }

    #[test]
    fn jaccard_bounds() {
        assert_eq!(jaccard(&set("alpha beta"), &set("alpha beta")), 1.0);
        assert_eq!(jaccard(&set("alpha"), &set("gamma")), 0.0);
        assert_eq!(jaccard(&BTreeSet::new(), &BTreeSet::new()), 0.0);
    }
}
