# Security

## Reporting a vulnerability

Please report security problems privately, through GitHub's **Report a vulnerability** button on the repository's Security tab (a private security advisory). Do not open a public issue for them.

Say what you found, how to reproduce it, and which version or commit you used. You will get an answer within a week.

## What Muistio touches

- **Your memories** live in one SQLite file, `~/.muistio/muistio.db` (or `--db` / `$MUISTIO_DB`), and its log beside it (`~/.muistio/muistio.log`, or `$MUISTIO_LOG`). Muistio sends no telemetry and makes no network requests of its own.
- **Network:** `muistio sync` runs `git pull` and `git push` in the folder you give it when that folder is a git repository; use a private one. `muistio serve` listens on `127.0.0.1` only and asks for a token that changes on every launch. URL anchors are stored, never fetched.
- **Secrets:** every write removes `<private>…</private>` blocks and replaces credentials it recognises (API keys, tokens, JWTs, private keys, passwords in assignments) with a placeholder. `muistio scrub` finds what was stored before that. Recognition is pattern-based: do not rely on it to catch everything.
- **Settings files:** `muistio install` and `uninstall` change only Muistio's own entries in an agent's settings file, after copying the file to `<file>.muistio-backup`.
- **Hooks** run with your user's rights, as every Claude Code hook does. They read the hook input from the agent and write context back; an internal error is logged and the hook exits 0 with no output.
