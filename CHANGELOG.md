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
