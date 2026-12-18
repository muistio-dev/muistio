//! `muistio view`: the whole store as one self-contained HTML page.
//!
//! No server, no network, no worker: the page is written to a file (by
//! default `~/.muistio/view.html`) with the data embedded as JSON and a
//! little script for filtering. It shows every memory (retired ones behind
//! a toggle) with its body, aliases, anchors, how often it was injected and
//! used, and the recent work log. Text passes through
//! [`crate::redact::scrub`] once more, in case a row predates redaction.

use std::collections::HashMap;

use anyhow::Result;
use serde_json::{Value, json};

use crate::model::Status;
use crate::redact::scrub;
use crate::store::{ListFilter, Store};

/// `2026-12-17T23:30:12.000Z` as `2026-12-17`.
fn day(iso: &str) -> String {
    match (iso.get(0..4), iso.get(5..7), iso.get(8..10)) {
        (Some(y), Some(m), Some(d)) => format!("{y}-{m}-{d}"),
        _ => iso.to_string(),
    }
}

/// The page's data: memories and recent sessions.
pub fn data(store: &Store) -> Result<Value> {
    let memories = store.list(&ListFilter {
        statuses: vec![Status::Active, Status::Suspect, Status::Retired],
        limit: usize::MAX >> 1,
        ..ListFilter::default()
    })?;
    let used = store.usage_counts()?;
    let mut injected: HashMap<i64, (i64, String)> = HashMap::new();
    {
        let mut stmt = store.connection().prepare(
            "SELECT memory_id, sum(n), max(last) FROM ( \
                 SELECT memory_id, count(*) AS n, max(at) AS last FROM injection_log \
                 GROUP BY memory_id UNION ALL \
                 SELECT memory_id, injected, last_at FROM injection_summary) GROUP BY memory_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?;
        for row in rows {
            let (id, v) = row?;
            injected.insert(id, v);
        }
    }
    let list: Vec<Value> = memories
        .iter()
        .map(|m| {
            let (times, last) = injected.get(&m.id).cloned().unwrap_or((0, String::new()));
            json!({
                "id": m.id,
                "kind": m.kind.as_str(),
                "status": m.status.as_str(),
                "reason": m.status_reason,
                "project": m.project,
                "title": scrub(&m.title).text,
                "body": scrub(&m.body).text,
                "aliases": m.aliases.iter().map(|a| scrub(a).text).collect::<Vec<_>>(),
                "source": m.source_key,
                "created": day(&m.created_at),
                "updated": m.updated_at.as_deref().map(day),
                "anchors": m.anchors.iter().map(|a| json!({
                    "target": a.target, "state": a.state.as_str()
                })).collect::<Vec<_>>(),
                "injected": times,
                "last_injected": (!last.is_empty()).then(|| day(&last)),
                "used": used.get(&m.id).copied().unwrap_or(0),
            })
        })
        .collect();
    let sessions: Vec<Value> = crate::worklog::sessions(store, None, 30.0, None, 50)?
        .iter()
        .map(|w| {
            json!({
                "when": crate::worklog::short_time(&w.ended_at),
                "files": w.files.iter().map(|(_, p)| p).collect::<Vec<_>>(),
                "commits": w.commits.iter().map(|(s, m)| format!("{s} {m}")).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(json!({ "memories": list, "sessions": sessions }))
}

/// The complete HTML page, data and script inside: one file to open.
pub fn page(store: &Store) -> Result<String> {
    let data = serde_json::to_string(&data(store)?)?
        // Inside <script>: no "</" may end the element early, and no "<!--"
        // may open a comment. Both stay valid JSON (`\/`, `\u0021`).
        .replace("</", "<\\/")
        .replace("<!--", "<\\u0021--");
    // The data goes in last, so text in it is never taken for a placeholder.
    Ok(SKELETON
        .replace("__STYLE__", &format!("<style>\n{STYLE}</style>"))
        .replace("__LIVE__", "0")
        .replace("__SCRIPT__", &format!("<script>\n{SCRIPT}</script>"))
        .replace("__DATA__", &data))
}

/// The page `muistio serve` sends: no data in it (the script fetches it with
/// the launch token), and style and script as files of their own, so the
/// panel's content security policy can forbid any inline script.
pub fn live_page() -> String {
    SKELETON
        .replace("__STYLE__", r#"<link rel="stylesheet" href="/app.css">"#)
        .replace("__LIVE__", "1")
        .replace("__SCRIPT__", r#"<script src="/app.js"></script>"#)
        .replace("__DATA__", "null")
}

/// The page's style sheet.
pub const STYLE: &str = r#":root { --bg:#fbfaf8; --fg:#1d1d1b; --muted:#6b6862; --line:#e4e1db; --chip:#efece6; --warn:#9a5b00; --off:#9c9890; }
@media (prefers-color-scheme: dark) { :root { --bg:#161615; --fg:#e8e6e1; --muted:#9a968e; --line:#2c2b28; --chip:#24231f; --warn:#e0a24a; --off:#6d6a63; } }
* { box-sizing:border-box; }
body { margin:0; font:14px/1.45 system-ui, -apple-system, "Segoe UI", sans-serif; background:var(--bg); color:var(--fg); }
header { position:sticky; top:0; background:var(--bg); border-bottom:1px solid var(--line); padding:10px 16px; display:flex; gap:8px; flex-wrap:wrap; align-items:center; z-index:1; }
header strong { margin-right:8px; }
input, select { font:inherit; color:inherit; background:var(--bg); border:1px solid var(--line); border-radius:6px; padding:5px 8px; }
input[type=search] { flex:1 1 240px; min-width:0; }
main { padding:8px 16px 40px; max-width:1100px; }
.count { color:var(--muted); margin:6px 0 10px; }
details { border-bottom:1px solid var(--line); padding:6px 0; }
summary { cursor:pointer; display:flex; gap:8px; align-items:baseline; list-style:none; }
summary::-webkit-details-marker { display:none; }
.id { color:var(--muted); font-variant-numeric:tabular-nums; min-width:3.5em; }
.chip { background:var(--chip); border-radius:4px; padding:0 6px; font-size:12px; color:var(--muted); white-space:nowrap; }
.suspect { color:var(--warn); }
.retired .t { color:var(--off); text-decoration:line-through; }
.t { flex:1; min-width:0; }
.meta { color:var(--muted); font-size:12px; margin:6px 0 4px 3.5em; }
pre { white-space:pre-wrap; word-break:break-word; margin:6px 0 6px 3.5em; max-height:60vh; overflow:auto; border-left:2px solid var(--line); padding-left:10px; font:13px/1.5 ui-monospace, Consolas, monospace; }
h2 { font-size:15px; margin:28px 0 8px; }
.session { border-bottom:1px solid var(--line); padding:6px 0; }
.session .when { color:var(--muted); font-variant-numeric:tabular-nums; }
button { font:inherit; color:inherit; background:var(--chip); border:1px solid var(--line); border-radius:6px; padding:3px 10px; cursor:pointer; }
button.go { border-color:var(--fg); }
.actions { margin:6px 0 4px 3.5em; display:flex; gap:8px; }
.suggestion { border-bottom:1px solid var(--line); padding:8px 0; }
#notice { color:var(--warn); }
"#;

/// The page's script, for both pages.
pub const SCRIPT: &str = r#"// One script for both pages: the file `muistio view` writes (data embedded,
// read only) and the panel `muistio serve` runs (data fetched with the
// launch token from the URL fragment, live, with actions). All text goes in
// through textContent: notes and suggestions are written by a model.
const live = document.body.dataset.live === '1';
const token = live ? new URLSearchParams(location.hash.slice(1)).get('t') : null;
let D = { memories: [], sessions: [], suggestions: [] };
let version = null;
const el = (tag, cls, text) => { const e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; };
const fold = s => (s || '').toLowerCase().normalize('NFD').replace(/[\u0300-\u036f]/g, '').replace(/ı/g, 'i');
const setStatus = text => { document.getElementById('notice').textContent = text; };
function prepare() {
  for (const m of D.memories) m._title = fold([m.title, (m.aliases || []).join(' ')].join(' '));
  for (const m of D.memories) m._text = fold([m.title, m.body, (m.aliases || []).join(' '), m.project || '', '#' + m.id].join(' '));
}
async function api(path, body) {
  const headers = { 'X-Muistio-Token': token };
  if (body) headers['Content-Type'] = 'application/json';
  const r = await fetch(path, { method: body ? 'POST' : 'GET', headers, body: body ? JSON.stringify(body) : undefined, cache: 'no-store' });
  const text = await r.text();
  if (!r.ok) throw new Error(text || r.status);
  return JSON.parse(text);
}
// A button that acts on the second click, so one stray click changes nothing.
function twoStep(label, sure, run) {
  const b = el('button', null, label);
  b.addEventListener('click', async () => {
    if (b.dataset.armed !== '1') { b.dataset.armed = '1'; b.textContent = sure; b.className = 'go'; return; }
    b.disabled = true;
    try { await run(); await refresh(); } catch (e) { setStatus(String(e.message || e)); b.disabled = false; }
  });
  return b;
}
function render() {
  const words = fold(document.getElementById('q').value).split(/\s+/).filter(Boolean);
  const kind = document.getElementById('kind').value, status = document.getElementById('status').value, sort = document.getElementById('sort').value;
  let shown = D.memories.filter(m =>
    (!kind || m.kind === kind) &&
    (status === 'all' || (status === 'live' ? m.status !== 'retired' : m.status === status)) &&
    words.every(w => m._text.includes(w)));
  // While searching, memories whose title or aliases hold more of the
  // words come first; then the chosen order.
  const inTitle = m => words.filter(w => m._title.includes(w)).length;
  const order = sort === 'id' ? (a, b) => a.id - b.id : (a, b) => b[sort] - a[sort] || a.id - b.id;
  shown = shown.slice().sort((a, b) => (words.length ? inTitle(b) - inTitle(a) : 0) || order(a, b));
  document.getElementById('count').textContent = shown.length + ' of ' + D.memories.length + ' memories';
  const list = document.getElementById('list'); list.replaceChildren();
  for (const m of shown.slice(0, 500)) {
    const d = el('details', m.status);
    const s = el('summary');
    s.append(el('span', 'id', '#' + m.id), el('span', 'chip', m.kind));
    if (m.status === 'suspect') s.append(el('span', 'chip suspect', 'SUSPECT'));
    s.append(el('span', 't', m.title));
    if (m.injected) s.append(el('span', 'chip', m.injected + '× shown' + (m.used ? ', used in ' + m.used : '')));
    d.append(s);
    d.addEventListener('toggle', () => {
      if (!d.open || d.dataset.filled) return; d.dataset.filled = 1;
      const meta = [m.project ? 'project ' + m.project : 'global', 'written ' + m.created];
      if (m.updated) meta.push('updated ' + m.updated);
      if (m.last_injected) meta.push('last shown ' + m.last_injected);
      if (m.reason) meta.push(m.status + ': ' + m.reason);
      if (m.source) meta.push(m.source);
      if (m.aliases && m.aliases.length) meta.push('aliases: ' + m.aliases.join(', '));
      for (const a of m.anchors || []) meta.push('anchor ' + a.target + ' (' + a.state + ')');
      d.append(el('div', 'meta', meta.join(' · ')));
      if (m.body && m.body.trim() !== m.title.trim()) d.append(el('pre', null, m.body));
      if (live && m.status !== 'retired') {
        const row = el('div', 'actions');
        row.append(twoStep('Retire', 'Retire #' + m.id + '?', () => api('/api/retire', { id: m.id })));
        d.append(row);
      }
    });
    list.append(d);
  }
  if (shown.length > 500) list.append(el('div', 'count', (shown.length - 500) + ' more: narrow the search'));
}
function renderSessions() {
  const ss = document.getElementById('sessions'); ss.replaceChildren();
  if (!D.sessions.length) ss.append(el('div', 'count', 'No sessions with edits.'));
  for (const w of D.sessions) {
    const r = el('div', 'session');
    r.append(el('span', 'when', w.when + ' UTC  '), el('span', null, w.files.slice(0, 12).join(', ') + (w.files.length > 12 ? ' (+' + (w.files.length - 12) + ')' : '')));
    if (w.commits.length) r.append(el('div', 'meta', w.commits.join(' · ')));
    ss.append(r);
  }
}
function renderSuggestions() {
  const list = document.getElementById('suggestions'); list.replaceChildren();
  const pending = D.suggestions || [];
  document.getElementById('pending').hidden = !live || !pending.length;
  for (const s of pending) {
    const r = el('div', 'suggestion');
    const head = el('div');
    head.append(el('span', 'id', 's' + s.id + ' '), el('span', 'chip', s.kind), el('span', 't', ' ' + s.title));
    r.append(head, el('div', 'meta', (s.project ? 'project ' + s.project : 'global') + ' · suggested ' + s.created));
    if (s.body && s.body.trim() !== s.title.trim()) r.append(el('pre', null, s.body));
    const row = el('div', 'actions');
    row.append(
      twoStep('Approve', 'Approve as a ' + s.kind + '?', () => api('/api/approve', { id: s.id })),
      twoStep('Reject', 'Reject for good?', () => api('/api/reject', { id: s.id })));
    r.append(row);
    list.append(r);
  }
}
function show() { prepare(); render(); renderSessions(); renderSuggestions(); }
async function refresh() { const d = await api('/api/data'); version = d.version; D = d; show(); setStatus(''); }
async function poll() {
  try { const v = await api('/api/version'); if (v.version !== version) await refresh(); else setStatus(''); }
  catch (e) { setStatus('Not connected: the panel was stopped, or this is an old link. (' + (e.message || e) + ')'); }
}
for (const id of ['q', 'kind', 'status', 'sort']) document.getElementById(id).addEventListener('input', render);
if (!live) { D = JSON.parse(document.getElementById('data').textContent); show(); }
else if (!token) setStatus('Open the link that muistio serve printed: it carries the access token.');
else { refresh().catch(e => setStatus(String(e.message || e))); setInterval(poll, 2000); }
"#;

const SKELETON: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Muistio</title>
__STYLE__
</head>
<body data-live="__LIVE__">
<header>
  <strong>Muistio</strong>
  <input type="search" id="q" placeholder="Search title, body, aliases" autofocus>
  <select id="kind"><option value="">all kinds</option><option>rule</option><option>decision</option><option>fact</option><option>event</option></select>
  <select id="status"><option value="live">active + suspect</option><option value="suspect">suspect</option><option value="retired">retired</option><option value="all">all</option></select>
  <select id="sort"><option value="id">by id</option><option value="injected">most injected</option><option value="used">most used</option></select>
</header>
<main>
  <div id="notice"></div>
  <section id="pending" hidden>
    <h2>Suggestions waiting for approval</h2>
    <div id="suggestions"></div>
  </section>
  <div class="count" id="count"></div>
  <div id="list"></div>
  <h2>Work log (30 days)</h2>
  <div id="sessions"></div>
</main>
<script id="data" type="application/json">__DATA__</script>
__SCRIPT__
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::{self, Approval};
    use crate::model::{Kind, NewMemory};

    #[test]
    fn element_ids_are_unique() {
        // The script finds elements by id; a repeated id hands it the wrong
        // one (a message once emptied the status filter).
        let html = live_page();
        let mut ids: Vec<&str> = html
            .split("id=\"")
            .skip(1)
            .map(|r| &r[..r.find('"').unwrap()])
            .collect();
        let n = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), n, "{ids:?}");
        for id in ["q", "kind", "status", "sort", "notice", "suggestions"] {
            assert!(ids.contains(&id), "{id}");
        }
    }

    #[test]
    fn page_embeds_every_memory_and_cannot_be_broken_out_of() {
        let store = Store::open_in_memory().unwrap();
        let new = NewMemory {
            kind: Kind::Rule,
            title: "Never </script><script>alert(1)</script> here".into(),
            body: "<!-- x --> body".into(),
            project: None,
            anchors: Vec::new(),
            source_key: None,
            aliases: vec!["alias".into()],
        };
        let id = gate::write(&store, &new, Approval::Explicit).unwrap().id();
        let gone = gate::write(
            &store,
            &NewMemory {
                title: "Old".into(),
                ..new.clone()
            },
            Approval::Explicit,
        )
        .unwrap()
        .id();
        store.retire(gone, Some("obsolete")).unwrap();
        store
            .log_injection("s", "SessionStart", &[(id, 5)])
            .unwrap();

        let html = page(&store).unwrap();
        assert_eq!(
            html.matches("</script>").count(),
            2,
            "only the page's own two"
        );
        assert!(!html.contains("<!-- x"));
        let start = html.find(r#"type="application/json">"#).unwrap() + 24;
        let end = html[start..].find("</script>").unwrap() + start;
        // What the page's JSON.parse sees.
        let json: Value = serde_json::from_str(&html[start..end]).unwrap();
        let ms = json["memories"].as_array().unwrap();
        assert_eq!(ms.len(), 2, "retired ones too");
        let m = ms.iter().find(|m| m["id"] == id).unwrap();
        assert_eq!(m["title"], "Never </script><script>alert(1)</script> here");
        assert_eq!(m["body"], "<!-- x --> body");
        assert_eq!(m["injected"], 1);
        assert_eq!(day("2026-12-17T23:30:12.000Z"), "2026-12-17");
    }
}
