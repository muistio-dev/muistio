//! Command line subcommands. Each writes human-readable text to `out`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};

use crate::anchor;
use crate::cli::{Cli, Command, ScopeArgs};
use crate::eval::{self, EvalFile};
use crate::gate::{self, Approval, ApproveEdits};
use crate::hook;
use crate::inject::clip;
use crate::model::{Memory, NewMemory, Scope, Status, SuggestionStatus};
use crate::paths::{self, detect_project, normalize_path};
use crate::search;
use crate::store::{ListFilter, Store, julian_now};
use crate::verify::{self, Depth};

pub fn cwd() -> Result<PathBuf> {
    std::env::current_dir()
        .map(|c| crate::paths::physical(&c))
        .context("cannot read the current directory")
}

/// Resolve `--project` / `--all-projects` into a scope.
pub fn scope_of(args: &ScopeArgs, cwd: &Path) -> Scope {
    if args.all_projects {
        Scope::All
    } else {
        Scope::Project(project_key(args.project.as_deref(), cwd))
    }
}

/// The project key for an explicit `--project` path, or the current one.
pub fn project_key(explicit: Option<&Path>, cwd: &Path) -> String {
    match explicit {
        Some(p) => normalize_path(p, cwd),
        None => detect_project(cwd),
    }
}

fn status_label(m: &Memory) -> String {
    match m.status {
        Status::Suspect => "SUSPECT".to_string(),
        s => s.to_string(),
    }
}

/// Estimated tokens of a memory shown in full (`show`): what opening it
/// costs, so a reader of search results can choose what to open.
pub fn full_tokens(m: &Memory) -> u32 {
    let body = if m.body.trim() == m.title.trim() {
        ""
    } else {
        &m.body
    };
    crate::budget::estimate_tokens(&m.title) + crate::budget::estimate_tokens(body)
}

pub fn write_memory_line(out: &mut dyn Write, m: &Memory) -> Result<()> {
    writeln!(
        out,
        "#{:<5} {:<8} {:<8} {}",
        m.id,
        m.kind.as_str(),
        status_label(m),
        clip(&m.title, 90)
    )?;
    Ok(())
}

pub fn write_memory_full(out: &mut dyn Write, m: &Memory) -> Result<()> {
    writeln!(
        out,
        "#{} {} [{}] {}",
        m.id,
        m.kind,
        status_label(m),
        m.title
    )?;
    writeln!(
        out,
        "project : {}",
        m.project.as_deref().unwrap_or("(global)")
    )?;
    writeln!(out, "origin  : {}", m.origin)?;
    writeln!(out, "created : {}", m.created_at)?;
    if let Some(u) = &m.updated_at {
        writeln!(out, "updated : {u}")?;
    }
    if let Some(r) = &m.status_reason {
        writeln!(out, "reason  : {r}")?;
    }
    if let Some(k) = &m.source_key {
        writeln!(out, "source  : {k}")?;
    }
    if !m.aliases.is_empty() {
        writeln!(out, "aliases : {}", m.aliases.join(", "))?;
    }
    for a in &m.anchors {
        write!(out, "anchor  : {} {} [{}]", a.kind, a.target, a.state)?;
        if let Some(r) = &a.reason {
            write!(out, " {r}")?;
        }
        if let Some(c) = &a.checked_at {
            write!(out, " (checked {c})")?;
        }
        writeln!(out)?;
    }
    writeln!(out)?;
    writeln!(out, "{}", m.body)?;
    Ok(())
}

/// Open a file or address in the default browser; false if that failed.
fn open_in_browser(target: &str) -> bool {
    let status = if cfg!(windows) {
        std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(target)
            .status()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(target).status()
    } else {
        std::process::Command::new("xdg-open").arg(target).status()
    };
    status.is_ok_and(|s| s.success())
}

/// This program's path as hooks should call it: forward slashes, without
/// Windows' `\\?\` prefix.
fn this_program() -> Result<String> {
    Ok(std::env::current_exe()?
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/"))
}

/// `muistio install` / `muistio uninstall`.
fn install_command(
    agent: crate::agents::Agent,
    dry_run: bool,
    mcp: bool,
    add: bool,
    out: &mut dyn Write,
) -> Result<ExitCode> {
    use crate::install;
    let home = std::env::home_dir().context("cannot find the home directory")?;
    let exe = this_program()?;
    if add && (exe.contains("/target/debug/") || exe.contains("/target/release/")) {
        writeln!(
            out,
            "warning: {exe} is a build output; hooks will break when it is rebuilt or \
             cleaned. Install from a stable place (cargo install, or a release binary)."
        )?;
    }
    let changes = if add {
        install::plan_install(agent, &home, &exe, mcp)?
    } else {
        install::plan_uninstall(agent, &home, mcp)?
    };
    let verb = if dry_run { "would change" } else { "changed" };
    let mut changed = 0;
    for change in &changes {
        match &change.new_text {
            None => writeln!(out, "unchanged {}", change.path.display())?,
            Some(text) => {
                changed += 1;
                if dry_run {
                    writeln!(out, "{verb} {}:\n{text}", change.path.display())?;
                } else {
                    match install::write_change(change)? {
                        Some(backup) => writeln!(
                            out,
                            "{verb} {} (previous version: {})",
                            change.path.display(),
                            backup.display()
                        )?,
                        None => writeln!(out, "created {}", change.path.display())?,
                    }
                }
            }
        }
    }
    if mcp && let Some(argv) = install::mcp_cli(agent, &exe, add) {
        let shown = argv.join(" ");
        // An existing registration is never removed by install: the owner
        // may have given it env or arguments that a new `add` would drop.
        let registered = add
            .then(|| install::cli_mcp_registration(agent, &home))
            .flatten();
        let same = |c: &str| c.replace('\\', "/").eq_ignore_ascii_case(&exe);
        match registered {
            Some(Some(cmd)) if same(&cmd) => writeln!(out, "MCP server already registered")?,
            Some(Some(cmd)) => writeln!(
                out,
                "MCP server already registered with {cmd}, not with this program; to change \
                 that: {} && {shown}",
                install::mcp_cli(agent, &exe, false)
                    .unwrap_or_default()
                    .join(" ")
            )?,
            Some(None) => writeln!(out, "MCP server already registered (left as it is)")?,
            None if dry_run => writeln!(out, "would run: {shown}")?,
            None => match run_quiet(&argv) {
                Ok(true) => writeln!(out, "ran: {shown}")?,
                Ok(false) if !add => writeln!(out, "no MCP server to remove ({shown} found none)")?,
                Ok(false) => writeln!(
                    out,
                    "failed: {shown}\nrun it yourself to register the MCP server"
                )?,
                Err(_) => writeln!(
                    out,
                    "{} is not on PATH; run this yourself to {} the MCP server:\n  {shown}",
                    argv[0],
                    if add { "register" } else { "remove" }
                )?,
            },
        }
    }
    if add && !dry_run {
        writeln!(
            out,
            "{} hooks for {agent} point at {exe}. Start a new session to load them; \
             `muistio doctor` checks the setup.",
            if changed == 0 {
                "Already installed:"
            } else {
                "Installed:"
            }
        )?;
        if let Some(note) = crate::agents::install_note(agent) {
            writeln!(out, "{note}")?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The full path of `program` found on `PATH` (with `PATHEXT` on Windows,
/// where `claude` and `codex` are `.cmd` shims), so it can be run directly
/// rather than through a shell.
fn find_on_path(program: &str) -> Option<PathBuf> {
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| {
        exts.iter()
            .map(|e| dir.join(format!("{program}{e}")))
            .find(|p| p.is_file())
    })
}

/// Run a command with its output discarded: whether it succeeded, or a
/// `NotFound` error when the program is not on `PATH`. The program is run
/// directly (Rust quotes the arguments of a `.cmd` safely), not through
/// `cmd /C`, which would split a path holding `&`.
fn run_quiet(argv: &[String]) -> std::io::Result<bool> {
    let program =
        find_on_path(&argv[0]).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
    std::process::Command::new(program)
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
}

pub fn run(cli: Cli, out: &mut dyn Write) -> Result<ExitCode> {
    // Hooks handle every error themselves (log, exit 0): resolve nothing here.
    if let Command::Statusline = &cli.command {
        return Ok(crate::statusline::main(
            cli.db.as_deref(),
            &mut std::io::stdin().lock(),
            out,
        ));
    }
    if let Command::Hook { event, agent } = &cli.command {
        return Ok(hook::main(
            event,
            *agent,
            cli.db.as_deref(),
            &mut std::io::stdin().lock(),
            out,
        ));
    }
    match cli.command {
        Command::Install {
            agent,
            dry_run,
            no_mcp,
        } => return install_command(agent, dry_run, !no_mcp, true, out),
        Command::Uninstall {
            agent,
            dry_run,
            no_mcp,
        } => return install_command(agent, dry_run, !no_mcp, false, out),
        _ => {}
    }
    let db_path = paths::database_path(cli.db.as_deref())?;
    match cli.command {
        Command::Doctor { days, all } => {
            let store = Store::open(&db_path)?;
            let report = store.doctor()?;
            writeln!(out, "database : {}", db_path.display())?;
            writeln!(out, "schema   : v{}", report.schema_version)?;
            writeln!(out, "memories : {}", report.memory_count)?;
            writeln!(
                out,
                "fts5     : {}",
                if report.fts5 { "ok" } else { "MISSING" }
            )?;
            let (secret_m, secret_s) = gate::unscrubbed(&store)?;
            writeln!(
                out,
                "secrets  : {}{}",
                secret_m.len() + secret_s.len(),
                if secret_m.len() + secret_s.len() > 0 {
                    " stored before redaction (`muistio scrub` lists them, `--apply` removes them)"
                } else {
                    ""
                }
            )?;
            if let Some(home) = std::env::home_dir() {
                let exe = this_program()?;
                for setup in crate::install::setups(&home) {
                    let problems = setup.problems(&exe);
                    writeln!(
                        out,
                        "{:<9}: hooks {}/{}{}{}",
                        setup.agent.to_string(),
                        setup.events_found.len(),
                        setup.events_found.len() + setup.events_missing.len(),
                        match setup.mcp {
                            Some(true) => ", MCP registered",
                            Some(false) => ", MCP not registered",
                            None => "",
                        },
                        if problems.is_empty() { ", ok" } else { "" }
                    )?;
                    for p in problems {
                        writeln!(out, "           {p}")?;
                    }
                }
            }
            let f = crate::doctor::analyse(&store, julian_now(), days)?;
            let show = |n: usize| if all { n } else { n.min(20) };
            let title = |id: i64| -> Result<String> {
                Ok(store
                    .get(id)?
                    .map(|m| clip(&m.title, 60))
                    .unwrap_or_default())
            };
            writeln!(
                out,
                "\nnear-duplicates: {} (merge with `muistio merge <keep> <other>`)",
                f.duplicates.len()
            )?;
            for p in &f.duplicates[..show(f.duplicates.len())] {
                writeln!(out, "  #{} ~ #{}  {}", p.a, p.b, p.reason)?;
                writeln!(
                    out,
                    "      #{}: {}\n      #{}: {}",
                    p.a,
                    title(p.a)?,
                    p.b,
                    title(p.b)?
                )?;
            }
            writeln!(
                out,
                "\ncontradiction candidates: {} (check by hand; nothing is resolved automatically; \
                 `muistio keep-both <a> <b>` once checked)",
                f.contradictions.len()
            )?;
            for p in &f.contradictions[..show(f.contradictions.len())] {
                writeln!(out, "  #{} vs #{}  {}", p.a, p.b, p.reason)?;
                writeln!(
                    out,
                    "      #{}: {}\n      #{}: {}",
                    p.a,
                    title(p.a)?,
                    p.b,
                    title(p.b)?
                )?;
            }
            writeln!(
                out,
                "\nretirement candidates: {} (retire with `muistio retire <id>...`)",
                f.retire.len()
            )?;
            for c in &f.retire[..show(f.retire.len())] {
                writeln!(out, "  #{}  {}: {}", c.id, c.reason, title(c.id)?)?;
            }
            if f.kept > 0 {
                writeln!(
                    out,
                    "\nchecked and kept as two: {} pair(s) not listed{}",
                    f.kept,
                    if all {
                        ""
                    } else {
                        " (`--all` lists every kept pair)"
                    }
                )?;
            }
            if all {
                for (a, b, _, at) in store.kept_pairs()? {
                    writeln!(
                        out,
                        "  #{a} & #{b}  kept {}  (undo: `muistio keep-both {a} {b} --undo`)",
                        at.get(..10).unwrap_or(&at)
                    )?;
                    writeln!(out, "      #{a}: {}\n      #{b}: {}", title(a)?, title(b)?)?;
                }
            }
            Ok(if report.fts5 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Remember {
            kind,
            title,
            body,
            project,
            global,
            anchors,
            aliases,
        } => {
            let cwd = cwd()?;
            let body = match body.as_deref() {
                Some("-") => {
                    let mut s = String::new();
                    std::io::stdin()
                        .read_to_string(&mut s)
                        .context("cannot read body from stdin")?;
                    s.trim_end().to_string()
                }
                Some(b) => b.to_string(),
                None => title.clone(),
            };
            let anchors = anchors
                .iter()
                .map(|spec| anchor::resolve(spec, &cwd))
                .collect::<Result<Vec<_>>>()?;
            let new = NewMemory {
                kind,
                title,
                body,
                project: (!global).then(|| project_key(project.as_deref(), &cwd)),
                anchors,
                source_key: None,
                aliases,
            };
            let store = Store::open(&db_path)?;
            let namesakes = gate::namesakes(&store, &new)?;
            let id = gate::write(&store, &new, Approval::Explicit)?.id();
            writeln!(out, "remembered #{id}")?;
            if let Some(note) = namesake_note(id, &namesakes) {
                writeln!(out, "{note}")?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Alias {
            id,
            add,
            remove,
            clear,
        } => {
            let store = Store::open(&db_path)?;
            let aliases = if add.is_empty() && remove.is_empty() && !clear {
                match store.get(id)? {
                    Some(m) => m.aliases,
                    None => bail!("no memory #{id}"),
                }
            } else {
                gate::edit_aliases(&store, id, &add, &remove, clear)?
            };
            if aliases.is_empty() {
                writeln!(out, "#{id} has no aliases")?;
            } else {
                writeln!(out, "#{id} aliases: {}", aliases.join(", "))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Search {
            query,
            limit,
            scope,
        } => {
            let store = Store::open(&db_path)?;
            let scope = scope_of(&scope, &cwd()?);
            let hits = search::search(&store, &query.join(" "), &scope, julian_now(), limit)?;
            let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
            let memories = store.get_many(&ids)?;
            if memories.is_empty() {
                writeln!(out, "no matching memories")?;
            }
            if !memories.is_empty() {
                writeln!(out, " score  tok  id     kind     status   title")?;
            }
            for (m, h) in memories.iter().zip(&hits) {
                write!(out, "{:>6.2} {:>4} ", h.score, full_tokens(m))?;
                write_memory_line(out, m)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Timeline {
            id,
            before,
            after,
            scope,
        } => {
            let store = Store::open(&db_path)?;
            let scope = scope_of(&scope, &cwd()?);
            let ids = store.timeline(id, &scope, before, after)?;
            if ids.is_empty() {
                bail!("no memory #{id}");
            }
            for m in store.get_many(&ids)? {
                let mark = if m.id == id { ">" } else { " " };
                write!(out, "{mark} {} ", m.created_at.get(..10).unwrap_or(""))?;
                write_memory_line(out, &m)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Show { id } => {
            let store = Store::open(&db_path)?;
            match store.get(id)? {
                Some(m) => {
                    write_memory_full(out, &m)?;
                    Ok(ExitCode::SUCCESS)
                }
                None => bail!("no memory #{id}"),
            }
        }
        Command::List {
            kind,
            retired,
            suspect,
            limit,
            scope,
        } => {
            let store = Store::open(&db_path)?;
            let statuses = if retired {
                vec![Status::Active, Status::Suspect, Status::Retired]
            } else if suspect {
                vec![Status::Suspect]
            } else {
                Vec::new()
            };
            let filter = ListFilter {
                scope: scope_of(&scope, &cwd()?),
                kind,
                statuses,
                limit,
            };
            let memories = store.list(&filter)?;
            if memories.is_empty() {
                writeln!(out, "no memories")?;
            }
            for m in &memories {
                write_memory_line(out, m)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Forget { id, hard, reason } => {
            let store = Store::open(&db_path)?;
            if hard {
                if !store.delete(id)? {
                    bail!("no memory #{id}");
                }
                writeln!(out, "deleted #{id}")?;
            } else {
                if !store.retire(id, reason.as_deref())? {
                    bail!("no active or suspect memory #{id}");
                }
                writeln!(out, "retired #{id} (use --hard to delete it permanently)")?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Scrub { apply } => {
            let store = Store::open(&db_path)?;
            let (memories, suggestions) = gate::unscrubbed(&store)?;
            let ids = |v: &[i64]| {
                v.iter()
                    .map(|i| format!("#{i}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            writeln!(
                out,
                "memories with private text or secrets   : {} {}",
                memories.len(),
                ids(&memories)
            )?;
            writeln!(
                out,
                "suggestions with private text or secrets: {} {}",
                suggestions.len(),
                ids(&suggestions)
            )?;
            if apply {
                let (m, s) = gate::scrub_stored(&store)?;
                writeln!(out, "scrubbed {m} memories and {s} suggestions")?;
            } else if !memories.is_empty() || !suggestions.is_empty() {
                writeln!(out, "rewrite them with `muistio scrub --apply`")?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Migrate {
            apply,
            claude_mem,
            claude_dir,
            queue,
        } => {
            let store = Store::open(&db_path)?;
            let sources = crate::migrate::Sources {
                claude_mem,
                claude_dir,
                claude_settings: None,
            };
            crate::migrate::run(&store, &sources, queue, apply, out)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::ImportClaudeMem {
            source,
            types,
            kind,
            limit,
            dry_run,
        } => {
            let source = match source {
                Some(s) => s,
                None => std::env::home_dir()
                    .context("cannot find the home directory; pass --source")?
                    .join(".claude-mem")
                    .join("claude-mem.db"),
            };
            let store = Store::open(&db_path)?;
            let r = crate::claude_mem::import(&store, &source, &types, kind, limit, 0, dry_run)?;
            let verb = if dry_run { "would import" } else { "imported" };
            writeln!(
                out,
                "{verb} {} ({}), already present {}, deleted with forget --hard {}, skipped {}",
                r.created,
                types.join(", "),
                r.unchanged,
                r.forgotten,
                r.skipped
            )?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Worklog {
            query,
            days,
            limit,
            all_projects,
        } => {
            let store = Store::open(&db_path)?;
            let project = (!all_projects).then(|| detect_project(&cwd().unwrap_or_default()));
            let list = crate::worklog::sessions(
                &store,
                project.as_deref(),
                days,
                query.as_deref(),
                limit,
            )?;
            if list.is_empty() {
                writeln!(out, "no sessions with edits in the last {days} days")?;
            }
            for w in &list {
                writeln!(out, "{}", crate::worklog::render(w, 12, 10))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Serve {
            port,
            open,
            stop,
            new_token,
        } => {
            if stop {
                if crate::serve::stop(&db_path)? {
                    writeln!(out, "Muistio panel stopped")?;
                } else {
                    writeln!(out, "no Muistio panel runs for this store")?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            if new_token {
                if crate::serve::live_url(&db_path).is_some() {
                    bail!("stop the running panel first: `muistio serve --stop`");
                }
                crate::serve::panel_token(&db_path, true)?;
            }
            let mut panel = match crate::serve::Panel::bind(&db_path, port) {
                Ok(p) => p,
                Err(e) => {
                    // The address is taken: by this store's own panel (say
                    // one a session start began), or by another program.
                    if let Some(url) = crate::serve::live_url(&db_path) {
                        writeln!(out, "Muistio panel already runs: {url}")?;
                        if open && !open_in_browser(&url) {
                            writeln!(out, "could not open a browser; open the address yourself")?;
                        }
                        return Ok(ExitCode::SUCCESS);
                    }
                    return Err(e.context(format!(
                        "port {port} is in use by another program; choose one with --port"
                    )));
                }
            };
            let url = panel.url();
            // Lets the session-start hook show the link; removed on exit.
            let _published = panel.publish(&db_path)?;
            writeln!(out, "Muistio panel: {url}")?;
            out.flush()?;
            // Past the address, output is a courtesy: whoever started the
            // panel may have read the first line and closed the pipe
            // (`muistio serve | head -1`), and the panel must go on.
            let _ = writeln!(
                out,
                "Only this machine can reach it; the link carries its access token (the same every launch; `--new-token` changes it). Ctrl+C or `muistio serve --stop` stops it."
            )
            .and_then(|()| out.flush());
            if open && !open_in_browser(&url) {
                let _ = writeln!(out, "could not open a browser; open the address yourself")
                    .and_then(|()| out.flush());
            }
            panel.run()?;
            Ok(ExitCode::SUCCESS)
        }
        Command::View { output, open } => {
            let store = Store::open(&db_path)?;
            let path = match output {
                Some(p) => p,
                None => db_path.with_file_name("view.html"),
            };
            std::fs::write(&path, crate::view::page(&store)?)
                .with_context(|| format!("cannot write {}", path.display()))?;
            writeln!(out, "wrote {}", path.display())?;
            if open && !open_in_browser(&path.to_string_lossy()) {
                writeln!(out, "could not open a browser; open the file yourself")?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Sync { dir } => {
            let dir = match dir.or_else(|| std::env::var_os("MUISTIO_SYNC_DIR").map(PathBuf::from))
            {
                Some(d) => d,
                None => anyhow::bail!("give a folder, or set MUISTIO_SYNC_DIR"),
            };
            let store = Store::open(&db_path)?;
            let r = crate::sync::sync(&store, &dir)?;
            writeln!(
                out,
                "created {}, updated {}, retired {}, deleted {}, files written {}{}",
                r.created,
                r.updated,
                r.retired,
                r.deleted,
                r.written,
                if r.git.is_empty() {
                    String::new()
                } else {
                    format!("; git: {}", r.git.join(", "))
                }
            )?;
            for (name, why) in &r.skipped {
                writeln!(out, "skipped {name}: {why}")?;
            }
            if !r.future.is_empty() {
                writeln!(
                    out,
                    "warning: {} file(s) are dated in the future ({}): the clock of the \
                     machine that wrote them runs ahead, and its edits win until this \
                     clock catches up",
                    r.future.len(),
                    r.future.join(", ")
                )?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::HookConfig { agent } => {
            let exe = this_program()?;
            writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&crate::agents::config(agent, &exe))?
            )?;
            writeln!(out, "\n{}", crate::agents::config_help(agent))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Export { output, retired } => {
            let store = Store::open(&db_path)?;
            let doc = crate::transfer::export(&store, retired)?;
            let n = doc["memories"].as_array().map_or(0, Vec::len);
            let json = serde_json::to_string_pretty(&doc)?;
            match output {
                Some(path) => {
                    std::fs::write(&path, format!("{json}\n"))
                        .with_context(|| format!("cannot write {}", path.display()))?;
                    writeln!(out, "exported {n} memories to {}", path.display())?;
                }
                None => writeln!(out, "{json}")?,
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Restore { file, dry_run } => {
            let raw = std::fs::read_to_string(&file)
                .with_context(|| format!("cannot read {}", file.display()))?;
            let doc: serde_json::Value = serde_json::from_str(&raw)
                .with_context(|| format!("{} is not JSON", file.display()))?;
            let store = Store::open(&db_path)?;
            let r = crate::transfer::restore(&store, &doc, dry_run)?;
            let verb = if dry_run { "would restore" } else { "restored" };
            writeln!(
                out,
                "{verb} {}, already present {}, skipped {}",
                r.created,
                r.unchanged,
                r.skipped.len()
            )?;
            for (i, why) in &r.skipped {
                writeln!(out, "  entry {i}: {why}")?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Merge { keep, others } => {
            let store = Store::open(&db_path)?;
            gate::merge(&store, keep, &others)?;
            let list: Vec<String> = others.iter().map(|id| format!("#{id}")).collect();
            writeln!(out, "merged {} into #{keep}", list.join(" "))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::KeepBoth { a, b, undo } => {
            let store = Store::open(&db_path)?;
            ensure!(a != b, "#{a} and #{b} are one memory");
            if undo {
                if !store.unkeep_pair(a, b)? {
                    bail!("#{a} and #{b} were not kept as a pair");
                }
                writeln!(out, "#{a} and #{b} are listed by doctor again")?;
                return Ok(ExitCode::SUCCESS);
            }
            let ma = store.get(a)?.with_context(|| format!("no memory #{a}"))?;
            let mb = store.get(b)?.with_context(|| format!("no memory #{b}"))?;
            store.keep_pair(a, b, &crate::doctor::fingerprint(&ma, &mb))?;
            writeln!(
                out,
                "kept #{a} and #{b} as two; doctor lists them again if either is edited \
                 (undo: `muistio keep-both {a} {b} --undo`)"
            )?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Retire { ids, reason } => {
            let store = Store::open(&db_path)?;
            for id in &ids {
                if !store.retire(*id, Some(reason.as_deref().unwrap_or("retired")))? {
                    bail!("no active or suspect memory #{id}");
                }
                writeln!(out, "retired #{id}")?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Suggestions => {
            let store = Store::open(&db_path)?;
            let pending = store.suggestions(SuggestionStatus::Pending)?;
            if pending.is_empty() {
                writeln!(out, "no pending suggestions")?;
            }
            for s in &pending {
                writeln!(out, "#{:<5} {:<8} {}", s.id, s.kind, clip(&s.title, 90))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Approve { id, kind, title } => {
            let store = Store::open(&db_path)?;
            let mid = gate::approve(&store, id, ApproveEdits { kind, title })?;
            writeln!(out, "approved suggestion #{id} as memory #{mid}")?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Reject { id } => {
            let store = Store::open(&db_path)?;
            if !store.reject_suggestion(id)? {
                bail!("no pending suggestion #{id}");
            }
            writeln!(out, "rejected suggestion #{id}")?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Verify { scope } => {
            let store = Store::open(&db_path)?;
            let filter = ListFilter {
                scope: scope_of(&scope, &cwd()?),
                kind: None,
                statuses: Vec::new(),
                limit: 1_000_000,
            };
            let ids: Vec<i64> = store.list(&filter)?.iter().map(|m| m.id).collect();
            let report = verify::verify_memories(&store, &ids, Depth::Full)?;
            writeln!(
                out,
                "checked {} anchors in {} memories",
                report.anchors_checked, report.memories_checked
            )?;
            for (id, reason) in &report.now_suspect {
                writeln!(out, "suspect      #{id}: {reason}")?;
            }
            for (id, old, new) in &report.renamed {
                writeln!(out, "renamed      #{id}: {old} -> {new}")?;
            }
            for id in &report.now_active {
                writeln!(out, "active again #{id}")?;
            }
            for (id, reason) in &report.errors {
                writeln!(out, "not checked  #{id}: {reason}")?;
            }
            let still: Vec<String> = store
                .list(&ListFilter {
                    statuses: vec![Status::Suspect],
                    ..filter
                })?
                .iter()
                .map(|m| format!("#{}", m.id))
                .collect();
            if !still.is_empty() {
                writeln!(out, "suspect now  : {}", still.join(" "))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Hook { .. }
        | Command::Statusline
        | Command::Install { .. }
        | Command::Uninstall { .. } => unreachable!("handled above"),
        Command::Mcp => {
            crate::mcp::serve(&db_path)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Import {
            dir,
            dry_run,
            project,
            quiet,
        } => {
            let cwd = cwd()?;
            let project = project.map(|p| normalize_path(&p, &cwd));
            let store = Store::open(&db_path)?;
            let r = crate::import::import_dir(&store, &dir, project.as_deref(), dry_run)?;
            if quiet {
                for (file, reason) in &r.skipped {
                    eprintln!("muistio import: skipped {file}: {reason}");
                }
                return Ok(ExitCode::SUCCESS);
            }
            let verb = if dry_run { "would " } else { "" };
            writeln!(
                out,
                "{}{} note files in {}",
                if dry_run {
                    "DRY RUN, nothing written. "
                } else {
                    ""
                },
                r.note_files,
                dir.display()
            )?;
            writeln!(
                out,
                "index    : MEMORY.md links {} notes; {} note files are not linked",
                r.index_links, r.not_in_index
            )?;
            for file in &r.missing {
                writeln!(
                    out,
                    "missing  : MEMORY.md links {file}, which is not in the directory"
                )?;
            }
            writeln!(
                out,
                "result   : {verb}create {}, {verb}update {}, unchanged {}, skipped {}",
                r.created,
                r.updated,
                r.unchanged,
                r.skipped.len()
            )?;
            if r.forgotten > 0 {
                writeln!(
                    out,
                    "forgotten: {} notes were deleted with `forget --hard` and left out \
                     (edit a note to import it again)",
                    r.forgotten
                )?;
            }
            for (ty, kinds) in &r.mapping {
                let parts: Vec<String> = kinds.iter().map(|(k, n)| format!("{k} {n}")).collect();
                writeln!(out, "type {:<10}-> {}", ty, parts.join(", "))?;
            }
            writeln!(out, "anchors  : {}", r.anchors)?;
            writeln!(out, "truncated: {}", r.truncated)?;
            if r.gone_from_dir > 0 {
                writeln!(
                    out,
                    "note     : {} imported memories no longer have a file here (left as they are)",
                    r.gone_from_dir
                )?;
            }
            for (file, reason) in &r.skipped {
                writeln!(out, "skipped  : {file}: {reason}")?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Eval {
            file,
            corpus,
            k,
            min_recall,
            min_precision,
            max_forbidden,
            max_silent_failures,
            max_p95_ms,
            json,
            verbose,
        } => {
            let cwd = cwd()?;
            let file = if file.is_absolute() {
                file
            } else {
                cwd.join(file)
            };
            let spec = EvalFile::load(&file)?;
            let base = file.parent().unwrap_or(&cwd).to_path_buf();
            let corpus = corpus
                .map(|c| if c.is_absolute() { c } else { cwd.join(c) })
                .or_else(|| spec.corpus.as_ref().map(|c| base.join(c)));
            let (store, source) = match &corpus {
                Some(dir) => {
                    let project = spec
                        .project
                        .as_deref()
                        .map(|p| normalize_path(Path::new(p), &base));
                    let store = eval::load_corpus(dir, &base, project.as_deref(), &spec.anchors)?;
                    let mut source = format!("corpus {}", dir.display());
                    for extra in &spec.background {
                        let extra = base.join(extra);
                        eval::add_background(&store, &extra, project.as_deref())?;
                        source.push_str(&format!(" + {}", extra.display()));
                    }
                    (store, source)
                }
                None => (
                    Store::open_copy(&db_path)?,
                    format!("copy of {}", db_path.display()),
                ),
            };
            let k = k.or(spec.k).unwrap_or(eval::DEFAULT_K);
            let mut report = eval::run(&store, &spec, &base, k)?;
            let t = &spec.thresholds;
            let thresholds = eval::Thresholds {
                min_recall: min_recall.or(t.min_recall),
                min_precision: min_precision.or(t.min_precision),
                max_forbidden: max_forbidden.or(t.max_forbidden),
                max_silent_failures: max_silent_failures.or(t.max_silent_failures),
                max_p95_ms: max_p95_ms.or(t.max_p95_ms),
            };
            eval::check(&mut report, &thresholds);
            if json {
                writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
            } else {
                writeln!(
                    out,
                    "eval   : {} ({} cases)\nsource : {source} ({} memories)\n",
                    file.display(),
                    report.cases.len(),
                    report.memories
                )?;
                eval::write_text(out, &report, verbose)?;
            }
            Ok(if report.failures.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
    }
}

/// What `remember` says when other memories already have the new one's
/// title, or `None` when none do.
pub fn namesake_note(id: i64, namesakes: &[i64]) -> Option<String> {
    if namesakes.is_empty() {
        return None;
    }
    let others: Vec<String> = namesakes.iter().map(|n| format!("#{n}")).collect();
    Some(format!(
        "note: {} already has this title; if #{id} says the same, combine them: \
         `muistio merge {} {id}`",
        others.join(", "),
        namesakes[0]
    ))
}

/// Whether `err` is a write to a pipe whose reader has closed it.
pub fn is_broken_pipe(err: &anyhow::Error) -> bool {
    err.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
    })
}
