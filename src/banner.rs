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

use crate::inject::{Injection, clip};
use crate::store::Store;
use crate::worklog::SessionWork;

/// How many of the memories given to Claude the note names.
pub const TITLES: usize = 8;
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
    fn blue(&self, t: &str) -> String {
        let (r, g, b) = TEXT_BLUE;
        self.wrap(&format!("38;2;{r};{g};{b}"), t)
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
        return p.warn("▲");
    }
    match kind {
        "rule" => p.blue("■"),
        "decision" => p.white("◆"),
        "fact" => p.blue("●"),
        _ => p.dim("○"),
    }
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

pub fn render(
    store: &Store,
    injection: Option<&Injection>,
    recent: &[SessionWork],
    panel: Option<&str>,
    project: &str,
    colour: bool,
    layout: Layout,
) -> Result<String> {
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
                "{} of {} given to Claude  {}",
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
        out.push(p.heading("Given to Claude"));
        let mut shown = 0;
        for (id, _) in &i.items {
            if shown == TITLES {
                break;
            }
            if let Some((kind, status, title)) = rows.get(id) {
                out.push(format!(
                    "  {} {} {}",
                    marker(&p, kind, status),
                    p.dim(&format!("{:>5}", format!("#{id}"))),
                    clip(title, TITLE_WIDTH)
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
            "{}  {}",
            p.heading("Remembered lately"),
            p.dim(&format!("last {} days", LATELY_DAYS as u32))
        ));
        for (id, kind, status, title, created) in &lately {
            out.push(format!(
                "  {}  {} {} {}",
                p.blue(&local_day_time(conn, created)),
                marker(&p, kind, status),
                p.dim(&format!("#{id}")),
                clip(title, TITLE_WIDTH - 10)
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

    #[test]
    fn project_names_are_the_last_part() {
        assert_eq!(project_name("c:/code/billing-api"), "billing-api");
        assert_eq!(project_name("D:\\work\\shop\\"), "shop");
    }
}
