use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::model::Kind;

#[derive(Debug, Parser)]
#[command(
    name = "muistio",
    version,
    about = "One memory for all your coding agents"
)]
pub struct Cli {
    /// Database file. Defaults to $MUISTIO_DB, then ~/.muistio/muistio.db.
    #[arg(long, global = true)]
    pub db: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

/// Which project's memories a command sees.
#[derive(Debug, Clone, clap::Args)]
pub struct ScopeArgs {
    /// Project directory (default: the git root of the current directory).
    #[arg(long, conflicts_with = "all_projects")]
    pub project: Option<PathBuf>,
    /// Look at every project, not just the current one and global memories.
    #[arg(long)]
    pub all_projects: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Store a memory on purpose.
    Remember {
        /// rule | decision | fact | event
        #[arg(long, short)]
        kind: Kind,
        #[arg(long, short)]
        title: String,
        /// Body text; `-` reads it from stdin. Defaults to the title.
        #[arg(long, short)]
        body: Option<String>,
        /// Project directory (default: the git root of the current directory).
        #[arg(long, conflicts_with = "global")]
        project: Option<PathBuf>,
        /// Make the memory global: relevant in every project.
        #[arg(long)]
        global: bool,
        /// Source this memory depends on; repeatable. `path:12-30`, `path`,
        /// `commit:<sha>[@repo]`, `symbol:<name>@<path>`, `url:<https://...>`.
        #[arg(long = "anchor", short)]
        anchors: Vec<String>,
        /// Another word this memory should be found by, e.g. the same term
        /// in another language; repeatable.
        #[arg(long = "alias")]
        aliases: Vec<String>,
    },
    /// Show, add or remove a memory's aliases (searched like its title).
    Alias {
        id: i64,
        /// Aliases to add.
        add: Vec<String>,
        /// Alias to remove; repeatable.
        #[arg(long)]
        remove: Vec<String>,
        /// Remove every alias first.
        #[arg(long)]
        clear: bool,
    },
    /// Search memories (best first).
    Search {
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Show one memory in full, with its anchors.
    Show { id: i64 },
    /// The memories written just before and after one (same scope), oldest
    /// first: what else was decided around then.
    Timeline {
        id: i64,
        #[arg(long, default_value_t = 3)]
        before: usize,
        #[arg(long, default_value_t = 3)]
        after: usize,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// List memories, newest first.
    List {
        #[arg(long, short)]
        kind: Option<Kind>,
        /// Include retired memories.
        #[arg(long)]
        retired: bool,
        /// Only suspect memories.
        #[arg(long, conflicts_with = "retired")]
        suspect: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Retire a memory (kept, never injected again), or delete it with --hard.
    Forget {
        id: i64,
        /// Delete permanently, with anchors and injection history.
        #[arg(long)]
        hard: bool,
        /// Why it is retired (shown by `show`).
        #[arg(long)]
        reason: Option<String>,
    },
    /// Check anchors and mark memories suspect (or active again).
    Verify {
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// List lesson suggestions waiting for approval.
    Suggestions,
    /// Approve a suggested lesson: it becomes a memory.
    Approve {
        id: i64,
        /// Store it as a different kind.
        #[arg(long, short)]
        kind: Option<Kind>,
        /// Store it under a different title.
        #[arg(long, short)]
        title: Option<String>,
    },
    /// Reject a suggested lesson; the same text is not suggested again.
    Reject { id: i64 },
    /// Handle a Claude Code hook event (JSON on stdin).
    Hook {
        /// Hook event name, e.g. SessionStart, PreToolUse.
        event: String,
        /// Whose hook this is: claude, codex, gemini or cursor.
        #[arg(long, default_value = "claude")]
        agent: crate::agents::Agent,
    },
    /// Print the hook configuration to add for an agent (claude, codex,
    /// gemini, cursor), and where it goes. Changes no file.
    HookConfig { agent: crate::agents::Agent },
    /// Add Muistio's hooks and MCP server to an agent's configuration
    /// (Claude Code by default). Other settings are kept; a changed file is
    /// first copied to `<file>.muistio-backup`. Running it again changes
    /// nothing.
    Install {
        /// claude, codex, gemini or cursor.
        #[arg(long, default_value = "claude")]
        agent: crate::agents::Agent,
        /// Show what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Leave the MCP server out.
        #[arg(long)]
        no_mcp: bool,
    },
    /// Remove Muistio's hooks and MCP server from an agent's configuration.
    /// The database is kept.
    Uninstall {
        /// claude, codex, gemini or cursor.
        #[arg(long, default_value = "claude")]
        agent: crate::agents::Agent,
        /// Show what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Leave the MCP server registration alone.
        #[arg(long)]
        no_mcp: bool,
    },
    /// One line for Claude Code's status line (session JSON on stdin):
    /// memories shown and used in this session, files edited, lessons to
    /// review. Prints nothing on any error.
    Statusline,
    /// Run the MCP server over stdio.
    Mcp,
    /// Import Claude Code auto-memory notes (MEMORY.md + one file per note).
    Import {
        dir: PathBuf,
        /// Report what would be imported without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Attach imported memories to this project (default: global).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Print nothing on success; skipped notes go to stderr. For use in a
        /// SessionStart hook, where stdout would become model context.
        #[arg(long, conflicts_with = "dry_run")]
        quiet: bool,
    },
    /// Move over from another memory tool: find claude-mem's database and
    /// Claude Code's memory folders, report what would come in and what
    /// would not, and with --apply bring it in. The first time, the newest
    /// claude-mem decisions and pitfalls with the most to say go to the
    /// approval queue; the rest become searchable events.
    Migrate {
        /// Write: without it, nothing is changed.
        #[arg(long)]
        apply: bool,
        /// The claude-mem database (default ~/.claude-mem/claude-mem.db).
        #[arg(long)]
        claude_mem: Option<PathBuf>,
        /// Claude Code's projects folder (default ~/.claude/projects).
        #[arg(long)]
        claude_dir: Option<PathBuf>,
        /// How many to offer for approval on the first migration.
        #[arg(long, default_value_t = 50)]
        queue: usize,
    },
    /// Import durable observations from a claude-mem database (read-only):
    /// by default types decision and gotcha, as events (searchable, never in
    /// the session-start set). Running it again adds only new ones.
    ImportClaudeMem {
        /// The claude-mem database (default ~/.claude-mem/claude-mem.db).
        #[arg(long)]
        source: Option<PathBuf>,
        /// Observation types to take, comma separated.
        #[arg(long, value_delimiter = ',', default_value = "decision,gotcha")]
        types: Vec<String>,
        /// Kind the imported memories get.
        #[arg(long, default_value = "event")]
        kind: Kind,
        /// Read at most this many observations, newest first (0: all).
        #[arg(long, default_value_t = 0)]
        limit: usize,
        #[arg(long)]
        dry_run: bool,
    },
    /// What recent sessions edited and committed (the work log), newest
    /// first: in this project, or every project with --all-projects.
    Worklog {
        /// Only sessions whose files or commits contain this text.
        query: Option<String>,
        #[arg(long, default_value_t = 14.0)]
        days: f64,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        all_projects: bool,
    },
    /// The store as a live page on this machine (127.0.0.1 only): the view
    /// page, refreshed as hooks write, with lesson suggestions to approve or
    /// reject and memories to retire. Prints the address to open, the same
    /// every launch (port 37780, a kept access token); a new Claude Code
    /// session starts it in the background when none runs
    /// (`MUISTIO_PANEL=0` turns that off). Stop it with Ctrl+C or `--stop`
    Serve {
        /// Port to listen on (default 37780; 0: any free port).
        #[arg(long, default_value_t = crate::serve::DEFAULT_PORT)]
        port: u16,
        /// Open it in the default browser.
        #[arg(long)]
        open: bool,
        /// Stop the panel running for this store, and start none.
        #[arg(long, conflicts_with_all = ["open", "new_token"])]
        stop: bool,
        /// Make a new access token: links given out before stop working.
        #[arg(long)]
        new_token: bool,
    },
    /// Write the whole store as one self-contained HTML page (no server):
    /// memories with search and filters, usage, and the work log.
    View {
        /// Where to write it (default ~/.muistio/view.html).
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// Open it in the default browser.
        #[arg(long)]
        open: bool,
    },
    /// Keep memories in step across machines through a folder: one file
    /// per memory under <dir>/memories. In a git repository it pulls first
    /// and commits (and pushes) after. Use a private repository.
    Sync {
        /// The folder (default: $MUISTIO_SYNC_DIR).
        dir: Option<PathBuf>,
    },
    /// Write every memory as portable JSON (private text and secrets
    /// removed). To stdout unless --output is given.
    Export {
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// Include retired memories.
        #[arg(long)]
        retired: bool,
    },
    /// Restore memories from `muistio export` JSON. Memories already present
    /// (same source key, or same kind, title and project) are left as they
    /// are, so running it twice adds nothing.
    Restore {
        file: PathBuf,
        /// Report what would be restored without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Measure retrieval quality on an eval file (see `src/eval.rs`). Exits 1
    /// when a threshold is not met.
    Eval {
        /// Eval file (JSON).
        file: PathBuf,
        /// Load this notes directory instead of the file's `corpus` (or the
        /// database).
        #[arg(long)]
        corpus: Option<PathBuf>,
        /// Results considered by `search` cases.
        #[arg(long)]
        k: Option<usize>,
        #[arg(long)]
        min_recall: Option<f64>,
        #[arg(long)]
        min_precision: Option<f64>,
        #[arg(long)]
        max_forbidden: Option<usize>,
        #[arg(long)]
        max_silent_failures: Option<usize>,
        /// Highest allowed in-process p95 per hook case, in milliseconds.
        #[arg(long)]
        max_p95_ms: Option<f64>,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
        /// List every case, not only failures.
        #[arg(long, short)]
        verbose: bool,
    },
    /// Check the database and list near-duplicates, contradiction
    /// candidates and retirement candidates. Changes nothing.
    Doctor {
        /// Suspect for more than this many days (and not injected in that
        /// time) makes a memory a retirement candidate.
        #[arg(long, default_value_t = 30.0)]
        days: f64,
        /// List every finding, not only the first 20 of each kind.
        #[arg(long)]
        all: bool,
    },
    /// Remove private blocks and secrets from memories and suggestions
    /// stored before redaction (new writes are always redacted). Lists them
    /// without --apply.
    Scrub {
        #[arg(long)]
        apply: bool,
    },
    /// Merge memories into one: the others' anchors and aliases move to
    /// KEEP, they are retired, and KEEP records that it supersedes them.
    Merge {
        keep: i64,
        #[arg(required = true, num_args = 1..)]
        others: Vec<i64>,
    },
    /// Mark a pair `doctor` lists as checked: both memories stay, and
    /// doctor stops listing the pair until either one is edited. Local to
    /// this database (sync does not carry it).
    KeepBoth {
        a: i64,
        b: i64,
        /// List the pair again.
        #[arg(long)]
        undo: bool,
    },
    /// Retire memories (kept, never injected again).
    Retire {
        #[arg(required = true, num_args = 1..)]
        ids: Vec<i64>,
        /// Why they are retired (shown by `show`).
        #[arg(long)]
        reason: Option<String>,
    },
}
