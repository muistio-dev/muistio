//! Anchors: what a memory was learned from, and a fingerprint to notice when
//! that source changes.
//!
//! Anchor specs, as typed on the command line or sent over MCP:
//!
//! | spec                               | kind        | checked by                           |
//! |------------------------------------|-------------|--------------------------------------|
//! | `src/x.rs:12-30`, `file:src/x.rs:7`| `file_span` | fingerprint of the normalized lines  |
//! | `src/x.rs` (no range)              | `file_span` | fingerprint of the whole file        |
//! | `commit:abc1234` / `commit:abc1234@../repo` | `commit` | `git cat-file -e` in that repo |
//! | `symbol:parse_config@src/x.rs`     | `symbol`    | the name still occurs in the file    |
//! | `url:https://…` / `https://…`      | `url`       | not checked in v1 (no network)       |
//!
//! Relative paths are resolved against the current directory.
//!
//! **Fingerprint.** Lines are split on `\n`, a trailing `\r` and all trailing
//! whitespace are removed from each line, a leading BOM is dropped, and the
//! lines are joined with `\n`. The result is hashed with 64-bit FNV-1a and
//! stored as `fnv1a64:<16 hex digits>`. So CRLF/LF conversion and trailing
//! whitespace edits do not make a memory suspect; any other edit inside the
//! span does. FNV is not collision resistant against an adversary, which is
//! fine for noticing edits and keeps the binary free of a hashing crate; the
//! prefix lets a later version switch algorithms.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail, ensure};

use crate::model::{AnchorKind, AnchorState, NewAnchor};
use crate::paths::{git_root, normalize_path, physical};

/// 64-bit FNV-1a, tagged with its name.
pub fn fingerprint(normalized: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in normalized.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("fnv1a64:{hash:016x}")
}

/// The normalized text of lines `start..=end` (1-based), or of the whole file
/// when no range is given. `Err(line_count)` if the range is past the end.
pub fn normalized_span(
    text: &str,
    start: Option<u32>,
    end: Option<u32>,
) -> std::result::Result<String, usize> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    match (start, end) {
        (Some(s), Some(e)) => {
            let (s, e) = (s as usize, e as usize);
            if s == 0 || e < s || e > lines.len() {
                return Err(lines.len());
            }
            Ok(lines[s - 1..e].join("\n"))
        }
        _ => {
            while lines.last().is_some_and(|l| l.is_empty()) {
                lines.pop();
            }
            Ok(lines.join("\n"))
        }
    }
}

/// Size in bytes and modification time in nanoseconds since the epoch.
pub fn file_stat(path: &Path) -> io::Result<(i64, i64)> {
    let meta = std::fs::metadata(path)?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    Ok((meta.len() as i64, mtime))
}

/// How close to "now" a modification time may be and still be trusted.
pub const RACY_WINDOW_NS: i64 = 2_000_000_000;

/// The mtime to remember for the size+mtime shortcut, or `None` if it is too
/// recent to trust. A file written twice within one clock tick keeps the same
/// mtime; if we recorded that mtime, a second same-size edit would be skipped.
/// So, like git's "racily clean" rule, a fresh mtime is not stored and the
/// next check reads the file again.
pub fn trusted_mtime(mtime_ns: i64) -> Option<i64> {
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(i64::MAX);
    (mtime_ns < now.saturating_sub(RACY_WINDOW_NS)).then_some(mtime_ns)
}

/// Parse `12`, `12-30` into an inclusive 1-based range.
fn parse_range(s: &str) -> Option<(u32, u32)> {
    let (a, b) = match s.split_once('-') {
        Some((a, b)) => (a, b),
        None => (s, s),
    };
    let a: u32 = a.trim().parse().ok()?;
    let b: u32 = b.trim().parse().ok()?;
    Some((a, b))
}

/// Split `path:12-30` into the path and an optional range. A Windows drive
/// colon (`C:\x`) is not mistaken for a range.
pub fn split_span(spec: &str) -> (&str, Option<(u32, u32)>) {
    if let Some((path, range)) = spec.rsplit_once(':')
        && !path.is_empty()
        && let Some(r) = parse_range(range)
    {
        return (path, Some(r));
    }
    (spec, None)
}

fn file_span(spec: &str, cwd: &Path) -> Result<NewAnchor> {
    let (raw_path, range) = split_span(spec);
    let path = normalize_path(&physical(&cwd.join(raw_path)), cwd);
    let text = std::fs::read(&path).with_context(|| format!("cannot read {raw_path}"))?;
    let text = String::from_utf8_lossy(&text);
    let (start, end) = match range {
        Some((s, e)) => {
            ensure!(s >= 1 && e >= s, "bad line range {s}-{e} in {spec}");
            (Some(s), Some(e))
        }
        None => (None, None),
    };
    let span = normalized_span(&text, start, end).map_err(|count| {
        anyhow::anyhow!(
            "{raw_path} has {count} lines; cannot anchor lines {}-{}",
            start.unwrap_or(0),
            end.unwrap_or(0)
        )
    })?;
    let (size, mtime) = file_stat(Path::new(&path))?;
    let target = match (start, end) {
        (Some(s), Some(e)) if s == e => format!("{path}:{s}"),
        (Some(s), Some(e)) => format!("{path}:{s}-{e}"),
        _ => path.clone(),
    };
    Ok(NewAnchor {
        kind: AnchorKind::FileSpan,
        target,
        path: Some(path),
        line_start: start,
        line_end: end,
        fingerprint: fingerprint(&span),
        file_size: Some(size),
        file_mtime: trusted_mtime(mtime),
        state: AnchorState::Ok,
        reason: None,
    })
}

/// Run git with the given arguments in `repo`; `Ok(Some(stdout))` on success,
/// `Ok(None)` if git ran and said no, `Err` if git could not be run.
pub(crate) fn git(repo: &Path, args: &[&str]) -> io::Result<Option<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

pub(crate) fn is_hex_sha(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn commit(spec: &str, cwd: &Path) -> Result<NewAnchor> {
    let (sha, repo_dir): (&str, PathBuf) = match spec.split_once('@') {
        Some((sha, dir)) => (
            sha,
            PathBuf::from(normalize_path(&physical(&cwd.join(dir)), cwd)),
        ),
        None => (spec, cwd.to_path_buf()),
    };
    ensure!(
        is_hex_sha(sha),
        "'{sha}' is not a commit sha (7-40 hex digits)"
    );
    let Some(root) = git_root(&repo_dir) else {
        bail!("{} is not inside a git repository", repo_dir.display());
    };
    let rev = format!("{sha}^{{commit}}");
    let full = git(&root, &["rev-parse", "--verify", "--quiet", &rev])
        .context("cannot run git")?
        .with_context(|| format!("commit {sha} not found in {}", root.display()))?;
    let root = normalize_path(&root, cwd);
    Ok(NewAnchor {
        kind: AnchorKind::Commit,
        target: format!("{}@{root}", &full[..full.len().min(12)]),
        path: Some(root),
        line_start: None,
        line_end: None,
        fingerprint: full,
        file_size: None,
        file_mtime: None,
        state: AnchorState::Ok,
        reason: None,
    })
}

/// Whether `name` occurs in `text` as a whole identifier.
pub fn contains_identifier(text: &str, name: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + name.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

fn symbol(spec: &str, cwd: &Path) -> Result<NewAnchor> {
    let Some((name, raw_path)) = spec.split_once('@') else {
        bail!("symbol anchors look like symbol:<name>@<file>");
    };
    ensure!(!name.trim().is_empty(), "empty symbol name");
    let path = normalize_path(&physical(&cwd.join(raw_path)), cwd);
    let text = std::fs::read(&path).with_context(|| format!("cannot read {raw_path}"))?;
    ensure!(
        contains_identifier(&String::from_utf8_lossy(&text), name),
        "symbol {name} not found in {raw_path}"
    );
    let (size, mtime) = file_stat(Path::new(&path))?;
    Ok(NewAnchor {
        kind: AnchorKind::Symbol,
        target: format!("{name}@{path}"),
        path: Some(path),
        line_start: None,
        line_end: None,
        fingerprint: name.to_string(),
        file_size: Some(size),
        file_mtime: trusted_mtime(mtime),
        state: AnchorState::Ok,
        reason: None,
    })
}

fn url(spec: &str) -> Result<NewAnchor> {
    ensure!(
        spec.starts_with("http://") || spec.starts_with("https://"),
        "url anchors must start with http:// or https://"
    );
    Ok(NewAnchor {
        kind: AnchorKind::Url,
        target: spec.to_string(),
        path: None,
        line_start: None,
        line_end: None,
        fingerprint: String::new(),
        file_size: None,
        file_mtime: None,
        state: AnchorState::Unverifiable,
        reason: Some("URLs are not checked (no network access in v1)".into()),
    })
}

/// Resolve an anchor spec into a fingerprinted anchor. Fails if the source
/// does not exist: an anchor must point at something real when it is made.
pub fn resolve(spec: &str, cwd: &Path) -> Result<NewAnchor> {
    let spec = spec.trim();
    ensure!(!spec.is_empty(), "empty anchor");
    if let Some(rest) = spec.strip_prefix("url:") {
        return url(rest);
    }
    if spec.starts_with("http://") || spec.starts_with("https://") {
        return url(spec);
    }
    if let Some(rest) = spec.strip_prefix("commit:") {
        return commit(rest, cwd);
    }
    if let Some(rest) = spec.strip_prefix("symbol:") {
        return symbol(rest, cwd);
    }
    file_span(spec.strip_prefix("file:").unwrap_or(spec), cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_ignores_line_endings_and_trailing_space_only() {
        let lf = "fn a() {\n    1\n}\n";
        let crlf = "fn a() {  \r\n    1\t\r\n}\r\n";
        let edited = "fn a() {\n    2\n}\n";
        let span = |t: &str| fingerprint(&normalized_span(t, Some(1), Some(3)).unwrap());
        assert_eq!(span(lf), span(crlf));
        assert_ne!(span(lf), span(edited));
        // Leading indentation is content.
        assert_ne!(span(lf), span("fn a() {\n1\n}\n"));
    }

    #[test]
    fn span_out_of_range_reports_line_count() {
        assert_eq!(normalized_span("a\nb\n", Some(2), Some(5)), Err(2));
        assert_eq!(normalized_span("a\nb\n", Some(0), Some(1)), Err(2));
        assert_eq!(normalized_span("\u{feff}a\n\n\n", None, None).unwrap(), "a");
    }

    #[test]
    fn known_fnv_vectors() {
        assert_eq!(fingerprint(""), "fnv1a64:cbf29ce484222325");
        assert_eq!(fingerprint("a"), "fnv1a64:af63dc4c8601ec8c");
    }

    #[test]
    fn split_span_handles_drive_letters() {
        assert_eq!(split_span("src/x.rs:12-30"), ("src/x.rs", Some((12, 30))));
        assert_eq!(split_span("src/x.rs:7"), ("src/x.rs", Some((7, 7))));
        assert_eq!(split_span(r"C:\x\y.rs"), (r"C:\x\y.rs", None));
        assert_eq!(split_span(r"C:\x\y.rs:3-4"), (r"C:\x\y.rs", Some((3, 4))));
        assert_eq!(split_span("notes.md"), ("notes.md", None));
    }

    #[test]
    fn identifiers_match_whole_words_only() {
        assert!(contains_identifier("let parse_config = 1;", "parse_config"));
        assert!(!contains_identifier(
            "let parse_config2 = 1;",
            "parse_config"
        ));
        assert!(!contains_identifier("my_parse_config()", "parse_config"));
    }

    #[test]
    fn resolve_file_span_and_reject_bad_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "one\ntwo\nthree\n").unwrap();
        let a = resolve("a.rs:2-3", dir.path()).unwrap();
        assert_eq!(a.kind, AnchorKind::FileSpan);
        assert_eq!((a.line_start, a.line_end), (Some(2), Some(3)));
        assert_eq!(a.fingerprint, fingerprint("two\nthree"));
        assert!(a.target.ends_with("a.rs:2-3"));
        assert!(resolve("a.rs:2-9", dir.path()).is_err());
        assert!(resolve("a.rs:3-2", dir.path()).is_err());
        assert!(resolve("missing.rs:1", dir.path()).is_err());
        assert!(resolve("", dir.path()).is_err());
    }

    #[test]
    fn resolve_url_is_unverifiable() {
        let a = resolve("https://example.com/x", Path::new(".")).unwrap();
        assert_eq!(a.kind, AnchorKind::Url);
        assert_eq!(a.state, AnchorState::Unverifiable);
        assert!(resolve("url:ftp://x", Path::new(".")).is_err());
    }

    #[test]
    fn resolve_symbol_requires_the_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn load_config() {}").unwrap();
        assert!(resolve("symbol:load_config@a.rs", dir.path()).is_ok());
        assert!(resolve("symbol:save_config@a.rs", dir.path()).is_err());
        assert!(resolve("symbol:load_config", dir.path()).is_err());
    }

    #[test]
    fn resolve_commit_rejects_non_sha_and_non_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(resolve("commit:xyz", dir.path()).is_err());
        assert!(resolve("commit:abcdef1", dir.path()).is_err());
    }
}
