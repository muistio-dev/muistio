# Muistio

**One memory for all your coding agents.** Claude Code, Codex, Gemini CLI and Cursor share the same notes, and each note knows when the code it describes has changed.

*Muistio* is Finnish for a memo: a written note you come back to later.

## Status

**Version 0.1.1.** Its author has used it every day since 2026-12-17, on Windows with Claude Code. The tests pass on Linux, macOS and Windows on every push; on macOS it has not yet been used day to day.

Works and is tested (218 tests, plus an opt-in latency measurement):

- Setup: `muistio install` adds the hooks and the MCP server to Claude Code (or `--agent codex|gemini|cursor`) and keeps everything else in the settings file; `muistio uninstall` removes them; `muistio doctor` checks them.

- Store, search and CLI: `remember`, `alias`, `search`, `show`, `list`, `forget`, `verify`, `suggestions`, `approve`, `reject`, `import`, `eval`, `doctor`, `merge`, `retire`, `keep-both`.
- Anchors: file spans, whole files, commits, symbols (checked); URLs (stored only, no network). `verify` follows files renamed in git.
- Claude Code hooks: `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `Stop`, with budgets and an injection log that records which injections turned out useful.
- MCP server over stdio: `search`, `remember`, `show`, `timeline`, `worklog`, `forget`, `verify`.
- Import of Claude Code auto-memory directories (`MEMORY.md` + one note per file), idempotent. Each note's file name (`deploy-checklist.md` -> `deploy checklist`) and its link text in `MEMORY.md` become aliases; aliases you add yourself are kept on every re-import.
- Cross-language search through a small curated lexicon (English, Finnish and Turkish throughout; German, French, Spanish, Portuguese, Italian, Russian, Chinese and Japanese for the common business and software concepts), plus per-memory aliases. Filler and request words are dropped in all of these languages.
- `doctor` lists near-duplicates, contradiction candidates and retirement candidates; it changes nothing. `merge` and `retire` act on them, and `keep-both` marks a pair as checked.

**Retrieval quality** is measured with `muistio eval` on a committed synthetic corpus (`eval/synthetic/`: 71 notes about a fictional company in English, Finnish and Turkish; 70 cases):

| | recall | strict precision | forbidden | silent failures |
|---|---|---|---|---|
| before the lexicon | 0.595 | 0.203 | 0 | 2 of 5 |
| with the lexicon | 0.946 | 0.240 | 0 | 2 of 5 |
| concept rule, chat words | 0.946 | 0.286 | 0 | 0 of 5 |
| file names as aliases, title boost for ranking | 0.973 | 0.286 | 0 | 0 of 5 |
| now (compounds in a query read as two words) | 0.973 | 0.285 | 0 | 0 of 5 |

A second set, `eval/multilingual/` (25 notes in nine languages over the synthetic notes as background; 36 cases, most of them a question in one language about a note in another), went from recall 0.571 to 0.871 with the lexicon in those languages, with no silent failures; the synthetic set did not change. A compound in a question is now read as its two lexicon words (`Datenbankmigration`, `tietokantamigraatio`), and separate words in a question find a compound in a note (`database migration` reaches `Datenbankmigrationen`); with three cases added for compounds the set stands at 39 cases, recall 0.944. The misses left are phrases (`mot de passe`) and a question in English about a Russian note on route optimization.

Recall counts expected memories that were injected (or found in the top 5 for search cases). Strict precision is the share of injected memories that a case expected, so every extra memory counts against it. A silent failure is a prompt that should inject nothing but does.

**Hook latency**, Windows 11, 1 000 synthetic memories, release build, 60 spawns each, measured from spawn to exit (`cargo test --release --test latency -- --ignored --nocapture`):

| | phase 1, p50 / p95 | 2026-12-17, p50 / p95 | 2026-12-18, p50 / p95 |
|---|---|---|---|
| process start only (`muistio --version`) | 11 / 13 ms | 11 / 15 ms | 13 / 14 ms |
| `hook SessionStart` | 32 / 43 ms | 20 / 27 ms | 25 / 30 ms |
| `hook UserPromptSubmit` | 41 / 50 ms | 25 / 37 ms | 42 / 50 ms |
| `hook PreToolUse` (file with a memory) | 32 / 39 ms | 17 / 21 ms | 28 / 40 ms |
| `hook Stop` (no lesson) | 18 / 25 ms | 11 / 18 ms | 57 / 70 ms |

The 2026-12-18 column is on a slower day for this machine (process start alone is 2 ms slower) and after the work log: `Stop` now asks git for the session's commits, and with `MUISTIO_WORK_LOG=0` it measures 18 / 20 ms. A build from before the lexicon in eleven languages measured the same within noise (`UserPromptSubmit` 41 / 46 ms), as did ordering with term counts turned off (`MUISTIO_TF=off`, 43 ms p50). The rise from 25 ms is this machine under today's conditions (other test suites were running), not the code: rebuilt from the code that recorded the 2026-12-17 column, the same test measures 48 / 56 ms today, and starting the program to print its version alone takes 14 ms at best and 22 ms typically. Against the code of that day, on the same few hundred notes of a private store (each version importing them into its own store) and the same prompts, taking each prompt's fastest of several interleaved runs, `UserPromptSubmit` went from 51 to 55 ms: that 4 ms is what this phase's search work costs. On the same machine on 2026-12-18 even Windows' own `whoami.exe` took 38 ms at best and 71 ms typically to start and exit, and `muistio --version` 19 ms at best, so a wall-clock hook figure here is mostly process start. The work inside the hook is what `muistio eval` reports per case (its last column): a few milliseconds on these stores, and 6 to 25 ms (median) for the prompts measured on a private store of about 6,000 notes.

The first two columns were measured back to back; timings on this machine vary by a few ms between runs. Measured interleaved, process start alone is 15 / 20 ms for the phase 1 binary, 10 / 13 ms now, and 10 / 13 ms for an empty Rust program.

**Release gates**, as restated on 2026-12-18:

- **Platforms:** the CI jobs pass on Linux, macOS and Windows, and on the minimum supported Rust. Status: met since 2026-12-21; every push runs them.

- **Latency:** the work inside a hook, as `muistio eval` measures it in process (`--max-p95-ms`), has a p95 under 30 ms per hook. Wall-clock time from spawn to exit is not the gate, as it is mostly the operating system starting a process (see above). Status: met on the synthetic and multilingual sets (`UserPromptSubmit` p95 3 ms and 2 ms) and on a private store of a few hundred notes (under 10 ms). On a private store of about 6,000 memories (not in the repository), met on an idle machine and sensitive to load: on 2026-12-18, with other test suites running, the prompts of both sets measured `UserPromptSubmit` p95 39 to 64 ms over three runs (`search` 23 to 28 ms, `SessionStart` 7 ms); after a restart, the same binary on the same prompts measured 7.5 to 9.2 ms over five runs on an idle machine (`search` 3.8 to 4.5 ms, `SessionStart` 1.4 ms) and 14.8 to 18.2 ms over three runs while Docker Desktop was starting.
- **Size:** 10,000 memories holding about 23.5 MB of text (title, body and aliases; 2,350 bytes a memory, the profile of that store) take under 50 MB on disk, not counting the usage log. Status: 30.8 MB measured on that store (with a small log), 48.5 MB projected at 10,000; met by a small margin, by projection.
- **Usage log**, bounded on its own: 154 bytes on disk per injection with its indexes (measured over 100,000 rows), kept for 90 days, older sessions folded into a per-memory summary (see Design). At 1,000 injections a day that is about 14 MB, which would take the store above over 50 MB. Size grows with text volume, about 2 bytes on disk per byte of text, so a store of longer notes needs proportionally more.

Known gaps:

- Precision is still modest: a prompt that shares two topic words with an unrelated note injects it. The concept rule (see Design) stopped single-word matches; on the synthetic set no "silent" case injects any more.
- The lexicon is hand-written and small (125 concept groups, about 1 450 words). Words outside it are matched only by their first 6 characters. A compound in a query is split when both parts are lexicon stems of 4 characters or more (`Datenbankmigration` asks for databases and for migrations, and the compound itself counts for both); generic whole-word members (`name`, `time`, `date`) never form a part, so `filename` and `datetime` stay whole. Looking for a split costs about 0.7 ms per prompt; a compound then costs what its two words written apart cost (on a store of about 6,000 notes, a second concept adds an index query and its candidates, about 5 to 10 ms). Notes are indexed as written, so the index never depends on the lexicon. Instead, when a question names two or more lexicon concepts, the indexed words starting with one concept's stem are read as compounds, and one whose tail names another concept of the question joins that concept (at most 64 words tried per stem, no time limit, so results depend neither on word order nor on load). That costs under 1 ms on a store of about 6,000 notes, as it reads counts ordering needs anyway. Expanding a word into eleven languages costs one index lookup per word that occurs in the store: about 2.5 ms per prompt on a store of about 6,000 notes.
- Length normalization counts a Han character as 3.5 characters and a kana as 1.5, so a Chinese or Japanese note no longer counts as about a third of its length beside notes in other languages (schema v11). The weights come from eight sentences written in English, Chinese and Japanese, not from a measured corpus, so they are an estimate; Korean, written with spaces, is counted as it is.
- Contradiction detection is a heuristic. It flags pairs where one title negates a word that the other title states, on the same topic. It finds the planted contradictions in the synthetic corpus and also flags one false pair there.
- No vector search. An embedding model was tried in December 2026. It cost a 240 MB model and about 1.5 s to load per hook process, and it recalled less than the lexicon.

## Why

Agent memory tends to fail in the same ways:

- **It grows without bound.** Capturing everything makes the store huge and the signal thin.
- **It goes stale silently.** A note says "run the seed script" long after the script was deleted.
- **It floods the context.** Loosely related notes get injected on every turn and cost tokens.

Muistio is built around three rules:

1. **Write on purpose.** A memory is stored only by an explicit `remember`, or when you approve a lesson Muistio suggests at the end of a turn. Nothing is captured silently.
2. **Anchor to the source.** Each memory can point at what it was learned from (a file span, a commit, a symbol, a URL) with a fingerprint. When the source changes, the memory is marked *suspect* instead of being served as fact.
3. **Stay within a budget.** Memory enters the context only within a fixed token budget, and only above a relevance threshold. If nothing is relevant, nothing is injected.

## Install

On Linux and macOS, one command downloads the release binary for your machine, checks its SHA-256 and puts it in `~/.local/bin`. It needs no Rust, no compiler and no `sudo`:

```sh
curl -fsSL https://raw.githubusercontent.com/muistio-dev/muistio/main/install.sh | sh
```

On Windows, in PowerShell, the same for `%LOCALAPPDATA%\Programs\muistio`, which it adds to your user `PATH`; no administrator rights:

```powershell
irm https://raw.githubusercontent.com/muistio-dev/muistio/main/install.ps1 | iex
```

`MUISTIO_BIN_DIR` picks another folder and `MUISTIO_VERSION=v0.1.0` a release. On Linux and macOS, if the folder is not on your `PATH`, the script says so and prints the line to add; on Windows `MUISTIO_NO_PATH=1` leaves `PATH` alone. Running either again installs the latest release over the one you have. The archives are also on the [releases page](https://github.com/muistio-dev/muistio/releases). Then:

```sh
muistio install            # hooks + MCP server for Claude Code; --agent codex|gemini|cursor for the others
muistio install --dry-run  # show what would change first
muistio doctor             # check the database and the setup
```

From source, with Rust 1.88 or newer and a C compiler (`build-essential` on Debian and Ubuntu): `cargo install --git https://github.com/muistio-dev/muistio --locked`, then `muistio install`.

`install` changes only Muistio's own entries in the agent's settings file and keeps everything else, in its order. The first time it changes a file, the file as it was is kept as `<file>.muistio-backup` (never overwritten later). Running it again (after an upgrade, say) updates the entries where they are and keeps what you added to them (a timeout, `NAME=value` settings before the program, an MCP server's `env`); an MCP server already registered through `claude` or `codex` is left alone, with the command to change it printed when it points at another program. If Claude Code's Muistio plugin is enabled, `install` changes nothing, as the plugin already wires everything. `muistio uninstall` removes the entries and the MCP registration; the database (`~/.muistio/muistio.db`) is kept.

On macOS, a downloaded binary is not signed: remove the quarantine flag once with `xattr -d com.apple.quarantine muistio`.

## Usage

```sh
muistio remember -k rule -t "Run migrations before restarting the API" -b "The API refuses to start on an old schema."
muistio remember -k fact -t "Session tokens expire after 15 minutes" -a src/auth/session.rs:12-30 -a https://example.org/auth
muistio search session expiry
muistio show 2
muistio verify            # marks memories suspect when their anchored lines changed
muistio forget 2          # retire (kept, never injected); --hard deletes
muistio migrate           # coming from claude-mem? see what would come in; --apply brings it
muistio import ~/.claude/projects/<project>/memory --dry-run
muistio alias 2 TTL timeout   # extra words searched like the title
muistio doctor            # near-duplicates, contradiction and retirement candidates; changes nothing
muistio merge 7 9         # 9's anchors and aliases move to 7; 9 is retired; 7 supersedes 9
muistio retire 12 14 --reason "feature removed"
muistio keep-both 3 8     # checked: both stay; doctor stops listing the pair until either is edited
muistio eval eval/synthetic/cases.json   # recall, precision, silent failures; exits 1 below thresholds
```

`muistio eval cases.json --db ~/.muistio/muistio.db` runs an eval file against an in-memory copy of your own database, which is never changed. See `src/eval.rs` for the file format.

### Moving over from claude-mem

`muistio migrate` looks for claude-mem's database and Claude Code's memory folders and reports, without writing anything, what would come in and what would not: how many observations of each type there are, which types are left out and why (most of what claude-mem records is what one session saw or did), how many would be offered for approval, how many would become searchable events, and under which projects. `muistio migrate --apply` does what the report said. The first time, the newest decisions and pitfalls with the most to say (50, `--queue`) go to the approval queue as decisions and rules, so the ones you keep sit beside the notes you wrote; approve them in the panel (`muistio serve`) or with `muistio approve`. The rest arrive as events, dated when claude-mem recorded them: found by search, never shown at session start, and kept out of `doctor`'s pairs. Each observation's project is the git repository of the files it touched. Running it again adds only what is new, and neither a rejected suggestion nor an approved one comes back as an event, on this machine or on one it syncs with: an approved one keeps the observation's key, and a rejected one's key is kept as deleted, which sync carries like any deletion. A Claude Code note is keyed by its file name, so when two project folders hold different notes by one name, `migrate` imports neither and names both files on every run (rename one); copies with the same text are one note. `import <dir> --project X` leaves a note alone that was imported by that name for another project, and says so. Two limits remain: two `import` runs of different folders without `--project`, and two machines that migrate different folders holding one name, still take the two notes for one. If the claude-mem database cannot be read, the memory folders are still brought in and the command exits with an error. The claude-mem database is only read. If its plugin is still on, the report says so: both tools would add context to every session.

Memories belong to the current project (the nearest directory with `.git`) unless `--global` is given. Searches see the current project plus global memories; `--all-projects` sees everything. The database is `~/.muistio/muistio.db` (override with `--db` or `$MUISTIO_DB`).

### Claude Code

`muistio install` sets up the four hooks and the MCP server. `integrations/claude-code/` is the same as a plugin: `hooks/hooks.json` wires the four hooks, `.mcp.json` the MCP server; both expect `muistio` on `PATH`. The repository is also a plugin marketplace: `claude plugin marketplace add muistio-dev/muistio`, then `claude plugin install muistio@muistio` (run `muistio uninstall` first if `muistio install` set the hooks up, or they run twice).

- **SessionStart** injects the owner's top rules and decisions, and the facts they indexed, as one line each (default budget 1 500 tokens).
  It also shows *you* (never the model) a note on a new session or after `/clear`, headed by Muistio's mark (a notepad and a red pen): how many memories the session was given and the first fifteen of them (a marker for each kind, ▲ for a changed source, ✓ and a number for how many sessions it was used in, ↳ and its source for one tied to a file, commit or link; a legend beside the heading says which is which), what waits for you (suggestions, changed sources), recent work here (the last five sessions with edits in this project: the newest commit's subject, then its files), memories written in the last seven days, and the panel's link. Times are in this machine's time zone. For example, without its colours:
  ```
   █▀██▀█     muistio  ·  billing-api
   █ ▄▄ █ ▄   9 of 140 memories given to Claude  · 6 rules, 3 facts · ~610 tokens
   █▄▄▄▄█▀    02.03.2026 16:10

  Given to Claude   ■ rule  ◆ decision  ● fact  ○ event  ▲ source changed  ✓3 used in 3 sessions  ↳ its source
    ■ ✓4     #12 Money is stored as integer cents, never as floats  ↳ money.rs:8
    ■         #4 Deploy to staging first; production only after the smoke tests pass
    ...

  Waiting for you
    ● 2 suggestions wait for your yes or no  `muistio suggestions`, or the panel

  Recent work here  `muistio worklog`
    02.03. 16:10  Store amounts as cents  4f2a9c1 +1 · money.rs, billing.rs +3
    01.03. 11:45  edited deploy.md

  Panel  http://127.0.0.1:37780/#t=…
  ```
  Installed as the Claude Code plugin, the note is drawn instead in a framed card titled `muistio`, with Muistio's mark beside it (`integrations/claude-code/hooks/card.ts`, a Claude Code mod): the hook writes the note to a file the mod names and prints nothing itself. The card is display only, never in the transcript; where the mod cannot draw (another surface, an older Claude Code), the plain note shows as before.

  It shows again after a compaction, which gives the model its memories again; a resumed session goes on without it, and an empty store shows nothing. Colour goes to Claude Code only (other agents get the same note without it); `NO_COLOR` or `MUISTIO_BANNER=plain` leaves it out. `MUISTIO_BANNER=0` turns it off, the panel's link included (as does `MUISTIO_BUDGET_SESSIONSTART=0`, with the injection). The model still gets only one line, about the last session.

  When no panel runs for the default store, session start begins `muistio serve` in the background (detached, holding none of the hook's handles, so the session does not wait for it) and shows its link, which stays the same from launch to launch. `MUISTIO_PANEL=0` turns this off; `MUISTIO_PANEL=1` turns it on for a store given with `--db` or `$MUISTIO_DB`, which otherwise never starts one by itself.
- **UserPromptSubmit** injects memories relevant to the prompt (600 tokens, relevance threshold 3.0), each at most once per context.
- **PreToolUse** speaks only when a file tool touches a file that a memory is anchored to (300 tokens), so it is silent almost always.
- **Stop** turns lines starting with `Lesson:` (or the same word in the other languages it knows: `Ders:`, `Oppi:`, `Lektion:`, `Leçon :`, `Lección:`, `Lição:`, `Lezione:`, `Урок:`, `教训：`, `教訓:`) in Claude's last message into *suggestions* and tells you how to keep them: `muistio approve <id>` or `muistio reject <id>`, or the buttons in `muistio serve`. Approval exists only on the command line and in that local panel, never over MCP, so the model cannot approve its own suggestions through its tools. A line like this in your `CLAUDE.md` asks Claude for them: *"When you learn something worth keeping, end your message with a line `Lesson: …`."*

Budgets and thresholds can be changed per hook: `MUISTIO_BUDGET_SESSIONSTART=0` turns session-start injection off; `MUISTIO_THRESHOLD_USERPROMPTSUBMIT=4` makes prompt injection stricter; `MUISTIO_MIN_CONCEPTS_USERPROMPTSUBMIT=1` turns the concept rule off. Hooks never block or break a session: any internal error is logged to `muistio.log` beside the database (`~/.muistio/muistio.log` for the default one; `$MUISTIO_LOG` overrides) and the hook exits 0 with no output.

## Design

- One small Rust binary, no background worker, no runtime to install.
- One SQLite file with FTS5 full-text search. Every write goes through a single gate (`src/gate.rs`): explicit writes have origin `manual`, approved suggestions `approved_suggestion`; `auto` is reserved for opt-in capture later, which would enter as suggestions. `merge` goes through the gate too.
- **Secrets and private text:** the gate removes `<private>…</private>` blocks (an unclosed tag removes the rest of the text) and replaces credentials with `[REDACTED:<kind>]` before anything is stored, on every path: CLI, MCP, import, suggestions. Covered: provider tokens by prefix (Anthropic, OpenAI, GitHub, GitLab, Slack, Stripe, Google, AWS key ids), `Bearer` credentials, JWTs, PEM private keys, passwords in URLs, and values assigned to secret-named keys (`password=…`, `"api_key": "…"`, and the same words in Turkish, Finnish, Swedish, Danish, Norwegian, German, Dutch, French and Spanish: `şifre=`, `salasana:`, `lösenord=`, `Passwort:`, `mot de passe:`…; an unquoted value must have a digit or symbol, so prose and code references such as `apiKey = cred.apiKey` stay). Always on. `muistio scrub` lists rows stored before redaction existed, `--apply` rewrites them; `doctor` counts them.
- **Context, not session:** a memory is not injected twice into the same context. A subagent shares its parent's session id but not its context, so hooks key on `session/agent_id`. After `SessionStart` with source `compact` or `clear`, earlier injections no longer count as seen and may be injected again; `resume` keeps them (the transcript still has them). Usage counts sessions, not subagents.
- **Progressive disclosure:** `search` returns an index: one line per memory with the estimated tokens of opening it in full, and an excerpt only when the body says more than the title. `show` opens one; `timeline <id>` lists the memories written just before and after it (same scope, oldest first). The same three are MCP tools.
- **Upgrades:** a store whose schema is older than the program is upgraded under SQLite's write lock: the version is read again once the lock is held (another process, say the MCP server beside a hook, may have done it meanwhile), the store is copied whole to `muistio.db.v<old version>.bak` next to it, and every step runs in one transaction, so a store is at its old version or at the new one. The copy goes to a temporary file, is checked, and only then takes the backup's name; if it cannot be written the upgrade does not run and the store is left as it was. The newest three backups are kept. A current store takes no lock.
- **Export and restore:** `muistio export [-o file] [--retired]` writes every memory as versioned JSON (`format: muistio-export`, private text and secrets removed); `muistio restore <file> [--dry-run]` writes them back through the gate, keeps suspect and retired status, and skips memories that were present before it started (same source key, or same kind, title and project), so it can be run again; two entries of one export that share a title (a memory and the one `merge` retired into it) both come back. Each memory keeps its sync uid and times, so a restored store that syncs again is the same memories as before (a deletion or retirement made elsewhere since still applies to them), not copies. A byte-for-byte backup is a copy of the database file.
- **Importing from claude-mem:** `muistio import-claude-mem` reads `~/.claude-mem/claude-mem.db` read-only and takes only durable observation types (default `decision,gotcha`) as *events*: searchable, injected for a prompt only when nothing the owner wrote matches better, never in the session-start set. The project is the git repository of the files the observation touched: an absolute path names it, a relative one is looked up in the repositories its session touched by absolute path (only when exactly one holds it), and otherwise the session's directory decides; outside any repository the event is global. The source key is `claude-mem:<hash of the observation's text>`: a second run adds only new ones, and two machines that import from their own claude-mem databases never take two observations for one (row ids are local to a database), while the same observation imported on both is one memory. A type written with markup after it by a model (`decision</parameter>`) is read as the type. claude-mem's cloud sync may rewrite an observation's text on another device; the rewritten text comes in as a new event, and the memory from the earlier text (with any approval or edit) is left as it is: `muistio search <title>` finds both. `--types`, `--kind`, `--limit`, `--dry-run`; `muistio migrate` adds the approval queue.
- **Projects:** a project is the nearest git root above the working directory. A linked worktree (`git worktree add`) counts as its main repository, so it shares that project's memories; `MUISTIO_ISOLATE_WORKTREES=1` keeps worktrees apart. Submodules are projects of their own. Two folders with the same name are different projects (the key is the full path).
- **A hook's time:** an agent gives a hook a few seconds and then kills it, and a killed hook can say nothing. So a hook keeps its own limit, 4 seconds (`MUISTIO_HOOK_LIMIT_MS`; 0 turns it off), a second short of the five its agent is told to allow: past it, it writes one line to the log naming the stage it was in and how long each stage took, and exits 0 with no output. A hook that finished but took a second or more leaves the same line. A hook reads its input up to the closing brace and does not wait for the pipe to close, which on Windows another process can delay. The stage `input` is the wait for the first bytes from the agent, and a busy machine stretches it. A timeout your agent reports with no line in the log means the time went before Muistio ran: starting the program, or the shell around it. While another process is writing to the store, a hook's own small writes (what it showed, what was used, the work log) wait 0.4 seconds in all, not two seconds each as SQLite's per-statement timeout had it, and are then skipped: the memories are still given, and the log says the store was busy. A memory whose showing could not be recorded may be shown once more in the same session. The hooks that only record (a lesson at the end of a turn; the edit event of Cursor) wait up to 2 seconds; Claude Code's edits are recorded in `PreToolUse`, on the short budget. `MUISTIO_HOOK_SLOW_MS` moves the one-second mark (0: never log a hook for being slow).
- **Work log (no model involved):** `PreToolUse` on Edit, Write, MultiEdit and NotebookEdit records the file for the session; `Stop` asks git, in each repository the session edited, for the commits since its first edit that touched those files (so commits of another session in the same tree are not attributed to it). Session start adds one line about the last other session with edits in this project (within 14 days), paid for out of the same budget. `muistio worklog [text] [--days N] [--all-projects]` and the MCP `worklog` tool list sessions. It is a log, not memory: never searched or injected as a memory. `MUISTIO_WORK_LOG=0` turns it off. A `Stop` after edits runs `git log` once (about 25 ms, after the reply).
- **Viewer:** `muistio view [--open] [-o file]` writes the whole store as one self-contained HTML page (default `~/.muistio/view.html`): search, kind and status filters, how often each memory was shown and used, anchors, and the last 30 days of the work log. No server, no network; the data is embedded as JSON escaped so no text can end the script element, and passes through redaction once more.
- **Panel:** `muistio serve [--port N] [--open] [--stop] [--new-token]` serves the same page live on `127.0.0.1` only, at `http://127.0.0.1:37780/` unless `--port` says otherwise: it refreshes within two seconds when a hook or a command changes the store (`PRAGMA data_version`), and it can approve or reject suggestions and retire memories (each button acts on its second click). A new Claude Code session starts it when none runs (see SessionStart above); `muistio serve --stop` stops it, and stop it before replacing the program on Windows, where a running program cannot be overwritten. A panel whose store a newer muistio has upgraded stops by itself, so the next session start runs the new program. The address's URL fragment carries a 256-bit access token, made at the first launch and kept in `muistio.db.token` (readable by you only), so the link can be bookmarked; `--new-token` makes a new one and ends every link given out before. The page sends the token in a custom header on every API call, reads included, so another site in the browser can neither read nor change anything. Requests naming another `Host` (DNS rebinding) or a foreign `Origin` are refused, changes are POST only, request size and read time are capped, and the page's content security policy allows only its own script and style files; all note text is put in as text. While the panel runs, a new session shows you its link at the start (in the message to you, never in the model's context, since the link carries the token); the address is kept in `muistio.db.serve`, readable by you only, and removed when the panel stops. One request at a time, no new dependencies (the random token comes from the operating system through `getrandom`, already in the dependency tree).
- **Status line:** `muistio statusline` prints one line for Claude Code's status line, e.g. `muistio 12 shown · 3 used · 4 files · 1 to review`: memories shown and used in this session (subagents included), files edited, lessons waiting for approval. It prints nothing on any error (about 12 ms). To turn it on, add to `~/.claude/settings.json`: `"statusLine": {"type": "command", "command": "muistio statusline"}`.
- **Sync across machines:** `muistio sync <dir>` (or `MUISTIO_SYNC_DIR`) keeps one file per memory in `<dir>/memories/<uid>.json`, so git merges changes to different memories cleanly. In a git repository it pulls first, then commits and pushes whatever the remote lacks, so commits left by a rejected push go with the next sync; files left uncommitted by a failed run (a hook refused the commit) are committed before the pull, and a run that cannot reach the remote still syncs and commits the folder. The folder may sit inside a larger repository. A conflict in a memory file (two machines changed one memory) is settled by taking the incoming file, after which the store weighs both versions as below and writes the winner back; a conflict in any other file aborts the pull, changes nothing and names the files. A repository with one remote and no upstream follows the remote's branch if it has one (merging an unrelated history: the files are named by uid), and otherwise publishes its own; when the remote's branch has another name (`main` there, `master` here), a repository with no commit yet moves to it and one with commits stops and says how to rename its branch, instead of pushing a second branch that never meets the first. Any other folder (a synced drive) works without git. A memory imported from a file gets the same uid on every machine, so two machines that import the same notes do not duplicate them; a note written by hand gets its uid from what it says (kind, title, project and body), so the same note written on two machines is one memory from the first sync, and a later edit, retirement or deletion on either reaches the other; notes that only share a title stay separate, a copy written before a retirement or deletion elsewhere follows it while one written after it is a new note, and a note edited after its first sync keeps its first version's uid, so the same edit typed by hand on another machine stays a second note (`merge` joins them). Imported notes are dated by their file, so importing an old note on a machine that syncs later does not beat an edit made elsewhere. A change made on both sides keeps the later one (by `updated_at`, so the clocks matter: a file stamped in the future is reported, since its machine's edits win until the clocks agree), and the whole record, aliases included; on equal stamps both machines settle on the same version. A retirement always applies; when both sides hold the same memory, the later stamp is kept too, so every machine weighs a later deletion the same way. `forget --hard` leaves a tombstone (the uid and the time, no content) that deletes the memory on every machine, unless it was edited there after the deletion; the git history still holds the earlier files, so erasing them means rewriting that history. Importing a note file that has not changed since the last import leaves its memory alone, so a newer edit that arrived by sync is kept; a note whose memory was deleted with `forget --hard` is not imported again until the note itself changes. Usage history, the work log and `suspect` stay on each machine. Files are redacted (a file holding a secret this version redacts is written over); machines that share a folder should run the same version, since a newer one may redact more. The files are written by muistio: change memories through it. An edit made in a file by hand is kept only when it also moves `updated_at` forward; otherwise it may be undone. Use a private repository: the files are your notes, with absolute paths (and so user names) in project keys and anchors.
- **Sync is for one person:** it is not a team feature yet. A project is its absolute path, so a project's memories reach another machine only where the repository sits at the same path; every memory syncs, private side projects and global rules included; records carry no author; and anchors point at this machine's files, so elsewhere `verify` finds them missing.
- **Other agents:** `muistio hook <Event> --agent codex|gemini|cursor` translates that agent's hook JSON to Claude Code's and the answer back, so the core has one contract. `muistio hook-config <agent>` prints the configuration to add and where (it changes no file). Codex CLI: same events; files edited by `apply_patch` are read from the patch. Gemini CLI: `SessionStart`, `BeforeAgent` (prompt), `AfterTool` (Gemini cannot add context before a tool, so file memories arrive with the tool's result), `AfterAgent`. Cursor: `sessionStart` and `postToolUse` get memories, `afterFileEdit` goes to the work log; Cursor offers no way to add context when a prompt is sent. Codex CLI 0.166 was run end to end on Windows on 2026-12-18 (session start, prompt and Stop hooks all worked; that run edited files through PowerShell, not `apply_patch`, so those edits were not in the work log). On Windows these agents run hook commands through PowerShell, so `hook-config` writes the program path bare (or with PowerShell's `&` when it has spaces): a quoted path silently never runs. Gemini CLI and Cursor follow their documentation of 2026-12-18 and have not been run.
- **Benchmark:** on LongMemEval_S (470 questions, retrieval only, session level) Muistio search reaches recall_all@5 0.855 and recall_all@10 0.930; plain Okapi BM25 0.834 and 0.904 (recall_any@5: 0.960 against 0.968). Details, the embedding experiment that was rejected, and how to reproduce: `bench/README.md`.
- **Ranking:** `relevance × kind weight × recency × validity`. Relevance, which the injection thresholds compare, is BM25 with term frequency taken as 1 (own IDF, so a fixed threshold works in small databases; length-normalized, so long notes do not match everything). The order of results counts each word as often as it occurs, read from the full-text index, so a long note that keeps returning to a word ranks above one that mentions it once (`MUISTIO_TF=off` counts it once there too). Counting reads at most 10,000 occurrences per query, rarest words first, so a very large store stays fast; a common word past that is counted once. A word found in the title or an alias counts as much as in a note of average length for the threshold, and 3× for ranking (`MUISTIO_TITLE_BOOST`): the note's own name says what it is about, so it is ordered first, but it is not let in more easily. Kind weights: rule 1.0, decision 0.85, fact 0.7, event 0.5. Recency halves toward a floor of 0.5 over 90 days. Suspect memories count half. Ties break on id.
- **Query terms:** a word of 4 or more characters matches any word starting with its first 6 characters (`faturalar` finds `fatura`). A short English plural also matches its singular as a whole word (`dashes` finds `dash`, not `dashboard`). Chinese and Japanese, written without spaces, are indexed and searched as overlapping pairs of characters, so `数据库` finds a note that says `数据库迁移必须向后兼容`; other scripts are indexed word by word. A word in the lexicon (`src/lexicon.rs`) also matches the other members of its groups (`invoice`, `lasku`, `fatura`), and the group counts as one term. Words are folded as the index folds them (case and accents with SQLite's own table, which a test compares letter by letter; Turkish dotless i), so `musteri` finds `müşteri`, while `ø` and `æ` stay letters of their own. `MUISTIO_LEXICON=off` turns expansion off.
- **Named by two words:** a memory with two distinct query concepts in its title or aliases is injected even below the relevance threshold. Words common in a store (a product name in most notes) have a low idf, so the note a prompt names could otherwise fall just short.
- **Concept rule (prompts):** a memory is injected for a prompt only if it matches at least two distinct query concepts (all of them when the prompt has fewer), or one in its title or an alias. One rare word shared by chance with a note's body clears any relevance threshold; a word that names the note is signal. Chat words (`fix`, `thanks`, `düzelt`, `teşekkürler`, `kiitos`; `CHAT_WORDS` in `src/search.rs`) are not searched, since notes are full of them, but they still count toward the prompt's length, so in "explain this regex" one matched word is half the request.
- **Session start:** with no query yet, scope gives relevance (this project 2, global 1), times the kind weight, times the owner's order. A memory imported from an auto-memory index keeps its place among the index links (`index_pos`, refreshed on every import), weighing 1.0 at the top down to 0.5 at the bottom: the order the owner keeps their rules in. A memory not in the index weighs by age instead (1.0 when new, toward 0.5). Facts the owner did not index, and events, are left to search. Items are titles only, so about twice as many fit the budget; `muistio show <id>` gives the rest. Past usage (an injection is marked *used* when the memory is relevant again later in the same session) only breaks ties, so a few incidental marks cannot push a note past one the owner put above it.
- **Doctor:** words are folded, cut to 5 characters, and stop words and generic verbs are dropped. Events are left out of every pair: an event is a moment (often the record of a rule being written), not a second statement of it. Two memories that can meet in one search are near-duplicates when their IDF-weighted word sets overlap by 20 % or more, or their titles by 50 %. They are contradiction candidates when one title negates a word the other states, they share a topic (20 %), and they overlap by less than 25 %. A pair that overlaps more than that is listed as a duplicate, with a note to check the negation. A negation reaches only to the end of its clause ("tea, coffee not" negates coffee), and it does not refuse a word stated in its own clause or the one just before: "advisory locks, not a lock table" contrasts two kinds of lock and refuses neither. Quoted text in a title is a mention, so it neither states nor negates. `[[links]]` to other notes are left out of the overlap. Two notes whose titles name the same kind of numbered item with different numbers (QA-2 and QA-3) are items of one series, not duplicates; a version (v17), a commit hash or a step number is not such an item. A pair checked by hand and kept as two (`muistio keep-both <a> <b>`, undone with `--undo`) is no longer listed while both memories read as they did then: an edit of either title or body lists it again, marked as changed since. Doctor says how many kept pairs it left out, and `--all` lists them. The mark stays in this database; sync does not carry it. A suspect memory is a retirement candidate if its source is gone, or if it has been suspect for 30 days and was not injected in that time.
- **Tokens** are estimated as `ceil(utf8 bytes / 3)`, deliberately above Claude's real count, so injections stay under budget.
- **Usage log:** every injection is logged, which ranking (usage), the panel, `doctor` and the status line read. At most once a day, at a session start, sessions whose last injection is older than 90 days are folded into `injection_summary` (per memory: times injected, sessions that used it, last injection) and their rows and context resets are deleted. Whole sessions go, subagents with their session, so none is counted twice; the session holding the newest row always stays. Every figure read from the log reads the same after a prune.
- **Fingerprints** hash the anchored lines after normalizing line endings and trailing whitespace (64-bit FNV-1a). A cheap size + mtime check skips unchanged files; a recently modified file is always re-read. Checking anchors in a hook never runs git; `verify` does, for commit anchors and to follow renamed files. (The Stop hook runs `git log` once, for the work log.)
- **Hot path:** hooks read metadata through a covering index, so a memory's status is read without its body, which can overflow onto extra pages. Each query word runs one FTS query. Hook connections do not checkpoint the WAL on close: the fsync it costs is paid by the next ordinary command or when the WAL reaches 1 000 pages. The binary links no GUI system libraries, which keeps process start near that of an empty program.

## Minimum supported Rust version

Development and releases use the latest stable Rust. The MSRV is **1.88** (`rust-version` in `Cargo.toml`, checked in CI). It is raised only when a dependency or a language feature we actually need requires it, and every raise is noted in the changelog or commit message. Users of the prebuilt binaries need no Rust at all.

## Sponsors

Muistio has no ads: nothing in your terminal, your session-start note, the panel or your agent's context is paid for, and Muistio never asks the model to pass anything on. It is funded by [GitHub Sponsors](https://github.com/sponsors/muistio-dev) instead, in three tiers:

- **Supporter**, 5 USD a month: your name in the thanks below.
- **Team**, 50 USD a month: your logo on the sponsor page of the Muistio site.
- **Company**, 250 USD a month: your logo on the home and sponsor pages, and a line of thanks in the docs.

Thanks to everyone who sponsors Muistio. No sponsors yet: yours could be the first.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
