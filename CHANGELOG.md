# Changelog

All notable changes to Muistio are listed here. Versions follow [Semantic Versioning](https://semver.org/); before 1.0 a minor version may change behaviour.

## [Unreleased]

First public version (0.1.0), not yet tagged.

- A store of rules, decisions, facts and events in one SQLite file, each memory optionally anchored to file lines, a whole file, a commit, a symbol or a URL. `verify` marks a memory *suspect* when its source changes, and follows files renamed in git.
- Writes only on purpose: `remember`, or a lesson suggested at the end of a session and approved on the command line (`approve`, `reject`) or in the local panel. The model cannot approve its own suggestions.
- Hooks for Claude Code (`SessionStart`, `UserPromptSubmit`, `PreToolUse`, `Stop`) that inject within a token budget and above a relevance threshold; Codex CLI, Gemini CLI and Cursor through `--agent`.
- `install` and `uninstall` for those agents' settings; `doctor` checks the store and the setup.
- MCP server over stdio: `search`, `remember`, `show`, `timeline`, `worklog`, `forget`, `verify`.
- Search across languages through a small curated lexicon (English, Finnish and Turkish throughout; eight more languages for common concepts), plus per-memory aliases.
- Import of Claude Code auto-memory directories and of durable observations from a claude-mem database; export and restore as JSON; `sync` across machines through a folder or a private git repository.
- `<private>` blocks and credentials are removed on every write.
- `view` (one HTML page), `serve` (a live local panel, whose link a new session shows you while it runs), `statusline`, and a work log of the files each session edited and their commits.
- A store is upgraded under the write lock in one transaction, after a verified backup; without the backup the upgrade does not run.
- Release binaries for Linux, macOS and Windows built from a tag.

### Fixed before release (found by scenario testing)

- A resumed session no longer receives its session-start memories a second time.
- Redaction placeholders (`[REDACTED:github-token]`) are no longer searchable words: a prompt about "github tokens" found every note that once held one, and `doctor` paired such notes as duplicates. Existing stores are re-indexed once.
- `restore` brings back a retired memory that shares its title with an active one, `--dry-run` counts what the real run does, and each memory keeps its sync uid and times (`export` now writes them), so a restored store that syncs is the same memories, not copies that undo deletions and retirements made since.
- A lesson suggested at the end of a session is scrubbed before its title is cut (a key cut short was no longer recognised and could be stored) and before it is shown.
- Concurrent writers wait for the write lock instead of failing at once with "database is locked": every write transaction starts with `BEGIN IMMEDIATE`, and a test keeps it that way.
- `sync`: a note written by hand gets its uid from its content, so the same note written on two machines is one memory and changes to it on either side reach the other (notes that only share a title stay apart); alias edits replace instead of adding up; two versions with one stamp settle; `forget --hard` reaches the other machines through a tombstone; commits left by a rejected push are pushed; a repository with a remote but no upstream publishes or follows, and stops instead of pushing a second branch when the remote's branch has another name; a git conflict in a memory file is settled by the store (last writer wins), any other conflict names the files; a commit refused in one run no longer blocks the next, a run that cannot reach the remote still syncs the folder, the folder may sit inside a larger repository (and be created by the first sync), and a repository made with `git init` gets the remote branch's other files; a file stamped in the future is reported.
- `import` of an unchanged note no longer overwrites a newer edit of its memory, nor an edit that came by sync from another machine (unless the note file is newer); imported memories are dated by their note file, and no longer brings back one deleted with `forget --hard` (an edited note still comes in).
- A muistio process left running on an older schema (an MCP server during an upgrade) stops writing and asks for a restart. After upgrading, restart your Claude Code sessions.
- A process opened before an upgrade can no longer write in the old way: every table refuses writes from a build that knows an older schema (triggers added by each upgrade), so `forget`, usage and every other write stop, not only `remember` (a build from this one on says to restart the session; a build from before it fails with "no such function: muistio_build_schema", the same thing in fewer words); and the index triggers call a function under a new name (schema v16), so a build from before this one fails instead of indexing a note its own way (a running old MCP server had put placeholder words back into the index). A test pins what the index function returns, so a change of it needs a new name and a re-index.
- Secrets assigned to key words in other languages are redacted (`şifre`, `parola`, `salasana`, `lösenord`, `adgangskode`, `passord`, `Passwort`, `Kennwort`, `wachtwoord`, `mot de passe`, `contraseña`); key names in any script are read (`ŞİFRE` too), and a key written right after text in another script (`DBのpassword=`) is still found.
- `merge` retires the other memories with the kept one's title (`merged into "…"`), not its number, which named another memory on the machines the reason synced to.
- `sync`: when both machines hold the same memory, the later stamp is taken too, so a deletion made in between holds or not the same way everywhere. Sync is checked by seeded random sequences of edits, aliases, retirements, deletions, restores and syncs on three machines; the seeds that found something always run.
- Hook errors are logged beside the database in use, so a store elsewhere (a test, `--db`, a copy) no longer writes into `~/.muistio/muistio.log`; a first sync into a repository with thousands of files passes its paths to git in batches under the Windows command-line limit.
- The panel and `view` page were redesigned in Muistio's colours, with the logo: an overview (active, suspect, waiting, retired, times shown), the mix of kinds, kind filters with counts, a colour per kind, details laid out as fields, anchors marked by state, the work log as a timeline, a dark theme and a phone layout. `/` focuses the search.
- A small store injects for a one-word prompt (IDF treats it as at least 30 memories); a read-only store still injects, at session start too; a damaged database names its upgrade backups; a closed output pipe is not an error.
- Also redacted: AWS key ids without digits and `Bearer` credentials (a name from code after the word stays). `verify` checks anchors before it takes the write lock. `remember` points out a memory with the same title, `import` names index links to missing files, `install` names a backup only when it made one, SUSPECT lines show a short path, the hook log has readable times, and four concepts joined the lexicon (session, decimal, comma, duration).
