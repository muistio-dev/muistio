# Contributing to Muistio

Thank you for helping. Muistio is small on purpose: one Rust binary, one SQLite file, no network. Changes are judged by what they do to recall, precision and hook latency, measured, not by how they read.

## Build and check

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

All three must pass on the latest stable Rust, and `cargo check --all-targets` on the minimum supported version (1.88, see the README). Raise the minimum only when a dependency or a language feature you need requires it, and say so in the commit message.

## Measure search changes

Anything that changes what a prompt finds (tokenizing, folding, the lexicon, ranking, thresholds) is measured on both eval sets before and after:

```sh
muistio eval eval/synthetic/cases.json
muistio eval eval/multilingual/cases.json
```

Both must still print `thresholds: met`, with no forbidden or silent failures. Compare case by case, not only the totals: a change that fixes two cases and breaks one shows the same recall as one that fixes one. Put the numbers in the commit message.

Sync is also checked by seeded random sequences of edits, aliases, retirements, deletions, restores and syncs on three machines (`random_operations_on_several_machines_settle_to_one_state`): 40 seeds by default; after a change to sync, run more with `MUISTIO_PROPERTY_SEEDS=2000 cargo test --release --lib random_operations`. A failure prints the seed and every step.

For speed, `cargo test --release --test latency -- --ignored --nocapture` times the hooks on 1,000 generated memories. On a busy machine single runs vary a lot; to compare two builds, run them interleaved on the same store and take each prompt's fastest time.

## Tests guard rules

Each rule in the code has a test that fails when the rule is removed. Before you send a change, revert each rule you added, one at a time, and check that a test fails; if none does, the test does not test it yet.

## Never commit real memories

Fixtures, eval notes and examples are synthetic and written by hand. Nothing derived from a real memory directory goes into the repository: no notes, titles, prompts, counts from a private eval or words taken from one, in files or in commit messages. Evaluate against your own memories outside the repository (`muistio eval` takes a cases file anywhere).

## The database

- Schema changes are new entries at the end of `MIGRATIONS` in `src/store.rs`; a shipped entry is never edited. Add a test that upgrades a store of the previous version with data in it.
- The full-text index uses external content: the `delete` triggers must pass exactly the text that was indexed. Whatever the triggers call (`muistio_index_text`, `muistio_size`) must give the same result for the same text forever, or old rows can no longer be removed from the index.
- Back up your own `~/.muistio/muistio.db` before running a build with a new migration: the first hook that opens it upgrades it.

## The lexicon

`src/lexicon.rs` maps words of eleven languages to shared concepts. A new member must not reach into another group: `a_member_does_not_reach_into_another_group` checks it, and its allowlist is for real compounds only. Words of three characters or fewer, and words that are a common word in another language, are exact members (`=`).

## Approval stays with people

Memories are written only by an explicit `remember` or when a person approves a suggestion, on the command line or in the local panel (`muistio serve`). Never offer approval over MCP or from any path the model can call by itself.

## Commits

Say what changed and why, with the measurements. One concern per commit. By contributing you agree that your work is licensed under both the MIT and the Apache-2.0 license, as the project is.
