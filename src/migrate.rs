//! `muistio migrate`: find what another memory tool left on this machine,
//! say what would come into Muistio and what would not, and bring it in
//! with `--apply`.
//!
//! Sources, each read only:
//!
//! * a claude-mem database (`~/.claude-mem/claude-mem.db`): its durable
//!   observations, through [`crate::claude_mem::import`]. The first time, the
//!   newest with the most to say go to the approval queue; the rest become
//!   searchable events.
//! * Claude Code's memory folders (`~/.claude/projects/*/memory`), through
//!   [`crate::import::import_dir`].
//!
//! Without `--apply` nothing is written: the report is a dry run of the
//! same code that `--apply` runs, so its numbers are the ones you get.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::claude_mem;
use crate::model::Kind;
use crate::store::Store;

/// Where to look; `None` means the default place in the home directory.
#[derive(Debug, Default, Clone)]
pub struct Sources {
    pub claude_mem: Option<PathBuf>,
    pub claude_dir: Option<PathBuf>,
    /// The Claude Code settings file whose plugins are checked.
    pub claude_settings: Option<PathBuf>,
}

impl Sources {
    fn resolve(&self) -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>) {
        let home = std::env::home_dir();
        let or_home = |given: &Option<PathBuf>, rest: &[&str]| {
            given.clone().or_else(|| {
                home.as_ref()
                    .map(|h| rest.iter().fold(h.clone(), |p, r| p.join(r)))
            })
        };
        (
            or_home(&self.claude_mem, &[".claude-mem", "claude-mem.db"]),
            or_home(&self.claude_dir, &[".claude", "projects"]),
            or_home(&self.claude_settings, &[".claude", "settings.json"]),
        )
    }
}

/// `1234567` as `1,234,567`.
pub fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A project key as people say it: the last part of its path.
fn project_name(project: &str) -> &str {
    if project.is_empty() {
        return "global";
    }
    project
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(project)
}

/// Claude Code memory folders under `projects`: each `<project>/memory`
/// that holds at least one `.md` file, sorted.
pub fn memory_folders(projects: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(projects) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path().join("memory"))
        .filter(|m| {
            std::fs::read_dir(m).is_ok_and(|files| {
                files.filter_map(|f| f.ok()).any(|f| {
                    f.path()
                        .extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("md"))
                })
            })
        })
        .collect();
    found.sort();
    found
}

/// Whether Claude Code's settings turn a claude-mem plugin on.
///
/// `settings.local.json` beside it is read after it, and a plugin it names
/// decides (Claude Code lets the local file override). A project's own
/// settings are not looked at: they belong to one folder.
fn claude_mem_plugin_on(settings: &Path) -> bool {
    let local = settings.with_file_name("settings.local.json");
    let mut on: std::collections::HashMap<String, bool> = Default::default();
    for file in [settings, local.as_path()] {
        let plugins = std::fs::read_to_string(file)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.get("enabledPlugins").cloned())
            .and_then(|p| p.as_object().cloned())
            .unwrap_or_default();
        for (k, v) in plugins {
            if k.starts_with("claude-mem@") {
                on.insert(k, v.as_bool() == Some(true));
            }
        }
    }
    on.values().any(|&v| v)
}

/// The claude-mem part of the report (and with `!dry` the import).
fn claude_mem_part(
    store: &Store,
    path: &Path,
    queue: usize,
    dry: bool,
    queued: &mut usize,
    out: &mut dyn Write,
) -> Result<()> {
    let census = claude_mem::census(path)?;
    let total: usize = census.iter().map(|(_, n)| n).sum();
    let taken: Vec<String> = census
        .iter()
        .filter(|(t, _)| claude_mem::DEFAULT_TYPES.contains(&t.as_str()))
        .map(|(t, n)| format!("{t} {}", thousands(*n)))
        .collect();
    writeln!(
        out,
        "  {} observations; taken: {}",
        thousands(total),
        if taken.is_empty() {
            "none".to_string()
        } else {
            taken.join(", ")
        }
    )?;
    let left: Vec<&(String, usize)> = census
        .iter()
        .filter(|(t, _)| !claude_mem::DEFAULT_TYPES.contains(&t.as_str()))
        .collect();
    for (t, n) in left.iter().take(5) {
        writeln!(
            out,
            "  left out: {t} {} ({})",
            thousands(*n),
            left_out_reason(t)
        )?;
    }
    if left.len() > 5 {
        let rest: usize = left[5..].iter().map(|(_, n)| n).sum();
        writeln!(
            out,
            "  left out: {} more types, {} observations",
            left.len() - 5,
            thousands(rest)
        )?;
    }
    let types: Vec<String> = claude_mem::DEFAULT_TYPES
        .iter()
        .map(|s| s.to_string())
        .collect();
    let r = claude_mem::import(store, path, &types, Kind::Event, 0, queue, dry)?;
    *queued = r.queued;
    let (offer, import) = if dry {
        ("would offer", "would import")
    } else {
        ("offered", "imported")
    };
    if r.queued > 0 {
        writeln!(
            out,
            "  {offer} {} for your approval: the newest with the most to say, as decisions and rules",
            thousands(r.queued)
        )?;
    }
    writeln!(
        out,
        "  {import} {} as events: found by search, never shown at session start",
        thousands(r.created)
    )?;
    writeln!(
        out,
        "  already here {}, in the approval queue before {}, deleted or rejected {}, skipped {}{}",
        thousands(r.unchanged),
        thousands(r.in_queue),
        thousands(r.forgotten),
        thousands(r.skipped),
        if r.repeated > 0 {
            format!(", recorded twice {}", thousands(r.repeated))
        } else {
            String::new()
        }
    )?;
    if !r.projects.is_empty() {
        let mut by: Vec<(&String, &usize)> = r.projects.iter().collect();
        by.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let shown: Vec<String> = by
            .iter()
            .take(6)
            .map(|(p, n)| format!("{} {}", project_name(p), thousands(**n)))
            .collect();
        let more = if by.len() > 6 {
            format!(" and {} more", by.len() - 6)
        } else {
            String::new()
        };
        writeln!(
            out,
            "  by project (from the files each one touched): {}{more}",
            shown.join(", ")
        )?;
    }
    Ok(())
}

/// The note files (`*.md` but the index) in a memory folder.
fn note_names(folder: &Path) -> Vec<String> {
    std::fs::read_dir(folder)
        .map(|it| {
            it.filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".md") && n != "MEMORY.md")
                .collect()
        })
        .unwrap_or_default()
}

/// Types claude-mem writes that say why they are left out.
fn left_out_reason(obs_type: &str) -> &'static str {
    match obs_type {
        "discovery" | "change" | "feature" | "bugfix" | "refactor" => "what one session saw or did",
        _ => "not a decision or a pitfall",
    }
}

/// Find the sources, report, and with `apply` import. Returns whether
/// anything was found.
pub fn run(
    store: &Store,
    sources: &Sources,
    queue: usize,
    apply: bool,
    out: &mut dyn Write,
) -> Result<bool> {
    let (cm, projects, settings) = sources.resolve();
    let dry = !apply;
    let mut found = false;
    writeln!(
        out,
        "{}",
        if dry {
            "Muistio migration: what was found and what would come in. Nothing has been imported."
        } else {
            "Muistio migration"
        }
    )?;

    let mut queued = 0;
    let mut unreadable = None;
    match cm.as_deref().filter(|p| p.is_file()) {
        Some(path) => {
            found = true;
            writeln!(out, "\nclaude-mem  {}", path.display())?;
            // A database this cannot read stops only its own part: the
            // memory folders below are still brought in.
            if let Err(e) = claude_mem_part(store, path, queue, dry, &mut queued, out) {
                writeln!(out, "  cannot read it: {e:#}")?;
                unreadable = Some(e);
            }
        }
        None => writeln!(out, "\nclaude-mem  not found")?,
    }

    let folders = projects.as_deref().map(memory_folders).unwrap_or_default();
    if folders.is_empty() {
        writeln!(out, "\nClaude Code memory folders  none found")?;
    } else {
        found = true;
        writeln!(
            out,
            "\nClaude Code memory folders  {}",
            projects.as_deref().unwrap_or(Path::new("")).display()
        )?;
        // A note's key is its file name: names found in two folders are
        // left out everywhere (the winner would follow the folders' order,
        // and flip on the next run) and named, every run.
        let mut seen: std::collections::BTreeMap<String, Vec<&PathBuf>> = Default::default();
        for folder in &folders {
            for name in note_names(folder) {
                seen.entry(name).or_default().push(folder);
            }
        }
        // The same file copied into several folders (or one folder reached
        // twice) is one note: only names whose contents differ clash.
        let shared: std::collections::BTreeSet<String> = seen
            .iter()
            .filter(|(name, at)| {
                let mut texts = at.iter().map(|f| std::fs::read(f.join(name)).ok());
                let first = texts.next().flatten();
                texts.any(|t| t != first)
            })
            .map(|(n, _)| n.clone())
            .collect();
        for name in &shared {
            // Deleted here: renaming would bring it back, so it is only named.
            let key = format!("{}{name}", crate::import::SOURCE_PREFIX);
            if store.deleted_source(&key)?.is_some() {
                writeln!(
                    out,
                    "  not imported, deleted here and in more than one folder: {name}"
                )?;
                continue;
            }
            writeln!(out, "  not imported, rename one of them: {name} is in")?;
            for folder in &seen[name] {
                writeln!(out, "    {}", folder.join(name).display())?;
            }
        }
        for folder in &folders {
            let r = crate::import::import_dir_except(store, folder, None, dry, &shared)?;
            let name = folder
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            writeln!(
                out,
                "  {name}: {} notes; {} {}, {} {}, unchanged {}{}",
                r.note_files,
                if dry { "would add" } else { "added" },
                r.created,
                if dry { "update" } else { "updated" },
                r.updated,
                r.unchanged,
                if r.skipped.is_empty() {
                    String::new()
                } else {
                    format!(", skipped {}", r.skipped.len())
                }
            )?;
            // Why each was skipped (the names in two folders are listed above).
            for (file, why) in &r.skipped {
                if why != crate::import::NAME_IN_TWO_FOLDERS {
                    writeln!(out, "    skipped {file}: {why}")?;
                }
            }
        }
    }

    if !found {
        writeln!(out, "\nNothing to migrate.")?;
        return Ok(false);
    }
    if let Some(e) = unreadable {
        return Err(e.context("claude-mem's database could not be read; the rest is done"));
    }
    writeln!(out)?;
    if dry {
        writeln!(out, "Run `muistio migrate --apply` to bring this in.")?;
    } else {
        if queued > 0 {
            writeln!(
                out,
                "Next: approve the ones worth keeping in the panel (`muistio serve`) or with `muistio suggestions` and `muistio approve <id>`."
            )?;
        }
        writeln!(
            out,
            "Running `muistio migrate --apply` again later adds only what is new."
        )?;
    }
    if settings.as_deref().is_some_and(claude_mem_plugin_on) {
        writeln!(
            out,
            "claude-mem is still on in Claude Code, so both tools add context to every session. Turn its plugin off (`/plugin` in Claude Code) when you no longer need it."
        )?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn numbers_and_project_names_read_well() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(project_name(""), "global");
        assert_eq!(project_name("c:/work/shop/"), "shop");
        assert_eq!(project_name("/home/me/app"), "app");
    }

    fn setup(dir: &Path) -> Sources {
        let cm = dir.join("claude-mem.db");
        let c = Connection::open(&cm).unwrap();
        let long =
            "Totals drifted while two files held the rates, so one file holds them. ".repeat(4);
        c.execute_batch(&format!(
            "CREATE TABLE sdk_sessions (memory_session_id TEXT, cwd TEXT);
             CREATE TABLE observations (id INTEGER PRIMARY KEY, memory_session_id TEXT, type TEXT,
               title TEXT, subtitle TEXT, narrative TEXT, facts TEXT, text TEXT);
             INSERT INTO observations VALUES
               (1, 's', 'discovery', 'Read the config', NULL, 'n', NULL, NULL),
               (2, 's', 'decision', 'One rates file', NULL, '{long}', NULL, NULL),
               (3, 's', 'gotcha', 'Cache keys need the locale', NULL, 'short', NULL, NULL),
               (4, 's', 'decision</parameter>', 'Odd type from a model', NULL, 'n', NULL, NULL);"
        ))
        .unwrap();
        let memory = dir.join("projects").join("C--work-shop").join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        std::fs::write(
            memory.join("deploy-rule.md"),
            "---\nname: deploy-rule\ndescription: Deploy to staging first\ntype: feedback\n---\nStaging before production, every time.\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("projects").join("C--empty").join("memory")).unwrap();
        let settings = dir.join("settings.json");
        std::fs::write(
            &settings,
            r#"{"enabledPlugins":{"claude-mem@thedotmack":true}}"#,
        )
        .unwrap();
        Sources {
            claude_mem: Some(cm),
            claude_dir: Some(dir.join("projects")),
            claude_settings: Some(settings),
        }
    }

    fn report(store: &Store, sources: &Sources, apply: bool) -> String {
        let mut out = Vec::new();
        run(store, sources, 1, apply, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn the_report_writes_nothing_and_apply_brings_in_what_it_said() {
        let dir = tempfile::tempdir().unwrap();
        let sources = setup(dir.path());
        let store = Store::open_in_memory().unwrap();

        let dry = report(&store, &sources, false);
        assert!(dry.contains("Nothing has been imported"), "{dry}");
        assert!(
            dry.contains("4 observations; taken: decision 2, gotcha 1"),
            "{dry}"
        );
        assert!(
            !dry.contains("</parameter>"),
            "markup after a type is cut off: {dry}"
        );
        assert!(
            dry.contains("left out: discovery 1 (what one session saw or did)"),
            "{dry}"
        );
        assert!(dry.contains("would offer 1 for your approval"), "{dry}");
        assert!(dry.contains("would import 2 as events"), "{dry}");
        assert!(dry.contains("C--work-shop: 1 notes; would add 1"), "{dry}");
        assert!(
            !dry.contains("C--empty"),
            "a folder without notes is not listed"
        );
        assert!(dry.contains("Turn its plugin off"), "{dry}");
        assert_eq!(store.doctor().unwrap().memory_count, 0);
        assert!(
            store
                .suggestions(crate::model::SuggestionStatus::Pending)
                .unwrap()
                .is_empty()
        );

        let done = report(&store, &sources, true);
        assert!(done.contains("offered 1 for your approval"), "{done}");
        assert!(done.contains("imported 2 as events"), "{done}");
        assert!(done.contains("C--work-shop: 1 notes; added 1"), "{done}");
        assert!(done.contains("muistio serve"), "{done}");
        assert_eq!(store.doctor().unwrap().memory_count, 3);
        let pending = store
            .suggestions(crate::model::SuggestionStatus::Pending)
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].title, "One rates file");

        let again = report(&store, &sources, true);
        assert!(again.contains("imported 0 as events"), "{again}");
        assert!(
            again.contains("already here 2, in the approval queue before 1"),
            "{again}"
        );
        assert!(!again.contains("offered"), "one batch only: {again}");
    }

    #[test]
    fn nothing_found_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let sources = Sources {
            claude_mem: Some(dir.path().join("none.db")),
            claude_dir: Some(dir.path().join("none")),
            claude_settings: Some(dir.path().join("none.json")),
        };
        let mut out = Vec::new();
        assert!(!run(&store, &sources, 50, false, &mut out).unwrap());
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("claude-mem  not found"), "{text}");
        assert!(text.contains("Nothing to migrate."), "{text}");
    }

    #[test]
    fn a_claude_mem_database_it_cannot_read_does_not_stop_the_folders() {
        let dir = tempfile::tempdir().unwrap();
        let mut sources = setup(dir.path());
        let broken = dir.path().join("broken.db");
        std::fs::write(&broken, "this is not a database").unwrap();
        sources.claude_mem = Some(broken);
        let store = Store::open_in_memory().unwrap();
        let mut out = Vec::new();
        let err = run(&store, &sources, 50, true, &mut out).unwrap_err();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("cannot read it"), "{text}");
        assert!(text.contains("C--work-shop: 1 notes; added 1"), "{text}");
        assert!(format!("{err:#}").contains("the rest is done"), "{err:#}");
        assert_eq!(store.doctor().unwrap().memory_count, 1);
    }

    #[test]
    fn the_local_settings_file_decides_whether_claude_mem_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("settings.json");
        let local = dir.path().join("settings.local.json");
        let on = r#"{"enabledPlugins":{"claude-mem@thedotmack":true}}"#;
        let off = r#"{"enabledPlugins":{"claude-mem@thedotmack":false}}"#;
        std::fs::write(&user, on).unwrap();
        assert!(claude_mem_plugin_on(&user));
        std::fs::write(&local, off).unwrap();
        assert!(!claude_mem_plugin_on(&user));
        std::fs::write(&user, "{}").unwrap();
        std::fs::write(&local, on).unwrap();
        assert!(claude_mem_plugin_on(&user));
    }

    #[test]
    fn a_note_name_in_two_folders_overwrites_neither() {
        let dir = tempfile::tempdir().unwrap();
        let sources = setup(dir.path());
        let store = Store::open_in_memory().unwrap();
        report(&store, &sources, true);
        let first = store.list(&crate::store::ListFilter::default()).unwrap();
        let shop = first
            .iter()
            .find(|m| m.source_key.as_deref() == Some("claude-memory:deploy-rule.md"))
            .unwrap()
            .clone();
        // A second project's folder gets a different note by the same name.
        let blog = dir
            .path()
            .join("projects")
            .join("C--work-blog")
            .join("memory");
        std::fs::create_dir_all(&blog).unwrap();
        std::fs::write(
            blog.join("deploy-rule.md"),
            "---\nname: deploy-rule\ndescription: Deploy the blog on Mondays\ntype: feedback\n---\nMondays only.\n",
        )
        .unwrap();
        for apply in [false, true, true] {
            let text = report(&store, &sources, apply);
            assert!(
                text.contains("not imported, rename one of them: deploy-rule.md is in"),
                "{text}"
            );
            assert!(text.contains("C--work-blog"), "{text}");
            let now = store.list(&crate::store::ListFilter::default()).unwrap();
            let same = now.iter().find(|m| m.id == shop.id).unwrap();
            assert_eq!(
                (&same.title, &same.body, &same.source_key, &same.updated_at),
                (&shop.title, &shop.body, &shop.source_key, &shop.updated_at),
                "the note already here is never written"
            );
            assert!(
                !text.contains("updated 1") && !text.contains("update 1"),
                "{text}"
            );
            assert!(!now.iter().any(|m| m.title.contains("Mondays")));
        }
        // Renamed, it comes in.
        std::fs::rename(blog.join("deploy-rule.md"), blog.join("blog-deploy.md")).unwrap();
        let text = report(&store, &sources, true);
        assert!(!text.contains("rename one of them"), "{text}");
        let now = store.list(&crate::store::ListFilter::default()).unwrap();
        assert!(now.iter().any(|m| m.title.contains("Mondays")));
    }

    #[test]
    fn copies_are_one_note_and_a_skip_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let sources = setup(dir.path());
        let shop = dir
            .path()
            .join("projects")
            .join("C--work-shop")
            .join("memory");
        // The same file in a second folder is the same note.
        let copy = dir
            .path()
            .join("projects")
            .join("C--work-copy")
            .join("memory");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::copy(shop.join("deploy-rule.md"), copy.join("deploy-rule.md")).unwrap();
        let store = Store::open_in_memory().unwrap();
        let text = report(&store, &sources, true);
        assert!(!text.contains("rename one of them"), "{text}");
        assert!(text.contains("C--work-copy: 1 notes; added 1"), "{text}");
        assert!(
            text.contains("C--work-shop: 1 notes; added 0, updated 0, unchanged 1"),
            "{text}"
        );
        // A note imported earlier for a project is not taken away, and the
        // report says why.
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join("pinned.md"),
            "---\ndescription: Pinned for the shop\n---\nShop only.\n",
        )
        .unwrap();
        crate::import::import_dir(&store, &other, Some("shop"), false).unwrap();
        std::fs::write(
            shop.join("pinned.md"),
            "---\ndescription: Another pinned note\n---\nOther.\n",
        )
        .unwrap();
        let text = report(&store, &sources, true);
        assert!(
            text.contains("skipped pinned.md: a note by this name was imported for shop"),
            "{text}"
        );
    }

    #[test]
    fn a_shared_name_deleted_here_is_not_offered_for_renaming() {
        let dir = tempfile::tempdir().unwrap();
        let sources = setup(dir.path());
        let store = Store::open_in_memory().unwrap();
        report(&store, &sources, true);
        let id = store
            .list(&crate::store::ListFilter::default())
            .unwrap()
            .into_iter()
            .find(|m| m.source_key.as_deref() == Some("claude-memory:deploy-rule.md"))
            .unwrap()
            .id;
        store.delete(id).unwrap();
        let blog = dir
            .path()
            .join("projects")
            .join("C--work-blog")
            .join("memory");
        std::fs::create_dir_all(&blog).unwrap();
        std::fs::write(
            blog.join("deploy-rule.md"),
            "---\ndescription: Deploy the blog on Mondays\n---\nMondays.\n",
        )
        .unwrap();
        let text = report(&store, &sources, true);
        assert!(
            text.contains("deleted here and in more than one folder: deploy-rule.md"),
            "{text}"
        );
        assert!(!text.contains("rename one of them"), "{text}");
    }
}
