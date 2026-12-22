//! The note the user sees when a session starts (`systemMessage`, never in
//! the model's context), laid out as a small screen: Muistio's mark (a
//! notepad and a red pen) beside the name, then what Claude was given,
//! what waits for the user, recent work here, what was remembered lately,
//! and the panel's link.
//!
//! Colours are ANSI escape sequences, which Claude Code shows as colour.
//! `NO_COLOR` (any value) or `MUISTIO_BANNER=plain` gives the same layout
//! without them. The figures come from the injection itself, so the note
//! cannot disagree with what Claude got.

use std::collections::HashMap;

use anyhow::Result;

use crate::inject::Injection;
use crate::model::{Anchor, AnchorKind};
use crate::store::Store;
use crate::worklog::SessionWork;

/// How many of the memories given to Claude the note names.
pub const TITLES: usize = 15;
/// How many recent sessions with edits here the note lists.
pub const SESSIONS: usize = 5;
/// How many memories written lately the note lists, and how far back.
pub const LATELY: usize = 5;
const LATELY_DAYS: f64 = 7.0;

/// Title widths, in characters.
const TITLE_WIDTH: usize = 110;

/// Whether the note is drawn in colour.
pub fn colour_wanted() -> bool {
    std::env::var_os("NO_COLOR").is_none()
        && std::env::var("MUISTIO_BANNER").map_or(true, |v| v != "plain")
}

/// ANSI styles, or nothing when colour is off.
struct Paint {
    on: bool,
}

/// Blue for headings and links, light enough to read on a dark terminal.
const TEXT_BLUE: (u8, u8, u8) = (0x5B, 0x9B, 0xF0);

/// One colour per marker, each distinct on a dark terminal: rules blue,
/// decisions gold, facts violet, a changed source red, used before green.
const RULE_COLOR: (u8, u8, u8) = TEXT_BLUE;
const DECISION_COLOR: (u8, u8, u8) = (0xE8, 0xB3, 0x4A);
const FACT_COLOR: (u8, u8, u8) = (0xB0, 0x8C, 0xF0);
const SUSPECT_COLOR: (u8, u8, u8) = (0xE0, 0x5A, 0x4A);
const USED_COLOR: (u8, u8, u8) = (0x6C, 0xC6, 0x6E);

/// Muistio's mark at note size, 10 by 6 pixels: outline (K), paper (W),
/// ruled lines (L) and the pen (R); a dot is the terminal's background. The
/// Claude Code card draws a larger one (`integrations/claude-code/hooks/card.ts`).
const MARK: [&str; 6] = [
    ".KKKKKK...",
    ".KWLLWK...",
    ".KWWWWK...",
    ".KWLLWK.R.",
    ".KWWWWKR..",
    ".KKKKKR...",
];

fn mark_color(pixel: u8) -> Option<(u8, u8, u8)> {
    match pixel {
        b'K' => Some((0x2C, 0x4F, 0xB8)),
        b'W' => Some((0xF5, 0xF7, 0xFA)),
        b'L' => Some((0x9A, 0xA6, 0xBF)),
        b'R' => Some((0xD2, 0x40, 0x2A)),
        _ => None,
    }
}

impl Paint {
    fn wrap(&self, code: &str, text: &str) -> String {
        if self.on {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
    fn rgb(&self, (r, g, b): (u8, u8, u8), t: &str) -> String {
        self.wrap(&format!("38;2;{r};{g};{b}"), t)
    }
    fn blue(&self, t: &str) -> String {
        self.rgb(TEXT_BLUE, t)
    }
    fn heading(&self, t: &str) -> String {
        let (r, g, b) = TEXT_BLUE;
        self.wrap(&format!("1;38;2;{r};{g};{b}"), t)
    }
    fn white(&self, t: &str) -> String {
        self.wrap("1;97", t)
    }
    fn dim(&self, t: &str) -> String {
        self.wrap("2", t)
    }
    fn warn(&self, t: &str) -> String {
        self.wrap("33", t)
    }
    /// One row (of three) of Muistio's mark, a notepad and a red pen, in
    /// half blocks: each character is two pixels, the upper one its
    /// foreground and the lower one its background. Without colour, the same
    /// shape in block characters.
    fn mark_row(&self, row: usize) -> String {
        let top = MARK[2 * row].as_bytes();
        let bottom = MARK[2 * row + 1].as_bytes();
        let mut out = String::new();
        for (&t, &b) in top.iter().zip(bottom) {
            if !self.on {
                // Paper is left blank, so the lines and the pen show.
                let ink = |c: u8| !matches!(c, b'.' | b'W');
                out.push(match (ink(t), ink(b)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                });
                continue;
            }
            // An empty half is left to the terminal's background: a half
            // block in the default colour would show as a grey stripe.
            let fg = |(r, g, bl): (u8, u8, u8)| format!("38;2;{r};{g};{bl}");
            let bg = |(r, g, bl): (u8, u8, u8)| format!("48;2;{r};{g};{bl}");
            match (mark_color(t), mark_color(b)) {
                (None, None) => out.push_str("\x1b[0m "),
                (None, Some(lo)) => out.push_str(&format!("\x1b[0;{}m▄", fg(lo))),
                (Some(hi), None) => out.push_str(&format!("\x1b[0;{}m▀", fg(hi))),
                (Some(hi), Some(lo)) => out.push_str(&format!("\x1b[{};{}m▀", fg(hi), bg(lo))),
            }
        }
        if self.on {
            out.push_str("\x1b[0m");
        }
        out
    }
}

/// `text` without ANSI colour sequences (`ESC [ ... m`).
pub fn strip_colour(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for d in chars.by_ref() {
                if d == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Remove colour from a hook answer's `systemMessage`, for agents other
/// than Claude Code, which would show the escape sequences as text.
pub fn uncolour_answer(answer: &mut serde_json::Value) {
    if let Some(m) = answer.get("systemMessage").and_then(|m| m.as_str()) {
        let plain = strip_colour(m);
        answer["systemMessage"] = serde_json::Value::String(plain);
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `1 299` for 1299: thin groups, as the figures read in Finnish and
/// Turkish and stay unambiguous in English.
fn grouped(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

/// `2026-12-21T18:06:12.000Z` as `21.12. 18:06`.
fn day_time(iso: &str) -> String {
    match (iso.get(5..7), iso.get(8..10), iso.get(11..16)) {
        (Some(m), Some(d), Some(t)) => format!("{d}.{m}. {t}"),
        _ => iso.to_string(),
    }
}

/// A stored UTC time as `21.12. 20:06` in this machine's time zone
/// (SQLite's `localtime`), or in UTC when that fails.
fn local_day_time(conn: &rusqlite::Connection, iso: &str) -> String {
    conn.query_row(
        "SELECT strftime('%d.%m. %H:%M', ?1, 'localtime')",
        [iso],
        |r| r.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .unwrap_or_else(|| day_time(iso))
}

/// A file's name without its folders.
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The marker before a memory's title: its kind, or that its source
/// changed.
fn marker(p: &Paint, kind: &str, status: &str) -> String {
    if status == "suspect" {
        return p.rgb(SUSPECT_COLOR, "▲");
    }
    match kind {
        "rule" => p.rgb(RULE_COLOR, "■"),
        "decision" => p.rgb(DECISION_COLOR, "◆"),
        "fact" => p.rgb(FACT_COLOR, "●"),
        _ => p.dim("○"),
    }
}

/// What the markers mean, once, beside the first list's heading.
fn legend(p: &Paint) -> String {
    let parts = [
        (marker(p, "rule", "active"), "rule"),
        (marker(p, "decision", "active"), "decision"),
        (marker(p, "fact", "active"), "fact"),
        (marker(p, "event", "active"), "event"),
        (marker(p, "", "suspect"), "source changed"),
        (p.rgb(USED_COLOR, "✓3"), "used in 3 sessions"),
        (p.dim("↳"), "its source"),
    ];
    parts
        .iter()
        .map(|(m, label)| format!("{m} {}", p.dim(label)))
        .collect::<Vec<_>>()
        .join("  ")
}

/// Where a memory came from, short: `hook.rs:40`, `parse_args in cli.rs`,
/// a commit's first seven characters, or a link's host.
fn source_label(a: &Anchor) -> String {
    let file = a.path.as_deref().map(file_name).unwrap_or(&a.target);
    match a.kind {
        AnchorKind::FileSpan => match a.line_start {
            Some(line) => format!("{file}:{line}"),
            None => file.to_string(),
        },
        AnchorKind::Symbol => {
            let name = a.target.split('@').next().unwrap_or(&a.target);
            format!("{name} in {file}")
        }
        AnchorKind::Commit => a.target.chars().take(7).collect(),
        AnchorKind::Url => {
            let rest = a.target.split("://").nth(1).unwrap_or(&a.target);
            rest.split(['/', '?', '#'])
                .next()
                .unwrap_or(rest)
                .to_string()
        }
    }
}

/// Each memory's first source, as [`source_label`] writes it.
fn first_sources(store: &Store, ids: &[i64]) -> Result<HashMap<i64, String>> {
    Ok(store
        .anchors_for(ids)?
        .into_iter()
        .filter_map(|(id, anchors)| anchors.first().map(|a| (id, source_label(a))))
        .collect())
}

/// A memory's line in a list: kind marker, ✓ and the number of sessions
/// it was used in (blank when none), its id, its title and, when it has
/// one, its source.
fn memory_line(
    p: &Paint,
    (kind, status, title): (&str, &str, &str),
    id: &str,
    used: u32,
    source: Option<&str>,
    width: usize,
) -> String {
    // A fixed column (up to ✓999), so ids and titles stay in line.
    let tick = if used > 0 {
        let t = format!("✓{}", used.min(999));
        let pad = 4usize.saturating_sub(t.chars().count());
        format!("{}{}", p.rgb(USED_COLOR, &t), " ".repeat(pad))
    } else {
        " ".repeat(4)
    };
    let (title, source) = match source {
        Some(s) => {
            let s = clip(s, 32);
            let room = width.saturating_sub(cells(&s) + 4).max(40);
            (clip(title, room), format!("  {}", p.dim(&format!("↳ {s}"))))
        }
        None => (clip(title, width), String::new()),
    };
    format!(
        "{} {tick} {} {title}{source}",
        marker(p, kind, status),
        p.dim(id)
    )
}

/// Characters that take two cells in a terminal: East Asian wide and
/// full-width letters. Emoji are left out of titles instead
/// ([`without_emoji`]): terminals disagree on their width.
fn is_wide(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6
        | 0x20000..=0x2FFFD | 0x30000..=0x3FFFD)
}

/// How many terminal cells `s` takes.
fn cells(s: &str) -> usize {
    s.chars().map(|c| if is_wide(c) { 2 } else { 1 }).sum()
}

/// Emoji drawn as pictures (Emoji_Presentation, and anything made so by
/// U+FE0F), and the joiners between them: a terminal may give one two
/// cells or one, so a line holding one ends out of line with the rest.
fn is_emoji(c: char) -> bool {
    matches!(c as u32,
        0x1F000..=0x1FAFF | 0xFE0F | 0x200D | 0x20E3
        | 0x231A..=0x231B | 0x23E9..=0x23EC | 0x23F0 | 0x23F3 | 0x25FD..=0x25FE
        | 0x2614..=0x2615 | 0x2648..=0x2653 | 0x267F | 0x2693 | 0x26A1
        | 0x26AA..=0x26AB | 0x26BD..=0x26BE | 0x26C4..=0x26C5 | 0x26CE | 0x26D4
        | 0x26EA | 0x26F2..=0x26F3 | 0x26F5 | 0x26FA | 0x26FD | 0x2705
        | 0x270A..=0x270B | 0x2728 | 0x274C | 0x274E | 0x2753..=0x2755 | 0x2757
        | 0x2795..=0x2797 | 0x27B0 | 0x27BF | 0x2B1B..=0x2B1C | 0x2B50 | 0x2B55)
}

/// `s` without emoji, as one line.
fn without_emoji(s: &str) -> String {
    s.chars()
        .filter(|c| !is_emoji(*c))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `s` as one line, without emoji, in at most `max` terminal cells, cut
/// with `…`.
fn clip(s: &str, max: usize) -> String {
    let line = without_emoji(s);
    if cells(&line) <= max {
        return line;
    }
    let mut out = String::new();
    let mut used = 0;
    for c in line.chars() {
        let w = if is_wide(c) { 2 } else { 1 };
        if used + w > max.saturating_sub(1) {
            break;
        }
        out.push(c);
        used += w;
    }
    format!("{}…", out.trim_end())
}

/// The last part of a project path, for the header.
fn project_name(project: &str) -> &str {
    project
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(project)
}

/// Where the note is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// As `systemMessage`: the mark and the name head the note.
    Note,
    /// In the Claude Code mod's card, which draws the name as its title
    /// and the mark beside the text: neither is in the note.
    Card,
}

/// How the note is drawn, and for whom.
#[derive(Debug, Clone, Copy)]
pub struct Look<'a> {
    /// ANSI colour, or plain text.
    pub colour: bool,
    pub layout: Layout,
    /// The agent the memories went to, as its users know it ("Claude").
    pub agent: &'a str,
}

pub fn render(
    store: &Store,
    injection: Option<&Injection>,
    recent: &[SessionWork],
    panel: Option<&str>,
    project: &str,
    look: Look<'_>,
) -> Result<String> {
    let Look {
        colour,
        layout,
        agent,
    } = look;
    let p = Paint { on: colour };
    let conn = store.connection();
    let kept: i64 = conn.query_row(
        "SELECT count(*) FROM memory WHERE status != 'retired'",
        [],
        |r| r.get(0),
    )?;
    let now: String = conn.query_row(
        "SELECT strftime('%d.%m.%Y %H:%M', 'now', 'localtime')",
        [],
        |r| r.get(0),
    )?;

    // In how many sessions each memory was used (✓ and the number).
    let usage = store.usage_counts()?;

    // What Claude was given, in injection order.
    let given = injection.filter(|i| !i.items.is_empty());
    let mut rows: HashMap<i64, (String, String, String)> = HashMap::new();
    if let Some(i) = given {
        let ids: Vec<String> = i.items.iter().map(|(id, _)| id.to_string()).collect();
        let mut stmt = conn.prepare(&format!(
            "SELECT id, kind, status, title FROM memory WHERE id IN ({})",
            ids.join(",")
        ))?;
        for row in stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))? {
            let (id, rest) = row?;
            rows.insert(id, rest);
        }
    }

    let mut out = Vec::new();
    // Header: the mark, three rows, beside the name and the figures.
    let summary = match given {
        Some(i) => {
            let mut kinds: Vec<(&str, usize)> = Vec::new();
            for (id, _) in &i.items {
                if let Some((kind, _, _)) = rows.get(id) {
                    match kinds.iter_mut().find(|(k, _)| k == kind) {
                        Some((_, n)) => *n += 1,
                        None => kinds.push((kind.as_str(), 1)),
                    }
                }
            }
            let kinds: Vec<String> = kinds
                .iter()
                .map(|(k, n)| match *k {
                    "rule" => plural(*n, "rule", "rules"),
                    "decision" => plural(*n, "decision", "decisions"),
                    "fact" => plural(*n, "fact", "facts"),
                    _ => plural(*n, "event", "events"),
                })
                .collect();
            format!(
                "{} of {} given to {agent}  {}",
                p.white(&i.items.len().to_string()),
                plural(kept as usize, "memory", "memories"),
                p.dim(&format!(
                    "· {} · ~{} tokens",
                    kinds.join(", "),
                    grouped(u64::from(i.total_tokens))
                ))
            )
        }
        None => format!(
            "none of {} matched this start",
            plural(kept as usize, "memory", "memories")
        ),
    };
    match layout {
        Layout::Note => {
            out.push(format!(
                "{}  {}{}",
                p.mark_row(0),
                p.heading("muistio"),
                p.dim(&format!("  ·  {}", project_name(project)))
            ));
            out.push(format!("{}  {summary}", p.mark_row(1)));
            out.push(format!("{}  {}", p.mark_row(2), p.dim(&now)));
        }
        Layout::Card => {
            out.push(p.dim(&format!("{}  ·  {now}", project_name(project))));
            out.push(summary);
        }
    }

    // The memories given, kind by marker.
    if let Some(i) = given {
        out.push(String::new());
        out.push(format!(
            "{}   {}",
            p.heading(&format!("Given to {agent}")),
            legend(&p)
        ));
        let ids: Vec<i64> = i.items.iter().map(|(id, _)| *id).collect();
        let sources = first_sources(store, &ids)?;
        let mut shown = 0;
        for (id, _) in &i.items {
            if shown == TITLES {
                break;
            }
            if let Some((kind, status, title)) = rows.get(id) {
                out.push(format!(
                    "  {}",
                    memory_line(
                        &p,
                        (kind, status, title),
                        &format!("{:>5}", format!("#{id}")),
                        usage.get(id).copied().unwrap_or(0),
                        sources.get(id).map(String::as_str),
                        TITLE_WIDTH,
                    )
                ));
                shown += 1;
            }
        }
        if i.items.len() > shown {
            out.push(p.dim(&format!(
                "          +{} more  (`muistio search`, or the panel)",
                i.items.len() - shown
            )));
        }
    }

    // What waits for the user.
    let pending: i64 = conn.query_row(
        "SELECT count(*) FROM suggestion WHERE status = 'pending'",
        [],
        |r| r.get(0),
    )?;
    let suspect: i64 = conn.query_row(
        "SELECT count(*) FROM memory WHERE status = 'suspect'",
        [],
        |r| r.get(0),
    )?;
    if pending > 0 || suspect > 0 {
        out.push(String::new());
        out.push(p.heading("Waiting for you"));
        if pending > 0 {
            out.push(format!(
                "  {} {}  {}",
                p.warn("●"),
                plural(
                    pending as usize,
                    "suggestion waits for your yes or no",
                    "suggestions wait for your yes or no"
                ),
                p.dim(&format!(
                    "`muistio suggestions`{}",
                    if panel.is_some() {
                        ", or the panel"
                    } else {
                        ""
                    }
                ))
            ));
        }
        if suspect > 0 {
            out.push(format!(
                "  {} {}  {}",
                p.warn("▲"),
                plural(
                    suspect as usize,
                    "memory's source changed since it was written",
                    "memories' sources changed since they were written"
                ),
                p.dim("`muistio list --suspect`")
            ));
        }
    }

    // Recent sessions with edits here.
    if !recent.is_empty() {
        out.push(String::new());
        out.push(format!(
            "{}  {}",
            p.heading("Recent work here"),
            p.dim("`muistio worklog`")
        ));
        for w in recent {
            // What the session did reads best from its newest commit; the
            // files say where.
            let names: Vec<&str> = w.files.iter().take(3).map(|(_, f)| file_name(f)).collect();
            let more = w.files.len().saturating_sub(3);
            let files = format!(
                "{}{}",
                clip(&names.join(", "), 48),
                if more > 0 {
                    format!(" +{more}")
                } else {
                    String::new()
                }
            );
            let when = p.blue(&local_day_time(conn, &w.ended_at));
            let line = match w.commits.first() {
                Some((sha, subject)) => {
                    let others = w.commits.len() - 1;
                    format!(
                        "  {when}  {}  {}",
                        clip(subject, 64),
                        p.dim(&format!(
                            "{sha}{} · {files}",
                            if others > 0 {
                                format!(" +{others}")
                            } else {
                                String::new()
                            }
                        ))
                    )
                }
                None => format!("  {when}  {}", p.dim(&format!("edited {files}"))),
            };
            out.push(line);
        }
    }

    // Memories written lately, in any project this store serves here.
    let mut stmt = conn.prepare(
        "SELECT id, kind, status, title, created_at FROM memory \
         WHERE status != 'retired' AND julianday(created_at) >= julianday('now') - ?1 \
         ORDER BY created_at DESC, id DESC LIMIT ?2",
    )?;
    let lately: Vec<(i64, String, String, String, String)> = stmt
        .query_map(rusqlite::params![LATELY_DAYS, LATELY as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if !lately.is_empty() {
        out.push(String::new());
        out.push(format!(
            "{}  {}{}",
            p.heading("Remembered lately"),
            p.dim(&format!("last {} days", LATELY_DAYS as u32)),
            // The legend stands beside the first list; with nothing given,
            // this is the first.
            if given.is_none() {
                format!("   {}", legend(&p))
            } else {
                String::new()
            }
        ));
        let ids: Vec<i64> = lately.iter().map(|l| l.0).collect();
        let sources = first_sources(store, &ids)?;
        for (id, kind, status, title, created) in &lately {
            out.push(format!(
                "  {}  {}",
                p.blue(&local_day_time(conn, created)),
                memory_line(
                    &p,
                    (kind, status, title),
                    &format!("#{id}"),
                    usage.get(id).copied().unwrap_or(0),
                    sources.get(id).map(String::as_str),
                    TITLE_WIDTH - 10,
                )
            ));
        }
    }

    if let Some(url) = panel {
        out.push(String::new());
        out.push(format!("{}  {}", p.heading("Panel"), p.blue(url)));
    }
    // Claude Code puts `SessionStart:startup says:` before the first line;
    // starting on the next one keeps the mark's rows in line.
    Ok(match layout {
        // Claude Code puts "SessionStart:startup says:" before the first
        // line; the mark starts on the next one.
        Layout::Note => format!("\n{}", out.join("\n")),
        Layout::Card => out.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_agents_get_the_note_without_colour() {
        let mut a = serde_json::json!({ "systemMessage": "\x1b[1;97mmuistio\x1b[0m · \x1b[38;2;1;2;3mx\x1b[0m" });
        uncolour_answer(&mut a);
        assert_eq!(a["systemMessage"], "muistio · x");
        let mut none = serde_json::json!({ "hookSpecificOutput": {} });
        uncolour_answer(&mut none);
        assert!(none.get("systemMessage").is_none());
    }

    #[test]
    fn figures_are_grouped_by_thousands() {
        assert_eq!(grouped(7), "7");
        assert_eq!(grouped(1299), "1 299");
        assert_eq!(grouped(1_234_567), "1 234 567");
    }

    #[test]
    fn file_names_drop_their_folders() {
        assert_eq!(file_name("src/hook.rs"), "hook.rs");
        assert_eq!(file_name("docs\\a.md"), "a.md");
        assert_eq!(file_name("README.md"), "README.md");
    }

    #[test]
    fn local_times_fall_back_to_utc_on_unreadable_input() {
        let store = Store::open_in_memory().unwrap();
        let shown = local_day_time(store.connection(), "2026-12-21T18:06:12.000Z");
        assert!(
            shown.starts_with("21.12. ") || shown.starts_with("22.12. "),
            "{shown}"
        );
        assert_eq!(
            local_day_time(store.connection(), "not a time"),
            "not a time"
        );
    }

    #[test]
    fn times_read_day_first() {
        assert_eq!(day_time("2026-12-21T18:06:12.000Z"), "21.12. 18:06");
    }

    #[test]
    fn the_mark_is_a_notepad_and_a_pen_without_colour_too() {
        let p = Paint { on: false };
        let rows: Vec<String> = (0..3).map(|r| p.mark_row(r)).collect();
        assert_eq!(rows, [" █▀██▀█   ", " █ ▄▄ █ ▄ ", " █▄▄▄▄█▀  "]);
        assert!(!p.blue("x").contains('\x1b'));
        // In colour, no half block is drawn in the terminal's default
        // colour (it shows as a stripe): empty cells are spaces.
        let lit = Paint { on: true };
        for r in 0..3 {
            let row = lit.mark_row(r);
            assert!(!row.contains("39;"), "{row:?}");
            assert!(!row.contains(";49m"), "{row:?}");
        }
    }

    fn anchor(kind: AnchorKind, target: &str, path: Option<&str>, line: Option<u32>) -> Anchor {
        Anchor {
            id: 1,
            memory_id: 1,
            kind,
            target: target.into(),
            path: path.map(Into::into),
            line_start: line,
            line_end: line,
            fingerprint: String::new(),
            file_size: None,
            file_mtime: None,
            state: crate::model::AnchorState::Ok,
            reason: None,
            checked_at: None,
            verified_at: String::new(),
        }
    }

    #[test]
    fn sources_are_short() {
        let a = anchor(
            AnchorKind::FileSpan,
            "src/hook.rs:40-52",
            Some("src/hook.rs"),
            Some(40),
        );
        assert_eq!(source_label(&a), "hook.rs:40");
        let a = anchor(
            AnchorKind::Symbol,
            "parse_args@src/cli.rs",
            Some("src/cli.rs"),
            None,
        );
        assert_eq!(source_label(&a), "parse_args in cli.rs");
        let a = anchor(
            AnchorKind::Commit,
            "4f2a9c1d0e3b@/code/app",
            Some("/code/app"),
            None,
        );
        assert_eq!(source_label(&a), "4f2a9c1");
        let a = anchor(
            AnchorKind::Url,
            "https://docs.rs/rusqlite/latest",
            None,
            None,
        );
        assert_eq!(source_label(&a), "docs.rs");
    }

    #[test]
    fn a_line_marks_use_and_source_and_keeps_its_width() {
        let p = Paint { on: false };
        let line = memory_line(
            &p,
            ("rule", "active", "Money is integer cents"),
            "#12",
            12,
            Some("money.rs:8"),
            110,
        );
        assert_eq!(line, "■ ✓12  #12 Money is integer cents  ↳ money.rs:8");
        let line = memory_line(&p, ("fact", "suspect", "Old port"), "#3", 0, None, 110);
        assert_eq!(line, "▲      #3 Old port");
        // Used in one session or in a hundred, the id starts in one column.
        let once = memory_line(&p, ("rule", "active", "a"), "#1", 1, None, 110);
        let often = memory_line(&p, ("rule", "active", "a"), "#1", 100, None, 110);
        assert_eq!(once.find("#1").map(|b| once[..b].chars().count()), Some(7));
        assert_eq!(
            often.find("#1").map(|b| often[..b].chars().count()),
            Some(7)
        );
        // A long title gives way to the source, which is never cut off.
        let long = "word ".repeat(40);
        let line = memory_line(
            &p,
            ("rule", "active", &long),
            "#1",
            0,
            Some("hook.rs:1"),
            110,
        );
        assert!(line.ends_with("↳ hook.rs:1"), "{line}");
        assert!(line.chars().count() <= 110 + 10, "{line}");
    }

    #[test]
    fn the_legend_names_every_marker_and_kinds_differ_in_colour() {
        let plain = legend(&Paint { on: false });
        for m in [
            "■ rule",
            "◆ decision",
            "● fact",
            "○ event",
            "▲ source changed",
            "✓3 used in 3 sessions",
            "↳ its source",
        ] {
            assert!(plain.contains(m), "{plain}");
        }
        let lit = Paint { on: true };
        let colours: Vec<String> = ["rule", "decision", "fact"]
            .iter()
            .map(|k| marker(&lit, k, "active"))
            .chain([marker(&lit, "rule", "suspect")])
            .collect();
        for (i, a) in colours.iter().enumerate() {
            for b in &colours[i + 1..] {
                assert_ne!(a.split('m').next(), b.split('m').next(), "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn titles_lose_their_emoji_and_wide_letters_count_twice() {
        assert_eq!(
            without_emoji("🚨 08.10 user angry ✅ done ⚠️ check"),
            "08.10 user angry done ⚠ check"
        );
        // Shapes the note uses as markers are not emoji.
        assert_eq!(without_emoji("■ ◆ ● ○ ▲ ✓ ↳"), "■ ◆ ● ○ ▲ ✓ ↳");
        assert_eq!(cells("税率は"), 6);
        let cut = clip("税率は八パーセントです", 9);
        assert_eq!(cut, "税率は八…");
        assert!(cells(&cut) <= 9, "{cut}");
        assert_eq!(clip("short", 9), "short");
    }

    #[test]
    fn project_names_are_the_last_part() {
        assert_eq!(project_name("c:/code/billing-api"), "billing-api");
        assert_eq!(project_name("D:\\work\\shop\\"), "shop");
    }
}
