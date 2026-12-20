//! `muistio import <dir>`: Claude Code auto-memory directories.
//!
//! Such a directory holds `MEMORY.md` (an index of links) and one Markdown
//! file per memory with YAML frontmatter:
//!
//! ```text
//! ---
//! name: freight-vat-rates
//! description: "Freight VAT rates: standard rate for domestic transport"
//! metadata:
//!   type: reference
//! ---
//! body…
//! ```
//!
//! Mapping (documented, deterministic):
//!
//! | `type`      | kind                                                       |
//! |-------------|------------------------------------------------------------|
//! | `feedback`  | `rule` (feedback notes are "do / don't, because" lessons)  |
//! | `project`   | `decision` if name or description says decision / decided / karar, else `fact` |
//! | `user`      | `fact`                                                     |
//! | `reference` | `fact`                                                     |
//! | missing / other | `fact`                                                 |
//!
//! * title = `description` (cut to 200 characters; the full description is
//!   then repeated at the top of the body), or `name` if there is none;
//! * body = the Markdown after the frontmatter (cut to the gate's limit);
//! * project = `--project`, else global;
//! * `source_key` = `claude-memory:<file name>`, so importing again updates
//!   the same memory instead of adding a duplicate (a retired one stays
//!   retired);
//! * origin = `manual`: the user chose to import these files.
//!
//! Anchors are extracted only when unambiguous: an **absolute** path with a
//! line range (`C:\x\y.ts:12-30`, `/srv/app/x.rs:7`) whose file exists and
//! has those lines. Relative paths are skipped (relative to what?), and so are
//! commit shas: without a known repository a 7-40 hex string is ambiguous
//! (these notes also contain hex workspace ids and build ids).
//!
//! The directory is only read, never written.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use anyhow::{Context, Result};

use crate::anchor::{self, split_span};
use crate::gate::{self, Approval, MAX_BODY_CHARS, WriteOutcome};
use crate::inject::clip;
use crate::model::{Kind, NewAnchor, NewMemory};
use crate::store::{self, Store};

pub const SOURCE_PREFIX: &str = "claude-memory:";
const TITLE_CHARS: usize = 200;

/// Frontmatter fields Muistio uses.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    pub note_type: Option<String>,
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        // YAML double-quoted strings use JSON-compatible escapes.
        serde_json::from_str::<String>(v).unwrap_or_else(|_| v[1..v.len() - 1].to_string())
    } else if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        v[1..v.len() - 1].replace("''", "'")
    } else {
        v.to_string()
    }
}

/// Split a note into frontmatter and body. `None` if there is no
/// frontmatter block. Handles the small YAML subset these files use: `key:
/// value` pairs, one nested `metadata:` map, quoted strings, block scalars
/// (`>`, `|`) and plain continuation lines.
pub fn parse_note(text: &str) -> Option<(Frontmatter, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut fields: Vec<(String, String)> = Vec::new(); // (dotted key, value)
    let mut section: Option<String> = None;
    let mut closed = false;
    let mut consumed = 1;
    for line in lines.by_ref() {
        consumed += 1;
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim();
        let key_value = trimmed.split_once(':').filter(|(k, _)| {
            !k.is_empty()
                && k.chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
        });
        match key_value {
            Some((k, v)) if indent == 0 => {
                if v.trim().is_empty() {
                    section = Some(k.to_string());
                } else {
                    section = None;
                    fields.push((k.to_string(), v.trim().to_string()));
                }
            }
            Some((k, v))
                if section.is_some() && !fields.last().is_some_and(|(_, last)| is_block(last)) =>
            {
                let key = format!("{}.{k}", section.as_deref().unwrap_or_default());
                fields.push((key, v.trim().to_string()));
            }
            _ => {
                // Continuation of the previous value.
                if let Some((_, value)) = fields.last_mut() {
                    if is_block(value) {
                        value.clear();
                    } else {
                        value.push(' ');
                    }
                    value.push_str(trimmed);
                }
            }
        }
    }
    if !closed {
        return None;
    }
    let get = |key: &str| {
        fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| unquote(v))
            .filter(|v| !v.is_empty())
    };
    let fm = Frontmatter {
        name: get("name"),
        description: get("description"),
        note_type: get("metadata.type").or_else(|| get("type")),
    };
    let body: Vec<&str> = text.lines().skip(consumed).collect();
    Some((fm, body.join("\n").trim().to_string()))
}

fn is_block(v: &str) -> bool {
    matches!(v, ">" | "|" | ">-" | "|-" | ">+" | "|+")
}

/// The kind a note becomes; see the module docs.
pub fn kind_for(fm: &Frontmatter) -> Kind {
    match fm
        .note_type
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("feedback") => Kind::Rule,
        Some("project") => {
            let text = format!(
                "{} {}",
                fm.name.as_deref().unwrap_or(""),
                fm.description.as_deref().unwrap_or("")
            )
            .to_lowercase();
            let is_decision = text
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| matches!(w, "decision" | "decided" | "decide" | "karar" | "kararı"));
            if is_decision {
                Kind::Decision
            } else {
                Kind::Fact
            }
        }
        _ => Kind::Fact,
    }
}

/// Anchors that are certain: absolute paths with a line range whose lines
/// exist. Everything else is left unanchored.
pub fn extract_anchors(body: &str) -> Vec<NewAnchor> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in body.split(|c: char| {
        c.is_whitespace() || matches!(c, '`' | '(' | ')' | '"' | '\'' | '<' | '>' | ',')
    }) {
        let token = raw.trim_end_matches(['.', ';', ']', '[']);
        let (path, range) = split_span(token);
        if range.is_none() || !Path::new(path).is_absolute() || !seen.insert(token.to_string()) {
            continue;
        }
        if let Ok(a) = anchor::resolve(token, Path::new("/")) {
            out.push(a);
        }
    }
    out
}

/// One note file turned into a memory, or the reason it was skipped.
pub fn note_to_memory(
    file_name: &str,
    text: &str,
    project: Option<&str>,
) -> std::result::Result<(NewMemory, Option<String>, bool), String> {
    let (fm, body) = parse_note(text).ok_or("no frontmatter")?;
    let kind = kind_for(&fm);
    let description = fm.description.clone().or_else(|| fm.name.clone());
    let Some(description) = description else {
        return Err("frontmatter has neither description nor name".into());
    };
    let title = clip(&description, TITLE_CHARS);
    let mut full_body = if title != description.split_whitespace().collect::<Vec<_>>().join(" ") {
        format!("{description}\n\n{body}")
    } else {
        body
    };
    if full_body.trim().is_empty() {
        full_body = description.clone();
    }
    let mut truncated = false;
    if full_body.chars().count() > MAX_BODY_CHARS {
        let note = "\n\n[truncated by muistio import; see the source file]";
        full_body = full_body
            .chars()
            .take(MAX_BODY_CHARS - note.chars().count())
            .collect::<String>()
            + note;
        truncated = true;
    }
    let anchors = extract_anchors(&full_body);
    Ok((
        NewMemory {
            kind,
            title,
            body: full_body,
            project: project.map(str::to_string),
            anchors,
            source_key: Some(format!("{SOURCE_PREFIX}{file_name}")),
            aliases: slug_alias(file_name).into_iter().collect(),
        },
        fm.note_type,
        truncated,
    ))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImportReport {
    pub dry_run: bool,
    pub note_files: usize,
    pub index_links: usize,
    /// Note files that MEMORY.md does not link to.
    pub not_in_index: usize,
    /// Links in MEMORY.md to a note file that is not in the directory.
    pub missing: Vec<String>,
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
    /// Notes whose memory was deleted with `forget --hard` and that have
    /// not changed since: left out.
    pub forgotten: usize,
    pub skipped: Vec<(String, String)>,
    /// type (as written, `(none)` if missing) -> kind -> count
    pub mapping: BTreeMap<String, BTreeMap<String, usize>>,
    pub anchors: usize,
    pub truncated: usize,
    /// Imported earlier from this kind of directory, but no longer present.
    pub gone_from_dir: usize,
}

/// Link targets in MEMORY.md: the `(file.md)` part of `[text](file.md)`,
/// each once, in the order they first appear.
/// The note's file name as words: `deploy-checklist.md` -> `deploy checklist`.
/// The owner named the note after its topic, and the description (the title)
/// often does not repeat those words.
fn slug_alias(file_name: &str) -> Option<String> {
    let stem = file_name.strip_suffix(".md").unwrap_or(file_name);
    let words: Vec<&str> = stem
        .split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        .collect();
    let alias = clip(&words.join(" "), crate::gate::MAX_ALIAS_CHARS);
    (!alias.is_empty()).then_some(alias)
}

/// The link text MEMORY.md gives each note (`[📅 dd.MM.yyyy](date-format.md)`
/// -> `📅 dd.MM.yyyy`): the owner's own short name for it. First link wins.
pub(crate) fn index_labels(index: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in index.lines() {
        let mut rest = line;
        while let Some(open) = rest.find('[') {
            let after = &rest[open + 1..];
            let Some(close) = after.find("](") else { break };
            let label = &after[..close];
            let tail = &after[close + 2..];
            let Some(end) = tail.find(')') else { break };
            let target = &tail[..end];
            let label = clip(label.trim(), crate::gate::MAX_ALIAS_CHARS);
            if target.ends_with(".md") && !target.contains('/') && !label.is_empty() {
                out.entry(target.to_string()).or_insert(label);
            }
            rest = &tail[end..];
        }
    }
    out
}

pub(crate) fn index_targets(index: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in index.split("](").skip(1) {
        if let Some(end) = part.find(')') {
            let target = &part[..end];
            if target.ends_with(".md") && !target.contains('/') && !out.iter().any(|t| t == target)
            {
                out.push(target.to_string());
            }
        }
    }
    out
}

/// Import (or, with `dry_run`, preview importing) every note in `dir`.
pub fn import_dir(
    store: &Store,
    dir: &Path,
    project: Option<&str>,
    dry_run: bool,
) -> Result<ImportReport> {
    import_dir_except(store, dir, project, dry_run, &BTreeSet::new())
}

/// Why a note is left out when another memory folder has one by its name.
pub const NAME_IN_TWO_FOLDERS: &str =
    "another memory folder has a note by this name; rename one of them";

/// [`import_dir`], leaving out the notes named in `shared`: notes whose
/// name another folder imported in the same run also has. Their key is
/// their file name, so one would overwrite the other on every run; both
/// are left as they are and reported instead.
pub fn import_dir_except(
    store: &Store,
    dir: &Path,
    project: Option<&str>,
    dry_run: bool,
    shared: &BTreeSet<String>,
) -> Result<ImportReport> {
    let mut report = ImportReport {
        dry_run,
        ..ImportReport::default()
    };
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".md") && n != "MEMORY.md")
        .collect();
    report.note_files = files.len();
    files.retain(|f| {
        let keep = !shared.contains(f);
        if !keep {
            report
                .skipped
                .push((f.clone(), NAME_IN_TWO_FOLDERS.to_string()));
        }
        keep
    });

    let index = std::fs::read_to_string(dir.join("MEMORY.md")).unwrap_or_default();
    let linked = index_targets(&index);
    let labels = index_labels(&index);
    report.index_links = linked.len();
    report.not_in_index = files.iter().filter(|f| !linked.contains(*f)).count();
    report.missing = linked
        .iter()
        .filter(|l| !files.contains(*l))
        .cloned()
        .collect();
    // New notes get ids in the index's order (the owner's order: it is what
    // Claude Code loads at session start), then unlinked notes by name.
    // Session start breaks ties between same-day memories by id.
    let position = |f: &String| linked.iter().position(|l| l == f).unwrap_or(usize::MAX);
    files.sort_by(|a, b| position(a).cmp(&position(b)).then_with(|| a.cmp(b)));

    for file in &files {
        let text = match std::fs::read(dir.join(file)) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => {
                report
                    .skipped
                    .push((file.clone(), format!("cannot read: {e}")));
                continue;
            }
        };
        let (mut new, note_type, truncated) = match note_to_memory(file, &text, project) {
            Ok(x) => x,
            Err(reason) => {
                report.skipped.push((file.clone(), reason));
                continue;
            }
        };
        if let Some(label) = labels.get(file) {
            new.aliases =
                store::union_aliases(&new.aliases, std::slice::from_ref(label), gate::MAX_ALIASES);
        }
        // The note as read (with its index label and the project it goes
        // to). When it is what the memory was last imported from, the note
        // did not change: the memory is left as it is, even if it differs,
        // since then it was edited here or by a sync from another machine
        // after that import, and an unchanged note is no reason to undo it.
        let key = new.source_key.clone().unwrap_or_default();
        let hash = crate::sync::hash_hex(
            format!(
                "{text}\0{}\0{}",
                labels.get(file).map_or("", String::as_str),
                project.unwrap_or("")
            )
            .as_bytes(),
        );
        // Deleted for good from this note: it stays deleted. A note edited
        // since is new information. A deletion that came by sync has no
        // note behind it; the note as it is now becomes that baseline.
        if let Some(gone) = store.deleted_source(&key)? {
            match gone {
                Some(h) if h != hash => {}
                Some(_) => {
                    report.forgotten += 1;
                    continue;
                }
                None => {
                    if !dry_run {
                        store.set_deleted_hash(&key, &hash)?;
                    }
                    report.forgotten += 1;
                    continue;
                }
            }
        }
        // A memory that came by sync and was never imported here: the note
        // counts as changed only when its file is newer than the memory, so
        // an import does not undo an edit made on another machine.
        // When the note file was last written, in the store's time format.
        let written = std::fs::metadata(dir.join(file))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| {
                let stamp = crate::paths::utc_stamp(d.as_secs());
                format!("{}.{:03}Z", &stamp[..19], d.subsec_millis())
            });
        // The same name imported earlier for another project (an `import`
        // of another folder): overwriting it would take that note away. A
        // global one (from `migrate`, or an import without a project) may
        // be given a project: that is the same folder imported again.
        if let Some(Some(theirs)) = store.project_by_source(&key)?
            && Some(theirs.as_str()) != project
        {
            report.skipped.push((
                file.clone(),
                format!("a note by this name was imported for {theirs}; rename one of them"),
            ));
            continue;
        }
        let mut known = store.source_hash(&key)?;
        if known.as_deref() == Some(crate::store::SYNCED)
            && let Some(stamp) = store.stamp_by_source(&key)?
            && let Some(written) = &written
            && written.as_str() <= stamp.as_str()
        {
            if !dry_run {
                store.set_source_hash(&key, &hash)?;
            }
            known = Some(hash.clone());
        }
        let outcome = if known.as_deref() == Some(hash.as_str()) {
            Ok(WriteOutcome::Unchanged(0))
        } else if dry_run {
            gate::preview(store, &new)
        } else {
            gate::write(store, &new, Approval::Explicit)
                .and_then(|o| store.set_source_hash(&key, &hash).map(|()| o))
                .and_then(|o| {
                    // A new memory is dated by its note, not by this run: an
                    // import on a machine that synced later must not beat an
                    // edit made elsewhere after the note was written. An
                    // update keeps this run's time: what changed (the index
                    // label, say) may be newer than the note file, and a
                    // stamp must never go back.
                    if let (WriteOutcome::Created(id), Some(at)) = (&o, &written) {
                        store.connection().execute(
                            "UPDATE memory SET updated_at = \
                             min(?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) WHERE id = ?1",
                            rusqlite::params![id, at],
                        )?;
                    }
                    Ok(o)
                })
        };
        match outcome {
            Ok(WriteOutcome::Created(_)) => report.created += 1,
            Ok(WriteOutcome::Updated(_)) => report.updated += 1,
            Ok(WriteOutcome::Unchanged(_)) => report.unchanged += 1,
            Err(e) => {
                report.skipped.push((file.clone(), format!("{e:#}")));
                continue;
            }
        }
        *report
            .mapping
            .entry(note_type.unwrap_or_else(|| "(none)".into()))
            .or_default()
            .entry(new.kind.to_string())
            .or_default() += 1;
        report.anchors += new.anchors.len();
        report.truncated += usize::from(truncated);
    }

    if !dry_run {
        // The owner's order, for session start: a note's place among the
        // index links, or none when the index does not link it.
        let positions: HashMap<String, Option<i64>> = files
            .iter()
            .map(|f| {
                let pos = linked.iter().position(|l| l == f).map(|p| p as i64);
                (format!("{SOURCE_PREFIX}{f}"), pos)
            })
            .collect();
        store.set_index_positions(&positions)?;
    }

    let present: BTreeSet<String> = files
        .iter()
        .map(|f| format!("{SOURCE_PREFIX}{f}"))
        .collect();
    let mut stmt = store
        .connection()
        .prepare("SELECT source_key FROM memory WHERE source_key LIKE 'claude-memory:%'")?;
    let keys: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    report.gone_from_dir = keys.iter().filter(|k| !present.contains(*k)).count();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str = "---\nname: freight-vat\ndescription: \"Freight VAT: standard rate \\\"not food\\\"\"\nmetadata:\n  node_type: memory\n  type: reference\n  modified: 2026-02-04T10:15:00.000Z\n---\n\nBody line.\n";

    #[test]
    fn parses_quoted_nested_frontmatter() {
        let (fm, body) = parse_note(NOTE).unwrap();
        assert_eq!(fm.name.as_deref(), Some("freight-vat"));
        assert_eq!(
            fm.description.as_deref(),
            Some("Freight VAT: standard rate \"not food\"")
        );
        assert_eq!(fm.note_type.as_deref(), Some("reference"));
        assert_eq!(body, "Body line.");
    }

    #[test]
    fn parses_top_level_type_block_scalars_and_crlf() {
        let text = "---\r\nname: x\r\ntype: feedback\r\ndescription: >\r\n  first part\r\n  second part\r\n---\r\nbody\r\n";
        let (fm, body) = parse_note(text).unwrap();
        assert_eq!(fm.note_type.as_deref(), Some("feedback"));
        assert_eq!(fm.description.as_deref(), Some("first part second part"));
        assert_eq!(body, "body");
    }

    #[test]
    fn no_or_unclosed_frontmatter_is_none() {
        assert_eq!(parse_note("# Title\nbody"), None);
        assert_eq!(parse_note("---\nname: x\nbody without end"), None);
    }

    #[test]
    fn kind_mapping() {
        let fm = |t: &str, d: &str| Frontmatter {
            name: Some("n".into()),
            description: Some(d.into()),
            note_type: Some(t.into()),
        };
        assert_eq!(kind_for(&fm("feedback", "x")), Kind::Rule);
        assert_eq!(kind_for(&fm("project", "status of the app")), Kind::Fact);
        assert_eq!(
            kind_for(&fm("project", "Decision: use SQLite")),
            Kind::Decision
        );
        assert_eq!(
            kind_for(&fm("project", "KARAR 03.02: veritabanı")),
            Kind::Decision
        );
        assert_eq!(kind_for(&fm("project", "undecided matters")), Kind::Fact);
        assert_eq!(kind_for(&fm("user", "x")), Kind::Fact);
        assert_eq!(kind_for(&fm("reference", "x")), Kind::Fact);
        assert_eq!(kind_for(&Frontmatter::default()), Kind::Fact);
    }

    #[test]
    fn only_absolute_existing_spans_become_anchors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.ts");
        std::fs::write(&file, "1\n2\n3\n").unwrap();
        let abs = format!("{}:2-3", file.display());
        let body = format!(
            "See `{abs}`. Also src/x.ts:12-30 and commit 7c3e9a1f and {}:9-12 and {}:1.",
            file.display(),
            dir.path().join("missing.ts").display()
        );
        let anchors = extract_anchors(&body);
        assert_eq!(anchors.len(), 1, "{anchors:?}");
        assert_eq!(
            (anchors[0].line_start, anchors[0].line_end),
            (Some(2), Some(3))
        );
    }

    #[test]
    fn long_descriptions_are_cut_for_the_title_but_kept_in_the_body() {
        let desc = "word ".repeat(80);
        let text = format!("---\nname: n\ndescription: {desc}\ntype: user\n---\nbody");
        let (m, _, _) = note_to_memory("n.md", &text, None).unwrap();
        assert!(m.title.chars().count() <= TITLE_CHARS);
        assert!(m.body.starts_with(desc.trim()));
        assert!(m.body.ends_with("body"));
        assert_eq!(m.source_key.as_deref(), Some("claude-memory:n.md"));
    }

    #[test]
    fn index_targets_are_local_md_links_in_index_order() {
        let idx = "- [B](b.md) x · [A](a.md) [web](https://x.y/z.md) [sub](d/c.md) [B again](b.md)";
        assert_eq!(index_targets(idx), vec!["b.md", "a.md"]);
    }

    #[test]
    fn file_name_and_index_label_become_aliases_and_user_aliases_survive_reimport() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("deploy-checklist.md"),
            "---\nname: deploy-checklist\ndescription: Steps before every release\n---\n\nbody\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("MEMORY.md"),
            "- [🚀 Julkaisun tarkistus](deploy-checklist.md) beta first\n",
        )
        .unwrap();
        let store = Store::open_in_memory().unwrap();
        import_dir(&store, dir.path(), None, false).unwrap();
        let m = &store.list(&Default::default()).unwrap()[0];
        assert_eq!(
            m.aliases,
            vec!["deploy checklist", "🚀 Julkaisun tarkistus"]
        );

        gate::edit_aliases(&store, m.id, &["julkaisu".into()], &[], false).unwrap();
        let r = import_dir(&store, dir.path(), None, false).unwrap();
        assert_eq!(
            r.unchanged, 1,
            "derived aliases already present: nothing to write"
        );
        let m = store.get(m.id).unwrap().unwrap();
        assert!(
            m.aliases.contains(&"julkaisu".to_string()),
            "{:?}",
            m.aliases
        );
        assert!(m.aliases.contains(&"deploy checklist".to_string()));
    }

    #[test]
    fn a_store_imported_before_aliases_gets_them_on_the_next_import() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("date-format.md"),
            "---\nname: date-format\ndescription: dd.MM.yyyy everywhere\n---\n\nbody\n",
        )
        .unwrap();
        let store = Store::open_in_memory().unwrap();
        let (mut old, _, _) = note_to_memory(
            "date-format.md",
            "---\ndescription: dd.MM.yyyy everywhere\n---\n\nbody\n",
            None,
        )
        .unwrap();
        old.aliases.clear();
        gate::write(&store, &old, Approval::Explicit).unwrap();
        let r = import_dir(&store, dir.path(), None, false).unwrap();
        assert_eq!(r.updated, 1);
        let m = &store.list(&Default::default()).unwrap()[0];
        assert_eq!(m.aliases, vec!["date format"]);
    }

    #[test]
    fn index_positions_follow_memory_md_on_every_import() {
        let dir = tempfile::tempdir().unwrap();
        for n in ["a.md", "b.md", "c.md"] {
            std::fs::write(
                dir.path().join(n),
                format!("---\nname: {n}\ndescription: note {n}\n---\n\nbody\n"),
            )
            .unwrap();
        }
        let pos = |store: &Store| -> Vec<(String, Option<i64>)> {
            let mut stmt = store
                .connection()
                .prepare("SELECT source_key, index_pos FROM memory ORDER BY source_key")
                .unwrap();
            stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?[SOURCE_PREFIX.len()..].to_string(),
                    r.get(1)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        let store = Store::open_in_memory().unwrap();
        std::fs::write(dir.path().join("MEMORY.md"), "- [B](b.md)\n- [A](a.md)\n").unwrap();
        import_dir(&store, dir.path(), None, false).unwrap();
        assert_eq!(
            pos(&store),
            vec![
                ("a.md".into(), Some(1)),
                ("b.md".into(), Some(0)),
                ("c.md".into(), None)
            ]
        );
        // The owner moves c to the top and drops b from the index.
        std::fs::write(dir.path().join("MEMORY.md"), "- [C](c.md)\n- [A](a.md)\n").unwrap();
        let r = import_dir(&store, dir.path(), None, false).unwrap();
        assert_eq!(r.unchanged, 3, "positions are not content");
        assert_eq!(
            pos(&store),
            vec![
                ("a.md".into(), Some(1)),
                ("b.md".into(), None),
                ("c.md".into(), Some(0))
            ]
        );
    }

    #[test]
    fn a_note_deleted_for_good_is_not_imported_again_until_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rule.md");
        std::fs::write(
            &path,
            "---\nname: rule\ndescription: Old rule\n---\n\nbody\n",
        )
        .unwrap();
        let store = Store::open_in_memory().unwrap();
        import_dir(&store, dir.path(), None, false).unwrap();
        // Never synced (no uid yet), then `forget --hard`.
        let id = store.list(&Default::default()).unwrap()[0].id;
        assert!(store.delete(id).unwrap());
        let r = import_dir(&store, dir.path(), None, false).unwrap();
        assert_eq!((r.created, r.forgotten), (0, 1));
        assert!(store.list(&Default::default()).unwrap().is_empty());
        // The note was edited after the deletion: that is new, it comes in.
        std::fs::write(
            &path,
            "---\nname: rule\ndescription: New rule\n---\n\nbody\n",
        )
        .unwrap();
        let r = import_dir(&store, dir.path(), None, false).unwrap();
        assert_eq!((r.created, r.forgotten), (1, 0));
    }

    #[test]
    fn a_deletion_that_came_by_sync_holds_until_the_note_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rule.md");
        std::fs::write(
            &path,
            "---\nname: rule\ndescription: Old rule\n---\n\nbody\n",
        )
        .unwrap();
        let store = Store::open_in_memory().unwrap();
        let key = "claude-memory:rule.md";
        // Deleted on another machine; this one never imported the note.
        store
            .record_deleted(
                &crate::sync::uid_for_source(key),
                "2026-01-01T00:00:00.000Z",
                true,
            )
            .unwrap();
        for _ in 0..2 {
            let r = import_dir(&store, dir.path(), None, false).unwrap();
            assert_eq!((r.created, r.forgotten), (0, 1));
        }
        std::fs::write(
            &path,
            "---\nname: rule\ndescription: New rule\n---\n\nbody\n",
        )
        .unwrap();
        let r = import_dir(&store, dir.path(), None, false).unwrap();
        assert_eq!((r.created, r.forgotten), (1, 0));
        assert_eq!(
            store.list(&Default::default()).unwrap()[0]
                .source_key
                .as_deref(),
            Some(key)
        );
    }

    #[test]
    fn an_edit_that_came_by_sync_is_kept_until_the_note_is_newer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rule.md");
        std::fs::write(
            &path,
            "---\nname: rule\ndescription: Rule\n---\n\nbody one\n",
        )
        .unwrap();
        let store = Store::open_in_memory().unwrap();
        import_dir(&store, dir.path(), None, false).unwrap();
        // As if sync brought it in, edited on another machine after the
        // note file was written.
        let second = std::time::Duration::from_millis(1100);
        std::thread::sleep(second);
        store
            .connection()
            .execute(
                "UPDATE memory SET body = 'edited elsewhere', source_hash = ?1, \
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
                [crate::store::SYNCED],
            )
            .unwrap();
        let r = import_dir(&store, dir.path(), None, false).unwrap();
        assert_eq!((r.updated, r.unchanged), (0, 1));
        let body = |s: &Store| s.list(&Default::default()).unwrap()[0].body.clone();
        assert_eq!(body(&store), "edited elsewhere");
        std::thread::sleep(second);
        std::fs::write(
            &path,
            "---\nname: rule\ndescription: Rule\n---\n\nbody two\n",
        )
        .unwrap();
        assert_eq!(
            import_dir(&store, dir.path(), None, false).unwrap().updated,
            1
        );
        assert!(body(&store).contains("body two"));
    }

    #[test]
    fn importing_an_unchanged_note_keeps_a_later_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rule.md");
        std::fs::write(
            &path,
            "---\nname: rule\ndescription: Version one\n---\n\nbody one\n",
        )
        .unwrap();
        let store = Store::open_in_memory().unwrap();
        assert_eq!(
            import_dir(&store, dir.path(), None, false).unwrap().created,
            1
        );
        // Edited after the import: here, or by a sync from another machine.
        store
            .connection()
            .execute("UPDATE memory SET body = 'synced version two'", [])
            .unwrap();
        let r = import_dir(&store, dir.path(), None, false).unwrap();
        assert_eq!((r.updated, r.unchanged), (0, 1));
        let body = |s: &Store| s.list(&Default::default()).unwrap()[0].body.clone();
        assert_eq!(body(&store), "synced version two");
        // The note itself changed: that is news, and it is imported.
        std::fs::write(
            &path,
            "---\nname: rule\ndescription: Version three\n---\n\nbody three\n",
        )
        .unwrap();
        let r = import_dir(&store, dir.path(), None, true).unwrap();
        assert_eq!(r.updated, 1, "the dry run sees it too");
        assert_eq!(
            import_dir(&store, dir.path(), None, false).unwrap().updated,
            1
        );
        assert!(body(&store).contains("three"));
        assert_eq!(
            import_dir(&store, dir.path(), None, false)
                .unwrap()
                .unchanged,
            1
        );
    }

    #[test]
    fn new_notes_get_ids_in_index_order() {
        let dir = tempfile::tempdir().unwrap();
        let note = |name: &str| {
            std::fs::write(
                dir.path().join(name),
                format!("---\nname: {name}\ndescription: note {name}\n---\n\nbody\n"),
            )
            .unwrap();
        };
        for n in ["a.md", "b.md", "c.md", "d.md"] {
            note(n);
        }
        std::fs::write(
            dir.path().join("MEMORY.md"),
            "- [C](c.md)\n- [A](a.md)\n- [Gone](gone.md)\n",
        )
        .unwrap();
        let store = Store::open_in_memory().unwrap();
        let report = import_dir(&store, dir.path(), None, false).unwrap();
        assert_eq!(report.missing, vec!["gone.md".to_string()]);
        let mut by_id: Vec<(i64, String)> = store
            .list(&Default::default())
            .unwrap()
            .into_iter()
            .map(|m| (m.id, m.source_key.unwrap()))
            .collect();
        by_id.sort();
        let order: Vec<&str> = by_id
            .iter()
            .map(|(_, k)| &k[SOURCE_PREFIX.len()..])
            .collect();
        assert_eq!(order, vec!["c.md", "a.md", "b.md", "d.md"]);
    }

    #[test]
    fn a_note_imported_for_another_project_is_not_overwritten() {
        let store = Store::open_in_memory().unwrap();
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(
            a.path().join("deploy.md"),
            "---\ndescription: Shop deploys go to staging\n---\nShop.\n",
        )
        .unwrap();
        std::fs::write(
            b.path().join("deploy.md"),
            "---\ndescription: Blog deploys on Mondays\n---\nBlog.\n",
        )
        .unwrap();
        import_dir(&store, a.path(), Some("shop"), false).unwrap();
        let r = import_dir(&store, b.path(), Some("blog"), false).unwrap();
        assert_eq!(r.created + r.updated, 0);
        assert!(
            r.skipped[0].1.contains("imported for shop"),
            "{:?}",
            r.skipped
        );
        let all = store.list(&crate::store::ListFilter::default()).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].title, "Shop deploys go to staging");
        // The same folder for the same project still updates.
        std::fs::write(
            a.path().join("deploy.md"),
            "---\ndescription: Shop deploys go to staging first\n---\nShop.\n",
        )
        .unwrap();
        let r = import_dir(&store, a.path(), Some("shop"), false).unwrap();
        assert_eq!(r.updated, 1);
    }

    #[test]
    fn a_global_note_can_be_given_a_project_by_importing_its_folder_again() {
        let store = Store::open_in_memory().unwrap();
        let a = tempfile::tempdir().unwrap();
        std::fs::write(
            a.path().join("deploy.md"),
            "---\ndescription: Shop deploys go to staging\n---\nShop.\n",
        )
        .unwrap();
        import_dir(&store, a.path(), None, false).unwrap();
        let r = import_dir(&store, a.path(), Some("shop"), false).unwrap();
        assert_eq!((r.updated, r.skipped.len()), (1, 0), "{:?}", r.skipped);
        let all = store.list(&crate::store::ListFilter::default()).unwrap();
        assert_eq!(all[0].project.as_deref(), Some("shop"));
    }
}
