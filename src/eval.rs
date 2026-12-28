//! `muistio eval`: measure retrieval quality on a set of cases.
//!
//! An eval file is JSON:
//!
//! ```json
//! {
//!   "corpus": "corpus",
//!   "anchors": { "money-rule": ["src/money.rs:1-2"] },
//!   "k": 5,
//!   "thresholds": { "min_recall": 0.85, "min_precision": 0.5, "max_forbidden": 0,
//!                   "max_silent_failures": 0, "max_p95_ms": 20 },
//!   "cases": [
//!     { "id": "money", "hook": "UserPromptSubmit", "prompt": "how do we store money?",
//!       "expect": ["money-rule"], "forbid": ["coffee-machine"] },
//!     { "id": "chat", "hook": "UserPromptSubmit", "prompt": "write a haiku", "silent": true },
//!     { "id": "vat", "hook": "search", "prompt": "VAT", "expect": ["alv-note"] },
//!     { "id": "edit", "hook": "PreToolUse", "file": "src/money.rs", "expect": ["money-rule"] },
//!     { "id": "start", "hook": "SessionStart", "expect": ["core-rule"] }
//!   ]
//! }
//! ```
//!
//! * **Source.** With `corpus` (a Claude Code auto-memory style directory,
//!   relative to the eval file), the notes are loaded into a fresh in-memory
//!   database, with the optional extra `anchors` (paths relative to the eval
//!   file). Without it, the cases run against an in-memory **copy** of the
//!   database (`--db`): evaluation never changes the real database, not even
//!   its injection log. `background` (directories relative to the eval
//!   file) adds more notes to the corpus, unindexed, so a small set can be
//!   measured against a store of realistic size; file names must not repeat.
//! * **Keys** name memories: a `source_key` (`claude-memory:note.md`), the
//!   note's file name with or without `.md`, or `#<id>`. An unknown key is an
//!   error, so a typo cannot silently score zero.
//! * **Hooks** run exactly as Claude Code would trigger them, with the
//!   default budgets and thresholds and a fresh session per case; `search`
//!   takes the top `k` of a plain search. `cwd` (relative to the eval file,
//!   default its directory) picks the project.
//!
//! Metrics:
//!
//! * **recall** = expected memories retrieved / expected memories, over every
//!   case with `expect` (for `search`: within the top `k`).
//! * **precision** = injected memories that were expected / injected
//!   memories, over hook cases only (search always returns up to `k`).
//!   Strict: a relevant memory the case did not list counts against it.
//! * **forbidden**: retrieved memories a case listed in `forbid`.
//! * **silent failures**: `silent` cases where anything was injected.
//! * **tokens**: injected tokens per hook call (estimated as in the hooks).
//! * **latency**: in-process time per case (search or build + cheap verify +
//!   log), without process start; `tests/latency.rs` measures whole hooks.
//!
//! The command exits 1 when a threshold is not met, so it can gate CI.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::anchor;
use crate::gate::{self, Approval};
use crate::import::{SOURCE_PREFIX, note_to_memory};
use crate::inject::{self, Policy, Trigger};
use crate::model::Scope;
use crate::paths::{detect_project, normalize_path};
use crate::search;
use crate::store::{Store, julian_now};

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Thresholds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_recall: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_precision: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_forbidden: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_silent_failures: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_p95_ms: Option<f64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    /// SessionStart | UserPromptSubmit | PreToolUse | search
    pub hook: String,
    #[serde(default, alias = "query")]
    pub prompt: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub expect: Vec<String>,
    #[serde(default)]
    pub forbid: Vec<String>,
    /// Nothing at all may be injected.
    #[serde(default)]
    pub silent: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalFile {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub corpus: Option<String>,
    /// More corpus directories (relative to the eval file), loaded after
    /// `corpus` without index order or labels.
    #[serde(default)]
    pub background: Vec<String>,
    /// Project the corpus memories belong to (relative to the eval file);
    /// default: global.
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub anchors: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub k: Option<usize>,
    #[serde(default)]
    pub thresholds: Thresholds,
    pub cases: Vec<Case>,
}

impl EvalFile {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        serde_json::from_str(&text)
            .with_context(|| format!("{} is not a valid eval file", path.display()))
    }
}

/// Default number of search results considered by `search` cases.
pub const DEFAULT_K: usize = 5;

const HOOKS: &[&str] = &["SessionStart", "UserPromptSubmit", "PreToolUse", "search"];

/// Add every note of `dir` to `store`, as `muistio import` would but
/// without index order or labels. A file name already in the store is an
/// error: keys name notes by file name.
pub fn add_background(store: &Store, dir: &Path, project: Option<&str>) -> Result<()> {
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .with_context(|| format!("cannot read background {}", dir.display()))?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".md") && n != "MEMORY.md")
        .collect();
    files.sort();
    for file in &files {
        let key = format!("{SOURCE_PREFIX}{file}");
        let taken: i64 = store.connection().query_row(
            "SELECT count(*) FROM memory WHERE source_key = ?1",
            [&key],
            |r| r.get(0),
        )?;
        if taken > 0 {
            bail!("background note {file} is already in the corpus");
        }
        let text = std::fs::read_to_string(dir.join(file))
            .with_context(|| format!("cannot read {file}"))?;
        let (new, _, _) = note_to_memory(file, &text, project)
            .map_err(|e| anyhow::anyhow!("background note {file}: {e}"))?;
        gate::write(store, &new, Approval::Explicit)?;
    }
    Ok(())
}

/// Load a corpus directory into a fresh in-memory store, adding `anchors`
/// (relative to `base`) to the named notes.
pub fn load_corpus(
    dir: &Path,
    base: &Path,
    project: Option<&str>,
    anchors: &BTreeMap<String, Vec<String>>,
) -> Result<Store> {
    let store = Store::open_in_memory()?;
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .with_context(|| format!("cannot read corpus {}", dir.display()))?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".md") && n != "MEMORY.md")
        .collect();
    // As `muistio import` does: index order, index labels as aliases, and
    // index positions, so session start is measured as installed.
    let index = std::fs::read_to_string(dir.join("MEMORY.md")).unwrap_or_default();
    let linked = crate::import::index_targets(&index);
    let labels = crate::import::index_labels(&index);
    let position = |f: &String| linked.iter().position(|l| l == f);
    files.sort_by(|a, b| {
        position(a)
            .unwrap_or(usize::MAX)
            .cmp(&position(b).unwrap_or(usize::MAX))
            .then_with(|| a.cmp(b))
    });
    let mut used = 0;
    for file in &files {
        let text = std::fs::read_to_string(dir.join(file))
            .with_context(|| format!("cannot read {file}"))?;
        let (mut new, _, _) = note_to_memory(file, &text, project)
            .map_err(|e| anyhow::anyhow!("corpus note {file}: {e}"))?;
        let stem = file.trim_end_matches(".md");
        if let Some(specs) = anchors.get(stem).or_else(|| anchors.get(file.as_str())) {
            used += 1;
            for spec in specs {
                new.anchors.push(anchor::resolve(spec, base)?);
            }
        }
        if let Some(label) = labels.get(file) {
            new.aliases = crate::store::union_aliases(
                &new.aliases,
                std::slice::from_ref(label),
                gate::MAX_ALIASES,
            );
        }
        gate::write(&store, &new, Approval::Explicit)?;
    }
    let positions = files
        .iter()
        .map(|f| {
            let key = format!("{SOURCE_PREFIX}{f}");
            (key, position(f).map(|p| p as i64))
        })
        .collect();
    store.set_index_positions(&positions)?;
    if used != anchors.len() {
        bail!("`anchors` names notes that are not in the corpus");
    }
    Ok(store)
}

/// Resolves eval keys to memory ids.
pub struct Keys {
    by_key: HashMap<String, i64>,
    ids: std::collections::HashSet<i64>,
    names: HashMap<i64, String>,
}

impl Keys {
    pub fn new(store: &Store) -> Result<Self> {
        let mut stmt = store
            .connection()
            .prepare("SELECT id, source_key FROM memory")?;
        let rows: Vec<(i64, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut by_key = HashMap::new();
        let mut names = HashMap::new();
        let mut ids = std::collections::HashSet::new();
        for (id, key) in rows {
            ids.insert(id);
            if let Some(key) = key {
                let short = key
                    .strip_prefix(SOURCE_PREFIX)
                    .map(|f| f.trim_end_matches(".md").to_string());
                if let Some(short) = &short {
                    by_key.insert(short.clone(), id);
                    by_key.insert(format!("{short}.md"), id);
                }
                names.insert(id, short.unwrap_or_else(|| key.clone()));
                by_key.insert(key, id);
            }
        }
        Ok(Self { by_key, ids, names })
    }

    pub fn resolve(&self, key: &str) -> Result<i64> {
        if let Some(n) = key.strip_prefix('#').and_then(|n| n.parse::<i64>().ok())
            && self.ids.contains(&n)
        {
            return Ok(n);
        }
        self.by_key
            .get(key)
            .copied()
            .with_context(|| format!("no memory with key '{key}'"))
    }

    /// A readable name for an id: its key, else `#id`.
    pub fn name(&self, id: i64) -> String {
        self.names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("#{id}"))
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CaseResult {
    pub id: String,
    pub hook: String,
    pub retrieved: Vec<String>,
    pub missing: Vec<String>,
    pub forbidden: Vec<String>,
    pub silent_failure: bool,
    pub tokens: u32,
    pub ms: f64,
    pub passed: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct GroupStats {
    pub hook: String,
    pub cases: usize,
    pub passed: usize,
    pub expected: usize,
    pub found: usize,
    pub retrieved: usize,
    pub retrieved_expected: usize,
    pub forbidden: usize,
    pub silent_failures: usize,
    pub recall: Option<f64>,
    pub precision: Option<f64>,
    pub avg_tokens: f64,
    pub max_tokens: u32,
    pub p50_ms: f64,
    pub p95_ms: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct EvalReport {
    pub k: usize,
    pub memories: i64,
    pub groups: Vec<GroupStats>,
    pub total: GroupStats,
    pub cases: Vec<CaseResult>,
    pub thresholds: Thresholds,
    /// Human-readable threshold failures; empty means the eval passed.
    pub failures: Vec<String>,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() as f64 - 1.0) * p).round() as usize]
}

fn ratio(a: usize, b: usize) -> Option<f64> {
    (b > 0).then_some(a as f64 / b as f64)
}

fn group(hook: &str, results: &[&CaseResult], expected: &[usize], found: &[usize]) -> GroupStats {
    let mut g = GroupStats {
        hook: hook.to_string(),
        cases: results.len(),
        ..GroupStats::default()
    };
    let is_hook = hook != "search";
    let mut ms: Vec<f64> = Vec::new();
    let mut tokens: Vec<u32> = Vec::new();
    for (i, r) in results.iter().enumerate() {
        g.passed += usize::from(r.passed);
        g.expected += expected[i];
        g.found += found[i];
        g.forbidden += r.forbidden.len();
        g.silent_failures += usize::from(r.silent_failure);
        if is_hook {
            g.retrieved += r.retrieved.len();
            g.retrieved_expected += found[i];
            tokens.push(r.tokens);
        }
        ms.push(r.ms);
    }
    g.recall = ratio(g.found, g.expected);
    g.precision = if is_hook {
        ratio(g.retrieved_expected, g.retrieved)
    } else {
        None
    };
    if !tokens.is_empty() {
        g.avg_tokens = tokens.iter().map(|&t| f64::from(t)).sum::<f64>() / tokens.len() as f64;
        g.max_tokens = tokens.iter().copied().max().unwrap_or(0);
    }
    ms.sort_by(f64::total_cmp);
    g.p50_ms = percentile(&ms, 0.5);
    g.p95_ms = percentile(&ms, 0.95);
    g
}

/// Run every case. `base` is the eval file's directory.
pub fn run(store: &Store, file: &EvalFile, base: &Path, k: usize) -> Result<EvalReport> {
    let keys = Keys::new(store)?;
    let now = julian_now();
    let mut results: Vec<CaseResult> = Vec::new();
    let mut expected_n: Vec<usize> = Vec::new();
    let mut found_n: Vec<usize> = Vec::new();
    for (i, case) in file.cases.iter().enumerate() {
        if !HOOKS.contains(&case.hook.as_str()) {
            bail!(
                "case {}: unknown hook '{}' (expected one of {})",
                case.id,
                case.hook,
                HOOKS.join(", ")
            );
        }
        let expect: Vec<i64> = case
            .expect
            .iter()
            .map(|k| keys.resolve(k))
            .collect::<Result<_>>()
            .with_context(|| format!("case {}", case.id))?;
        let forbid: Vec<i64> = case
            .forbid
            .iter()
            .map(|k| keys.resolve(k))
            .collect::<Result<_>>()
            .with_context(|| format!("case {}", case.id))?;
        let cwd = match &case.cwd {
            Some(c) => PathBuf::from(normalize_path(Path::new(c), base)),
            None => base.to_path_buf(),
        };
        let project = detect_project(&cwd);
        let session = format!("eval-{i}");
        let file_key;
        let prompt = case.prompt.as_deref().unwrap_or("");
        let start = Instant::now();
        let (retrieved, tokens): (Vec<i64>, u32) = if case.hook == "search" {
            if prompt.trim().is_empty() {
                bail!("case {}: search needs a prompt", case.id);
            }
            let hits = search::search(store, prompt, &Scope::Project(project), now, k)?;
            (hits.iter().map(|h| h.id).collect(), 0)
        } else {
            let trigger = match case.hook.as_str() {
                "SessionStart" => Trigger::SessionStart,
                "UserPromptSubmit" => {
                    if prompt.trim().is_empty() {
                        bail!("case {}: UserPromptSubmit needs a prompt", case.id);
                    }
                    Trigger::Prompt(prompt)
                }
                _ => {
                    let Some(f) = &case.file else {
                        bail!("case {}: PreToolUse needs a file", case.id);
                    };
                    file_key = normalize_path(Path::new(f), base);
                    Trigger::File(&file_key)
                }
            };
            let policy = Policy::default_for(trigger);
            match inject::build(store, trigger, &project, &session, now, &policy)? {
                Some(inj) => (
                    inj.items.iter().map(|(id, _)| *id).collect(),
                    inj.total_tokens,
                ),
                None => (Vec::new(), 0),
            }
        };
        let ms = start.elapsed().as_secs_f64() * 1e3;
        let missing: Vec<String> = case
            .expect
            .iter()
            .zip(&expect)
            .filter(|(_, id)| !retrieved.contains(id))
            .map(|(k, _)| k.clone())
            .collect();
        let forbidden: Vec<String> = case
            .forbid
            .iter()
            .zip(&forbid)
            .filter(|(_, id)| retrieved.contains(id))
            .map(|(k, _)| k.clone())
            .collect();
        let silent_failure = case.silent && !retrieved.is_empty();
        let found = expect.iter().filter(|id| retrieved.contains(id)).count();
        expected_n.push(expect.len());
        found_n.push(found);
        results.push(CaseResult {
            id: case.id.clone(),
            hook: case.hook.clone(),
            retrieved: retrieved.iter().map(|&id| keys.name(id)).collect(),
            passed: missing.is_empty() && forbidden.is_empty() && !silent_failure,
            missing,
            forbidden,
            silent_failure,
            tokens,
            ms,
        });
    }

    let mut groups = Vec::new();
    for hook in HOOKS {
        let idx: Vec<usize> = (0..results.len())
            .filter(|&i| results[i].hook == *hook)
            .collect();
        if idx.is_empty() {
            continue;
        }
        let rs: Vec<&CaseResult> = idx.iter().map(|&i| &results[i]).collect();
        let ex: Vec<usize> = idx.iter().map(|&i| expected_n[i]).collect();
        let fo: Vec<usize> = idx.iter().map(|&i| found_n[i]).collect();
        groups.push(group(hook, &rs, &ex, &fo));
    }
    let all: Vec<&CaseResult> = results.iter().collect();
    let mut total = group("total", &all, &expected_n, &found_n);
    // Precision and latency of the total are over hook cases only.
    let hooks_only: Vec<&GroupStats> = groups.iter().filter(|g| g.hook != "search").collect();
    let retrieved: usize = hooks_only.iter().map(|g| g.retrieved).sum();
    let retrieved_expected: usize = hooks_only.iter().map(|g| g.retrieved_expected).sum();
    total.retrieved = retrieved;
    total.retrieved_expected = retrieved_expected;
    total.precision = ratio(retrieved_expected, retrieved);
    let mut hook_ms: Vec<f64> = results
        .iter()
        .filter(|r| r.hook != "search")
        .map(|r| r.ms)
        .collect();
    hook_ms.sort_by(f64::total_cmp);
    total.p50_ms = percentile(&hook_ms, 0.5);
    total.p95_ms = percentile(&hook_ms, 0.95);

    let memories = store.searchable_count(&Scope::All)?;
    Ok(EvalReport {
        k,
        memories,
        groups,
        total,
        cases: results,
        thresholds: Thresholds::default(),
        failures: Vec::new(),
    })
}

/// Compare a report with thresholds; fills `report.failures`.
pub fn check(report: &mut EvalReport, t: &Thresholds) {
    report.thresholds = t.clone();
    let tot = &report.total;
    let mut f = Vec::new();
    if let Some(min) = t.min_recall {
        let got = tot.recall.unwrap_or(1.0);
        if got + 1e-9 < min {
            f.push(format!("recall {got:.3} < {min:.3}"));
        }
    }
    if let Some(min) = t.min_precision {
        let got = tot.precision.unwrap_or(1.0);
        if got + 1e-9 < min {
            f.push(format!("precision {got:.3} < {min:.3}"));
        }
    }
    if let Some(max) = t.max_forbidden
        && tot.forbidden > max
    {
        f.push(format!("forbidden hits {} > {max}", tot.forbidden));
    }
    if let Some(max) = t.max_silent_failures
        && tot.silent_failures > max
    {
        f.push(format!("silent failures {} > {max}", tot.silent_failures));
    }
    if let Some(max) = t.max_p95_ms
        && tot.p95_ms > max
    {
        f.push(format!("p95 {:.2} ms > {max:.2} ms", tot.p95_ms));
    }
    report.failures = f;
}

fn opt(v: Option<f64>) -> String {
    v.map_or_else(|| "-".to_string(), |v| format!("{v:.3}"))
}

/// Human-readable report.
pub fn write_text(out: &mut dyn std::io::Write, r: &EvalReport, verbose: bool) -> Result<()> {
    writeln!(
        out,
        "{:<18} {:>5} {:>6} {:>7} {:>9} {:>9} {:>6} {:>14} {:>15}",
        "hook",
        "cases",
        "passed",
        "recall",
        "precision",
        "forbidden",
        "silent",
        "tokens avg/max",
        "ms p50/p95"
    )?;
    for g in r.groups.iter().chain(std::iter::once(&r.total)) {
        let label = if g.hook == "search" {
            format!("search (k={})", r.k)
        } else {
            g.hook.clone()
        };
        writeln!(
            out,
            "{:<18} {:>5} {:>6} {:>7} {:>9} {:>9} {:>6} {:>14} {:>15}",
            label,
            g.cases,
            g.passed,
            opt(g.recall),
            opt(g.precision),
            g.forbidden,
            g.silent_failures,
            format!("{:.0}/{}", g.avg_tokens, g.max_tokens),
            format!("{:.2}/{:.2}", g.p50_ms, g.p95_ms),
        )?;
    }
    let failed: Vec<&CaseResult> = r.cases.iter().filter(|c| verbose || !c.passed).collect();
    if !failed.is_empty() {
        writeln!(out)?;
        writeln!(out, "{}:", if verbose { "cases" } else { "failed cases" })?;
        for c in failed {
            let mut parts = Vec::new();
            if !c.missing.is_empty() {
                parts.push(format!("missing {}", c.missing.join(", ")));
            }
            if !c.forbidden.is_empty() {
                parts.push(format!("forbidden {}", c.forbidden.join(", ")));
            }
            if c.silent_failure {
                parts.push("should be silent".to_string());
            }
            if verbose {
                parts.push(format!("got [{}]", c.retrieved.join(", ")));
            }
            writeln!(
                out,
                "  {} {:<28} {}",
                if c.passed { "ok  " } else { "FAIL" },
                c.id,
                parts.join("; ")
            )?;
        }
    }
    writeln!(out)?;
    if r.failures.is_empty() {
        writeln!(out, "thresholds: met")?;
    } else {
        writeln!(out, "thresholds NOT met: {}", r.failures.join("; "))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Kind, NewMemory};

    fn add(store: &Store, title: &str, key: &str) -> i64 {
        let m = NewMemory {
            kind: Kind::Rule,
            title: title.into(),
            body: title.into(),
            project: None,
            anchors: Vec::new(),
            source_key: Some(format!("{SOURCE_PREFIX}{key}.md")),
            aliases: Vec::new(),
        };
        gate::write(store, &m, Approval::Explicit).unwrap().id()
    }

    fn case(id: &str, hook: &str, prompt: &str, expect: &[&str]) -> Case {
        Case {
            id: id.into(),
            hook: hook.into(),
            prompt: Some(prompt.into()),
            file: None,
            cwd: None,
            expect: expect.iter().map(|s| s.to_string()).collect(),
            forbid: Vec::new(),
            silent: false,
        }
    }

    fn file(cases: Vec<Case>) -> EvalFile {
        EvalFile {
            description: None,
            corpus: None,
            background: Vec::new(),
            project: None,
            anchors: BTreeMap::new(),
            k: None,
            thresholds: Thresholds::default(),
            cases,
        }
    }

    #[test]
    fn keys_resolve_by_source_key_file_name_and_id() {
        let store = Store::open_in_memory().unwrap();
        let id = add(&store, "Invoice numbers are continuous", "invoice-rule");
        let keys = Keys::new(&store).unwrap();
        for k in [
            "invoice-rule",
            "invoice-rule.md",
            "claude-memory:invoice-rule.md",
            &format!("#{id}"),
        ] {
            assert_eq!(keys.resolve(k).unwrap(), id, "{k}");
        }
        assert!(keys.resolve("nope").is_err());
        assert!(keys.resolve("#999").is_err());
        assert_eq!(keys.name(id), "invoice-rule");
    }

    #[test]
    fn recall_precision_and_silence_are_counted() {
        let store = Store::open_in_memory().unwrap();
        add(&store, "Invoice numbers are continuous", "invoice");
        add(&store, "Deploy to staging first", "deploy");
        for i in 0..10 {
            add(
                &store,
                &format!("Kitchen printer paper {i}"),
                &format!("filler{i}"),
            );
        }
        let mut silent = case(
            "quiet",
            "UserPromptSubmit",
            "write a haiku about autumn",
            &[],
        );
        silent.silent = true;
        let mut wrong = case(
            "wrong",
            "UserPromptSubmit",
            "invoice numbers continuous",
            &["deploy"],
        );
        wrong.forbid = vec!["invoice".into()];
        let f = file(vec![
            case(
                "hit",
                "UserPromptSubmit",
                "how are invoice numbers assigned?",
                &["invoice"],
            ),
            case("s", "search", "staging deploy", &["deploy"]),
            silent,
            wrong,
        ]);
        let mut r = run(&store, &f, Path::new("/"), 5).unwrap();
        assert_eq!(r.total.cases, 4);
        assert_eq!((r.total.expected, r.total.found), (3, 2));
        assert_eq!(r.total.forbidden, 1);
        assert_eq!(r.total.silent_failures, 0);
        // Hook precision: 2 injections, 1 expected.
        assert_eq!(r.total.precision, Some(0.5));
        let passed: Vec<&str> = r
            .cases
            .iter()
            .filter(|c| c.passed)
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(passed, vec!["hit", "s", "quiet"]);
        assert!(store.injection_count().unwrap() > 0);

        check(
            &mut r,
            &Thresholds {
                min_recall: Some(0.6),
                max_forbidden: Some(0),
                ..Thresholds::default()
            },
        );
        assert_eq!(r.failures, vec!["forbidden hits 1 > 0".to_string()]);
    }

    #[test]
    fn unknown_keys_and_hooks_are_errors() {
        let store = Store::open_in_memory().unwrap();
        add(&store, "x title", "x");
        let f = file(vec![case("a", "UserPromptSubmit", "x", &["typo"])]);
        assert!(run(&store, &f, Path::new("/"), 5).is_err());
        let f = file(vec![case("a", "Elsewhere", "x", &[])]);
        assert!(run(&store, &f, Path::new("/"), 5).is_err());
    }
}
