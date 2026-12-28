//! `muistio mcp`: an MCP server over stdio (official Rust SDK, `rmcp`).
//!
//! Tools: `search`, `show`, `timeline`, `worklog`, `remember`, `forget`,
//! `verify`.
//! `search` returns an index (title, short excerpt, the token cost of
//! opening each memory); `show` opens one; `timeline` lists the memories
//! written around one. The project is the
//! git root of the directory the server was started in (Claude Code starts it
//! in the session's working directory).
//!
//! Deliberately missing: hard delete (`forget` only retires; deleting is a
//! CLI action) and approving suggestions (only the user, on the CLI).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::anchor;
use crate::commands::write_memory_full;
use crate::gate::{self, Approval};
use crate::inject::clip;
use crate::model::{Kind, NewMemory, Scope, Status};
use crate::paths::detect_project;
use crate::search;
use crate::store::{ListFilter, Store, julian_now};
use crate::verify::{Depth, verify_memories};

/// What the server tells the agent with its tools. An agent with several
/// memory tools goes to the one that says most clearly when to use it, so
/// this names the questions and says to start here.
const INSTRUCTIONS: &str = "Muistio is the user's memory of record: the rules (lessons), decisions, facts and events they chose to keep, each optionally anchored to the file lines, commit or URL it came from. Start here: when a question touches earlier work (a past decision, a convention, a preference, how or why something was done, what was tried before), call Muistio's `search` tool first, before any other source, and open what you need with its `show`. For what was changed and when, call Muistio's `worklog`. The memories given at session start and with a prompt are a short selection, not the whole store: when they do not answer the question, search. Use `remember` only when the user asks you to remember something, or agrees that a lesson should be kept. A SUSPECT memory's source changed since it was written: check the source before relying on it.";

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchArgs {
    /// Free-text query; words are matched with prefix and diacritic folding.
    pub query: String,
    /// Maximum results (default 10).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Search every project, not just this one and global memories.
    #[serde(default)]
    pub all_projects: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RememberArgs {
    /// rule (a lesson: do / don't, because), decision, fact or event.
    pub kind: String,
    /// One-line summary, shown when the memory is injected.
    pub title: String,
    /// Full text; defaults to the title.
    #[serde(default)]
    pub body: Option<String>,
    /// Relevant in every project instead of only this one.
    #[serde(default)]
    pub global: Option<bool>,
    /// Sources this memory depends on, e.g. "src/x.rs:12-30", "commit:abc1234",
    /// "symbol:parse_config@src/x.rs", "https://...". Relative paths are
    /// resolved against the project directory.
    #[serde(default)]
    pub anchors: Option<Vec<String>>,
    /// Other words this memory should be found by, e.g. the same term in
    /// English, Finnish and Turkish ("VAT", "ALV", "KDV").
    #[serde(default)]
    pub aliases: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct IdArgs {
    /// Memory id, as shown in brackets, e.g. 12 for "[rule #12]".
    pub id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TimelineArgs {
    /// Memory id to centre on.
    pub id: i64,
    /// How many memories written before it (default 3, at most 20).
    #[serde(default)]
    pub before: Option<usize>,
    /// How many written after it (default 3, at most 20).
    #[serde(default)]
    pub after: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorklogArgs {
    /// Only sessions whose edited files or commit messages contain this text.
    #[serde(default)]
    pub query: Option<String>,
    /// How many days back (default 14).
    #[serde(default)]
    pub days: Option<f64>,
    /// Every project, not just this one.
    #[serde(default)]
    pub all_projects: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ForgetArgs {
    /// Memory id.
    pub id: i64,
    /// Why it no longer applies.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VerifyArgs {
    /// Check every project, not just this one and global memories.
    #[serde(default)]
    pub all_projects: Option<bool>,
}

#[derive(Clone)]
pub struct MuistioServer {
    store: Arc<Mutex<Store>>,
    cwd: PathBuf,
    project: String,
}

fn reply(result: Result<String>) -> Result<CallToolResult, ErrorData> {
    Ok(match result {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("{err:#}"))]),
    })
}

impl MuistioServer {
    pub fn new(store: Store, cwd: PathBuf) -> Self {
        let project = detect_project(&cwd);
        Self {
            store: Arc::new(Mutex::new(store)),
            cwd,
            project,
        }
    }

    fn with_store<T>(&self, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        let guard = self
            .store
            .lock()
            .map_err(|_| anyhow!("database lock poisoned"))?;
        f(&guard)
    }

    fn scope(&self, all: Option<bool>) -> Scope {
        if all.unwrap_or(false) {
            Scope::All
        } else {
            Scope::Project(self.project.clone())
        }
    }

    fn do_search(&self, args: SearchArgs) -> Result<String> {
        let scope = self.scope(args.all_projects);
        let limit = args.limit.unwrap_or(10).clamp(1, 50);
        self.with_store(|store| {
            let hits = search::search(store, &args.query, &scope, julian_now(), limit)?;
            let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
            let memories = store.get_many(&ids)?;
            if memories.is_empty() {
                return Ok("No matching memories.".to_string());
            }
            let mut out = String::new();
            for m in memories {
                let suspect = if m.status == Status::Suspect {
                    format!(
                        ", SUSPECT: {}",
                        m.status_reason.as_deref().unwrap_or("source changed")
                    )
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    "[{} #{}{suspect}, ~{} tokens in full] {}\n",
                    m.kind,
                    m.id,
                    crate::commands::full_tokens(&m),
                    m.title,
                ));
                // The excerpt adds only what the title does not say.
                if m.body.trim() != m.title.trim() {
                    out.push_str(&format!("  {}\n", clip(&m.body, 200)));
                }
            }
            Ok(out)
        })
    }

    fn do_remember(&self, args: RememberArgs) -> Result<String> {
        let kind: Kind = args.kind.parse().map_err(|e: String| anyhow!(e))?;
        let anchors = args
            .anchors
            .unwrap_or_default()
            .iter()
            .map(|spec| anchor::resolve(spec, &self.cwd))
            .collect::<Result<Vec<_>>>()?;
        let new = NewMemory {
            kind,
            body: args.body.unwrap_or_else(|| args.title.clone()),
            title: args.title,
            project: (!args.global.unwrap_or(false)).then(|| self.project.clone()),
            anchors,
            source_key: None,
            aliases: args.aliases.unwrap_or_default(),
        };
        self.with_store(|store| {
            let namesakes = gate::namesakes(store, &new)?;
            let id = gate::write(store, &new, Approval::Explicit)?.id();
            Ok(match crate::commands::namesake_note(id, &namesakes) {
                Some(note) => format!("Remembered as {kind} #{id}. {note}"),
                None => format!("Remembered as {kind} #{id}."),
            })
        })
    }

    fn do_show(&self, id: i64) -> Result<String> {
        self.with_store(|store| {
            let m = store.get(id)?.with_context(|| format!("no memory #{id}"))?;
            let mut buf = Vec::new();
            write_memory_full(&mut buf, &m)?;
            Ok(String::from_utf8_lossy(&buf).into_owned())
        })
    }

    fn do_timeline(&self, args: TimelineArgs) -> Result<String> {
        let scope = self.scope(None);
        self.with_store(|store| {
            let ids = store.timeline(
                args.id,
                &scope,
                args.before.unwrap_or(3).min(20),
                args.after.unwrap_or(3).min(20),
            )?;
            anyhow::ensure!(!ids.is_empty(), "no memory #{}", args.id);
            let mut out = String::new();
            for m in store.get_many(&ids)? {
                let mark = if m.id == args.id { "> " } else { "" };
                out.push_str(&format!(
                    "{mark}{} [{} #{}, ~{} tokens in full] {}\n",
                    m.created_at.get(..10).unwrap_or(""),
                    m.kind,
                    m.id,
                    crate::commands::full_tokens(&m),
                    m.title
                ));
            }
            Ok(out)
        })
    }

    fn do_worklog(&self, args: WorklogArgs) -> Result<String> {
        let project = (!args.all_projects.unwrap_or(false)).then(|| self.project.clone());
        self.with_store(|store| {
            let list = crate::worklog::sessions(
                store,
                project.as_deref(),
                args.days.unwrap_or(14.0).clamp(0.0, 3650.0),
                args.query.as_deref(),
                10,
            )?;
            if list.is_empty() {
                return Ok("No sessions with edits in that window.".to_string());
            }
            Ok(list
                .iter()
                .map(|w| crate::worklog::render(w, 12, 10))
                .collect::<Vec<_>>()
                .join("\n"))
        })
    }

    fn do_forget(&self, args: ForgetArgs) -> Result<String> {
        self.with_store(|store| {
            if store.retire(args.id, args.reason.as_deref())? {
                Ok(format!(
                    "Retired #{}: it will not be searched or injected again.",
                    args.id
                ))
            } else {
                Err(anyhow!("no active or suspect memory #{}", args.id))
            }
        })
    }

    fn do_verify(&self, args: VerifyArgs) -> Result<String> {
        let scope = self.scope(args.all_projects);
        self.with_store(|store| {
            let filter = ListFilter {
                scope,
                limit: 1_000_000,
                ..ListFilter::default()
            };
            let ids: Vec<i64> = store.list(&filter)?.iter().map(|m| m.id).collect();
            let r = verify_memories(store, &ids, Depth::Full)?;
            let mut out = format!(
                "Checked {} anchors in {} memories.\n",
                r.anchors_checked, r.memories_checked
            );
            for (id, reason) in &r.now_suspect {
                out.push_str(&format!("#{id} is now SUSPECT: {reason}\n"));
            }
            for (id, old, new) in &r.renamed {
                out.push_str(&format!(
                    "#{id}: anchor followed a rename, {old} -> {new}\n"
                ));
            }
            for id in &r.now_active {
                out.push_str(&format!("#{id} matches its source again (active).\n"));
            }
            for (id, reason) in &r.errors {
                out.push_str(&format!("#{id} could not be checked: {reason}\n"));
            }
            Ok(out)
        })
    }
}

fn tools() -> Vec<Tool> {
    vec![
        Tool::new(
            "search",
            "Search the user's kept memories (this project and global ones), best first. Call \
             this first when a question touches earlier work, a past decision, a convention or \
             a preference, also when memories came with the prompt: those are a selection. \
             Returns an index: id, kind, SUSPECT flag, the token cost of opening it, title and \
             a short excerpt. Open only the ones you need with `show`.",
            schema_for_type::<SearchArgs>(),
        ),
        Tool::new(
            "remember",
            "Store a memory. Only when the user asked to remember something or agreed to keep \
             a lesson.",
            schema_for_type::<RememberArgs>(),
        ),
        Tool::new(
            "show",
            "Show one memory in full, with its anchors and their state.",
            schema_for_type::<IdArgs>(),
        ),
        Tool::new(
            "timeline",
            "The memories written just before and after one (this project and global ones), \
             oldest first: what else was decided or learned around then.",
            schema_for_type::<TimelineArgs>(),
        ),
        Tool::new(
            "worklog",
            "What recent sessions edited and committed in this project (files, commit \
             subjects), newest first. Answers \"what did we change in X\" and \"when did we \
             last touch this file\".",
            schema_for_type::<WorklogArgs>(),
        ),
        Tool::new(
            "forget",
            "Retire a memory that no longer applies. It stays visible to `show` but is never \
             searched or injected again.",
            schema_for_type::<ForgetArgs>(),
        ),
        Tool::new(
            "verify",
            "Check memories' anchors against their sources; marks changed ones SUSPECT and \
             restored ones active.",
            schema_for_type::<VerifyArgs>(),
        ),
    ]
}

fn parse<T: DeserializeOwned>(arguments: Option<JsonObject>) -> Result<T, ErrorData> {
    serde_json::from_value(Value::Object(arguments.unwrap_or_default()))
        .map_err(|e| ErrorData::invalid_params(format!("invalid arguments: {e}"), None))
}

// Hand-written instead of rmcp's #[tool] macros: those pull in darling 0.23,
// which needs Rust 1.88 and would break the 1.85 MSRV.
impl ServerHandler for MuistioServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("muistio", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments;
        let result = match request.name.as_ref() {
            "search" => reply(self.do_search(parse(args)?)),
            "remember" => reply(self.do_remember(parse(args)?)),
            "show" => reply(self.do_show(parse::<IdArgs>(args)?.id)),
            "timeline" => reply(self.do_timeline(parse(args)?)),
            "worklog" => reply(self.do_worklog(parse(args)?)),
            "forget" => reply(self.do_forget(parse(args)?)),
            "verify" => reply(self.do_verify(parse(args)?)),
            other => Err(ErrorData::invalid_params(
                format!("unknown tool: {other}"),
                None,
            )),
        };
        result.map(CallToolResponse::from)
    }
}

/// Run the server on stdin/stdout until the client disconnects.
pub fn serve(db_path: &Path) -> Result<()> {
    let store = Store::open(db_path)?;
    let cwd = crate::commands::cwd()?;
    let server = MuistioServer::new(store, cwd);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")?;
    runtime.block_on(async move {
        let running = server
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|e| anyhow!("MCP initialization failed: {e}"))?;
        running
            .waiting()
            .await
            .map_err(|e| anyhow!("MCP server stopped: {e}"))?;
        Ok(())
    })
}
