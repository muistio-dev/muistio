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

/// The page's style sheet. Colours are Muistio's: cobalt, highlighter
/// yellow, ink and paper; one colour per kind of memory.
pub const STYLE: &str = r##":root {
  --paper:#f4f3ee; --card:#ffffff; --ink:#0b0d1a; --fg:#14172b; --muted:#5f6480; --faint:#8a8fa8;
  --line:#e3e2dc; --line2:#d6d5cd; --cobalt:#2233e6; --cobalt-soft:#e8ebff; --hl:#ffe14d; --hl-soft:#fff6c2;
  --rule:#2233e6; --decision:#7a3cf0; --fact:#0e8a74; --event:#b8641a;
  --ok:#14915b; --warn:#b45309; --warn-soft:#fff1dc; --bad:#c62f3b;
  --bar:#0b0d1a; --bar-fg:#ffffff; --bar-muted:#a9adbf; --shadow:0 1px 2px rgba(11,13,26,.06), 0 1px 1px rgba(11,13,26,.04);
}
@media (prefers-color-scheme: dark) { :root {
  --paper:#0b0d1a; --card:#12152a; --fg:#e8ebff; --muted:#a9adbf; --faint:#7d83a3; --line:#22263a; --line2:#2d3250;
  --cobalt:#7d8cff; --cobalt-soft:#1a2050; --hl-soft:#3b3a2a; --rule:#7d8cff; --decision:#b38cff; --fact:#3fcfb0; --event:#f0a35e;
  --ok:#3ccf8e; --warn:#f0a35e; --warn-soft:#3a2a14; --bad:#ff6b76; --bar:#060714; --shadow:none;
} }
* { box-sizing:border-box; }
html { -webkit-text-size-adjust:100%; }
body { margin:0; font:14px/1.5 "Segoe UI Variable Text", "Segoe UI", system-ui, -apple-system, "Helvetica Neue", sans-serif; background:var(--paper); color:var(--fg); }
.mono, .id, .when, code, pre { font-family:ui-monospace, "Cascadia Mono", "SF Mono", Consolas, monospace; }
.bar { background:var(--bar); color:var(--bar-fg); }
.bar-in { max-width:1180px; margin:0 auto; padding:10px 20px; display:flex; align-items:center; gap:12px; }
.brand { display:flex; align-items:center; gap:10px; font-weight:650; font-size:16px; letter-spacing:.01em; }
.brand svg { display:block; }
.brand small { color:var(--bar-muted); font-weight:400; font-size:13px; }
.conn { margin-left:auto; display:inline-flex; align-items:center; gap:7px; font-size:12.5px; color:var(--bar-muted); border:1px solid #2a2e48; border-radius:999px; padding:3px 10px 3px 8px; }
.conn i { width:8px; height:8px; border-radius:50%; background:var(--faint); }
.conn.on i { background:#3ccf8e; box-shadow:0 0 0 3px rgba(60,207,142,.18); }
.conn.off i { background:#ff6b76; }
.wrap { max-width:1180px; margin:0 auto; padding:0 20px; }
#notice:not(:empty) { margin:14px 0 0; padding:9px 12px; border-radius:8px; background:var(--warn-soft); color:var(--warn); font-size:13px; }
.stats { display:grid; grid-template-columns:repeat(5, minmax(0,1fr)); gap:10px; margin:18px 0 10px; }
.stat { background:var(--card); border:1px solid var(--line); border-radius:10px; padding:10px 14px; box-shadow:var(--shadow); text-align:left; font:inherit; color:inherit; cursor:pointer; }
.stats.four { grid-template-columns:repeat(4, minmax(0,1fr)); }
.stat:hover { border-color:var(--line2); }
.stat.sel { border-color:var(--cobalt); box-shadow:0 0 0 1px var(--cobalt); }
.stat b { display:block; font-size:22px; line-height:1.2; font-weight:650; font-variant-numeric:tabular-nums; }
.stat span { font-size:12.5px; color:var(--muted); }
.stat.attn { background:var(--hl-soft); border-color:#e8cf3a; }
.stat.plain { cursor:default; }
.mix { display:flex; height:6px; border-radius:99px; overflow:hidden; background:var(--line); margin:0 0 6px; }
.mix i { display:block; height:100%; }
.legend { display:flex; flex-wrap:wrap; gap:4px 16px; font-size:12px; color:var(--muted); margin-bottom:16px; }
.dot { display:inline-block; width:8px; height:8px; border-radius:50%; margin-right:6px; vertical-align:1px; }
.k-rule { --k:var(--rule); } .k-decision { --k:var(--decision); } .k-fact { --k:var(--fact); } .k-event { --k:var(--event); }
.dot, .mix i { background:var(--k, var(--faint)); }
.tools { position:sticky; top:0; z-index:2; background:var(--paper); padding:10px 0; border-bottom:1px solid var(--line); display:flex; flex-wrap:wrap; gap:10px; align-items:center; }
.search { position:relative; flex:1 1 280px; min-width:0; }
.search svg { position:absolute; left:10px; top:50%; transform:translateY(-50%); color:var(--faint); pointer-events:none; }
input, select { font:inherit; color:inherit; background:var(--card); border:1px solid var(--line2); border-radius:8px; padding:7px 10px; }
input[type=search] { width:100%; padding-left:32px; }
input:focus, select:focus, button:focus-visible { outline:2px solid var(--cobalt); outline-offset:1px; }
.pills { display:flex; flex-wrap:wrap; gap:6px; }
.pill { font:inherit; font-size:13px; color:var(--fg); background:var(--card); border:1px solid var(--line2); border-radius:999px; padding:4px 11px; cursor:pointer; display:inline-flex; align-items:center; }
.pill em { font-style:normal; color:var(--faint); margin-left:6px; font-variant-numeric:tabular-nums; }
.pill.sel { background:var(--ink); color:#fff; border-color:var(--ink); }
.pill.sel em { color:#a9adbf; }
@media (prefers-color-scheme: dark) { .pill.sel { background:var(--cobalt); border-color:var(--cobalt); color:#0b0d1a; } .pill.sel em { color:#1a2050; } }
.count { color:var(--muted); font-size:12.5px; margin:12px 0 8px; }
#list { background:var(--card); border:1px solid var(--line); border-radius:12px; overflow:hidden; box-shadow:var(--shadow); }
details { border-top:1px solid var(--line); position:relative; }
details:first-child { border-top:0; }
details::before { content:""; position:absolute; left:0; top:0; bottom:0; width:3px; background:var(--k, var(--faint)); opacity:.85; }
summary { cursor:pointer; display:flex; gap:10px; align-items:center; list-style:none; padding:9px 14px 9px 16px; }
summary::-webkit-details-marker { display:none; }
summary:hover { background:var(--paper); }
details[open] > summary { background:var(--cobalt-soft); }
.id { color:var(--faint); font-size:12px; min-width:3.2em; font-variant-numeric:tabular-nums; }
.kind { font-size:11.5px; font-weight:600; color:var(--k); background:color-mix(in srgb, var(--k) 12%, transparent); border-radius:5px; padding:1px 7px; text-transform:capitalize; white-space:nowrap; }
.flag { font-size:11px; font-weight:650; letter-spacing:.04em; color:var(--warn); background:var(--warn-soft); border-radius:5px; padding:1px 6px; }
.t { flex:1; min-width:0; overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }
.retired .t { color:var(--faint); text-decoration:line-through; text-decoration-color:var(--line2); }
.proj { font-size:12px; color:var(--muted); white-space:nowrap; max-width:160px; overflow:hidden; text-overflow:ellipsis; }
.uses { font-size:12px; color:var(--muted); white-space:nowrap; font-variant-numeric:tabular-nums; }
.uses b { color:var(--fg); font-weight:600; }
.detail { padding:4px 16px 16px 16px; border-top:1px dashed var(--line); background:var(--card); }
.facts { display:grid; grid-template-columns:repeat(auto-fill, minmax(170px, 1fr)); gap:8px 18px; margin:12px 0; font-size:12.5px; }
.facts > div { min-width:0; }
.facts dt { color:var(--faint); font-size:11.5px; text-transform:uppercase; letter-spacing:.05em; }
.facts dd { margin:0; overflow-wrap:anywhere; }
.chips { display:flex; flex-wrap:wrap; gap:6px; margin:8px 0; }
.chip { font-size:12px; background:var(--paper); border:1px solid var(--line); border-radius:6px; padding:1px 8px; color:var(--muted); overflow-wrap:anywhere; }
.chip.ok { color:var(--ok); } .chip.changed { color:var(--warn); background:var(--warn-soft); } .chip.missing { color:var(--bad); }
.label { font-size:11.5px; color:var(--faint); text-transform:uppercase; letter-spacing:.05em; margin-top:10px; }
pre { white-space:pre-wrap; word-break:break-word; margin:8px 0; max-height:60vh; overflow:auto; background:var(--paper); border:1px solid var(--line); border-radius:8px; padding:10px 12px; font-size:12.5px; line-height:1.55; }
.reason { font-size:12.5px; color:var(--warn); margin-top:10px; }
.actions { display:flex; gap:8px; margin-top:12px; }
button { font:inherit; font-size:13px; color:var(--fg); background:var(--card); border:1px solid var(--line2); border-radius:8px; padding:5px 12px; cursor:pointer; }
button:hover { border-color:var(--faint); }
button.go { background:var(--bad); border-color:var(--bad); color:#fff; }
button.ok { background:var(--cobalt); border-color:var(--cobalt); color:#fff; }
button.ok.go { background:var(--ok); border-color:var(--ok); }
button:disabled { opacity:.5; cursor:wait; }
h2 { font-size:15px; font-weight:650; margin:32px 0 10px; display:flex; align-items:center; gap:8px; }
h2 small { font-weight:400; color:var(--muted); font-size:12.5px; }
#pending { margin-top:18px; background:var(--card); border:1px solid #e8cf3a; border-radius:12px; padding:2px 16px 8px; box-shadow:inset 4px 0 0 var(--hl), var(--shadow); }
#pending h2 { margin:12px 0 4px; }
.suggestion { border-top:1px solid var(--line); padding:10px 0; }
pre.clamp { max-height:7.2em; overflow:hidden; mask-image:linear-gradient(to bottom, #000 60%, transparent); -webkit-mask-image:linear-gradient(to bottom, #000 60%, transparent); }
button.link { background:none; border-color:transparent; color:var(--cobalt); padding-left:4px; padding-right:4px; }
.suggestion:first-child { border-top:0; }
.suggestion .head { display:flex; gap:10px; align-items:center; }
.meta { color:var(--muted); font-size:12.5px; margin:4px 0; }
.timeline { background:var(--card); border:1px solid var(--line); border-radius:12px; padding:6px 16px; box-shadow:var(--shadow); }
.session { display:grid; grid-template-columns:120px 1fr; gap:4px 14px; padding:9px 0; border-top:1px solid var(--line); }
.session:first-child { border-top:0; }
.when { color:var(--muted); font-size:12px; font-variant-numeric:tabular-nums; padding-top:2px; }
.files { display:flex; flex-wrap:wrap; gap:4px; }
.files .chip { font-family:ui-monospace, "Cascadia Mono", Consolas, monospace; font-size:11.5px; }
.commits { grid-column:2; font-size:12px; color:var(--muted); }
.commits code { color:var(--cobalt); font-size:11.5px; margin-right:6px; }
.empty { color:var(--muted); padding:18px 0; text-align:center; font-size:13px; }
footer { color:var(--faint); font-size:12px; padding:28px 0 40px; display:flex; gap:8px; align-items:center; }
footer i { width:6px; height:6px; border-radius:50%; background:var(--ok); display:inline-block; }
@media (max-width:760px) {
  .stats, .stats.four { grid-template-columns:repeat(2, minmax(0,1fr)); gap:8px; margin-top:12px; }
  .stats:not(.four) .stat:last-child { grid-column:span 2; }
  .stat { padding:8px 12px; }
  .stat b { font-size:18px; }
  .bar-in, .wrap { padding-left:14px; padding-right:14px; }
  .brand small { display:none; }
  .proj, .uses { display:none; }
  .session { grid-template-columns:1fr; }
  .commits { grid-column:1; }
  .tools { gap:8px; }
}
"##;

/// The page's script, for both pages.
pub const SCRIPT: &str = r##"// One script for both pages: the file `muistio view` writes (data embedded,
// read only) and the panel `muistio serve` runs (data fetched with the
// launch token from the URL fragment, live, with actions). All text goes in
// through textContent: notes and suggestions are written by a model.
const live = document.body.dataset.live === '1';
const token = live ? new URLSearchParams(location.hash.slice(1)).get('t') : null;
const KINDS = ['rule', 'decision', 'fact', 'event'];
let D = { memories: [], sessions: [], suggestions: [] };
let version = null;
let kindSel = '', statusSel = 'live';
const $ = id => document.getElementById(id);
const el = (tag, cls, text) => { const e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; };
const fold = s => (s || '').toLowerCase().normalize('NFD').replace(/[\u0300-\u036f]/g, '').replace(/ı/g, 'i');
const setStatus = text => { $('notice').textContent = text; };
const setConn = (cls, text) => { const c = $('conn'); c.className = 'conn ' + cls; c.lastChild.textContent = text; };
// A project is stored as a path: show its last part, the whole on hover.
const shortProject = p => p ? p.replace(/[\\/]+$/, '').split(/[\\/]/).pop() : 'global';
const plural = (n, one, many) => n + ' ' + (n === 1 ? one : many);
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
function twoStep(label, sure, run, cls) {
  const b = el('button', cls || null, label);
  b.type = 'button';
  b.addEventListener('click', async () => {
    if (b.dataset.armed !== '1') { b.dataset.armed = '1'; b.textContent = sure; b.classList.add('go'); return; }
    b.disabled = true;
    try { await run(); await refresh(); } catch (e) { setStatus(String(e.message || e)); b.disabled = false; }
  });
  return b;
}
const statusOk = m => statusSel === 'all' || (statusSel === 'live' ? m.status !== 'retired' : m.status === statusSel);
function renderOverview() {
  const ms = D.memories, n = s => ms.filter(m => m.status === s).length;
  const shown = ms.reduce((a, m) => a + (m.injected || 0), 0);
  const tiles = [
    ['live', ms.length - n('retired'), 'active memories', ''],
    ['suspect', n('suspect'), 'suspect: source changed', n('suspect') ? 'attn' : ''],
    ['pending', (D.suggestions || []).length, 'waiting for approval', (D.suggestions || []).length ? 'attn' : ''],
    ['retired', n('retired'), 'retired', ''],
    ['', shown, 'times shown to the agent', 'plain'],
  ].filter(t => live || t[0] !== 'pending');
  $('stats').classList.toggle('four', !live);
  const box = $('stats'); box.replaceChildren();
  for (const [key, value, label, cls] of tiles) {
    const t = el(key ? 'button' : 'div', 'stat ' + cls + (key && key === statusSel ? ' sel' : ''));
    if (key) t.type = 'button';
    t.append(el('b', null, value.toLocaleString()), el('span', null, label));
    if (key === 'pending') t.addEventListener('click', () => $('pending').scrollIntoView({ behavior: 'smooth' }));
    else if (key) t.addEventListener('click', () => { statusSel = key; render(); });
    box.append(t);
  }
  const active = ms.filter(m => m.status !== 'retired'), mix = $('mix'), legend = $('legend');
  mix.replaceChildren(); legend.replaceChildren();
  for (const k of KINDS) {
    const c = active.filter(m => m.kind === k).length;
    if (!c) continue;
    const i = el('i', 'k-' + k); i.style.width = (100 * c / active.length) + '%'; i.title = c + ' ' + k;
    mix.append(i);
    const l = el('span'); l.append(el('span', 'dot k-' + k), plural(c, k, k + 's')); legend.append(l);
  }
}
function renderPills() {
  const box = $('kind'); box.replaceChildren();
  const base = D.memories.filter(statusOk);
  for (const k of [''].concat(KINDS)) {
    const p = el('button', 'pill' + (k === kindSel ? ' sel' : ''));
    p.type = 'button';
    if (k) p.append(el('span', 'dot k-' + k));
    p.append(k ? k[0].toUpperCase() + k.slice(1) + 's' : 'All', el('em', null, String(k ? base.filter(m => m.kind === k).length : base.length)));
    p.addEventListener('click', () => { kindSel = k; render(); });
    box.append(p);
  }
  const st = $('status'); if (st.value !== statusSel) st.value = statusSel;
}
function fact(dl, name, value) { if (!value) return; const f = el('div'); f.append(el('dt', null, name), el('dd', null, value)); dl.append(f); }
function render() {
  renderOverview(); renderPills();
  const words = fold($('q').value).split(/\s+/).filter(Boolean);
  const sort = $('sort').value;
  let shown = D.memories.filter(m => (!kindSel || m.kind === kindSel) && statusOk(m) && words.every(w => m._text.includes(w)));
  // While searching, memories whose title or aliases hold more of the
  // words come first; then the chosen order.
  const inTitle = m => words.filter(w => m._title.includes(w)).length;
  const order = sort === 'id' ? (a, b) => b.id - a.id : (a, b) => b[sort] - a[sort] || b.id - a.id;
  shown = shown.slice().sort((a, b) => (words.length ? inTitle(b) - inTitle(a) : 0) || order(a, b));
  $('count').textContent = 'Showing ' + shown.length.toLocaleString() + ' of ' + plural(D.memories.length, 'memory', 'memories');
  const list = $('list'); list.replaceChildren();
  if (!shown.length) list.append(el('div', 'empty', D.memories.length ? 'Nothing matches. Clear the search or pick another filter.' : 'No memories yet. Run muistio remember, or import your notes.'));
  for (const m of shown.slice(0, 500)) {
    const d = el('details', m.status + ' k-' + m.kind);
    const s = el('summary');
    s.append(el('span', 'id', '#' + m.id), el('span', 'kind', m.kind));
    if (m.status === 'suspect') s.append(el('span', 'flag', 'SUSPECT'));
    s.append(el('span', 't', m.title));
    const pj = el('span', 'proj', shortProject(m.project)); pj.title = m.project || 'every project'; s.append(pj);
    const u = el('span', 'uses');
    if (m.injected) { u.append(el('b', null, String(m.injected)), '× shown'); if (m.used) u.append(', ', el('b', null, String(m.used)), ' used'); }
    s.append(u);
    d.append(s);
    d.addEventListener('toggle', () => {
      if (!d.open || d.dataset.filled) return; d.dataset.filled = 1;
      const box = el('div', 'detail');
      const dl = el('dl', 'facts');
      fact(dl, 'Project', m.project || 'Global, every project');
      fact(dl, 'Written', m.created); fact(dl, 'Updated', m.updated); fact(dl, 'Last shown', m.last_injected);
      fact(dl, 'Shown / used', m.injected ? m.injected + ' / ' + (m.used || 0) : '');
      fact(dl, 'Source', m.source);
      box.append(dl);
      if (m.reason) box.append(el('div', 'reason', m.status[0].toUpperCase() + m.status.slice(1) + ': ' + m.reason));
      if (m.body && m.body.trim() !== m.title.trim()) box.append(el('pre', null, m.body));
      if (m.anchors && m.anchors.length) {
        box.append(el('div', 'label', 'Anchors'));
        const c = el('div', 'chips'); for (const a of m.anchors) { const ch = el('span', 'chip ' + a.state, a.target + ' · ' + a.state); c.append(ch); } box.append(c);
      }
      if (m.aliases && m.aliases.length) {
        box.append(el('div', 'label', 'Also known as'));
        const c = el('div', 'chips'); for (const a of m.aliases) c.append(el('span', 'chip', a)); box.append(c);
      }
      if (live && m.status !== 'retired') {
        const row = el('div', 'actions');
        row.append(twoStep('Retire', 'Retire #' + m.id + '?', () => api('/api/retire', { id: m.id })));
        box.append(row);
      }
      d.append(box);
    });
    list.append(d);
  }
  if (shown.length > 500) list.append(el('div', 'empty', (shown.length - 500).toLocaleString() + ' more: narrow the search'));
}
function renderSessions() {
  const ss = $('sessions'); ss.replaceChildren();
  $('sessions-count').textContent = D.sessions.length ? plural(D.sessions.length, 'session', 'sessions') + ' with edits' : '';
  if (!D.sessions.length) ss.append(el('div', 'empty', 'No sessions with edits in the last 30 days.'));
  for (const w of D.sessions) {
    const r = el('div', 'session');
    r.append(el('div', 'when', w.when + ' UTC'));
    const f = el('div', 'files');
    for (const p of w.files.slice(0, 12)) { const c = el('span', 'chip', p.split(/[\\/]/).pop()); c.title = p; f.append(c); }
    if (w.files.length > 12) f.append(el('span', 'chip', '+' + (w.files.length - 12)));
    r.append(f);
    if (w.commits.length) {
      const c = el('div', 'commits');
      w.commits.slice(0, 8).forEach((line, i) => { const sp = line.indexOf(' '); if (i) c.append(el('br')); c.append(el('code', null, line.slice(0, sp)), line.slice(sp + 1)); });
      if (w.commits.length > 8) c.append(el('br'), '+' + (w.commits.length - 8) + ' more commits');
      r.append(c);
    }
    ss.append(r);
  }
}
function renderSuggestions() {
  const list = $('suggestions'); list.replaceChildren();
  const pending = D.suggestions || [];
  $('pending').hidden = !live || !pending.length;
  $('pending-count').textContent = plural(pending.length, 'suggestion', 'suggestions') + '; nothing is kept until you approve it';
  for (const s of pending) {
    const r = el('div', 'suggestion k-' + s.kind);
    const head = el('div', 'head');
    head.append(el('span', 'id', 's' + s.id), el('span', 'kind', s.kind), el('span', 't', s.title));
    r.append(head, el('div', 'meta', (s.project ? shortProject(s.project) : 'global') + ' · suggested ' + s.created));
    const row = el('div', 'actions');
    if (s.body && s.body.trim() !== s.title.trim()) {
      const pre = el('pre', s.body.length > 360 ? 'clamp' : null, s.body);
      r.append(pre);
      // A long suggestion shows its first lines; the rest on request.
      if (s.body.length > 360) {
        const more = el('button', 'link', 'Show all');
        more.type = 'button';
        more.addEventListener('click', () => { const open = pre.classList.toggle('clamp'); more.textContent = open ? 'Show all' : 'Show less'; });
        row.append(more);
      }
    }
    row.prepend(
      twoStep('Approve', 'Approve as a ' + s.kind + '?', () => api('/api/approve', { id: s.id }), 'ok'),
      twoStep('Reject', 'Reject for good?', () => api('/api/reject', { id: s.id })));
    r.append(row);
    list.append(r);
  }
}
function show() { prepare(); render(); renderSessions(); renderSuggestions(); }
async function refresh() { const d = await api('/api/data'); version = d.version; D = d; show(); setStatus(''); setConn('on', 'Live'); }
async function poll() {
  try { const v = await api('/api/version'); if (v.version !== version) await refresh(); else { setStatus(''); setConn('on', 'Live'); } }
  catch (e) { setConn('off', 'Not connected'); setStatus('Not connected: the panel was stopped, or this is an old link. (' + (e.message || e) + ')'); }
}
$('q').addEventListener('input', render);
$('sort').addEventListener('input', render);
$('status').addEventListener('input', () => { statusSel = $('status').value; render(); });
document.addEventListener('keydown', e => { if (e.key === '/' && document.activeElement !== $('q')) { e.preventDefault(); $('q').focus(); } });
if (!live) { D = JSON.parse($('data').textContent); setConn('', 'Snapshot'); show(); }
else if (!token) { setConn('off', 'No access token'); setStatus('Open the link that muistio serve printed: it carries the access token.'); }
else { refresh().catch(e => setStatus(String(e.message || e))); setInterval(poll, 2000); }
"##;

const SKELETON: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>Muistio</title>
__STYLE__
</head>
<body data-live="__LIVE__">
<header class="bar"><div class="bar-in">
  <div class="brand">
    <svg width="26" height="26" viewBox="0 0 24 24" aria-hidden="true"><rect x="2.5" y="3" width="17" height="18" rx="3.5" fill="#2233e6"/><path d="M6 9h10M6 13h10M6 17h6" stroke="#ffffff" stroke-width="2" stroke-linecap="round"/><rect x="5" y="11.5" width="12" height="3" rx="1" fill="#ffe14d" opacity=".9"/><circle cx="20" cy="19" r="3" fill="#ffe14d"/></svg>
    <span>Muistio</span><small>memories you chose to keep</small>
  </div>
  <span class="conn" id="conn"><i></i><span>Connecting</span></span>
</div></header>
<div class="wrap">
  <div id="notice" role="status"></div>
  <section class="stats" id="stats" aria-label="Overview"></section>
  <div class="mix" id="mix" aria-hidden="true"></div>
  <div class="legend" id="legend"></div>
  <section id="pending" hidden>
    <h2>Suggestions waiting for approval <small id="pending-count"></small></h2>
    <div id="suggestions"></div>
  </section>
  <div class="tools">
    <label class="search"><svg width="15" height="15" viewBox="0 0 16 16" aria-hidden="true"><circle cx="7" cy="7" r="5" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M11 11l3.5 3.5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/></svg>
      <input type="search" id="q" placeholder="Search titles, notes, aliases, #id   ( / )" aria-label="Search" autofocus></label>
    <div class="pills" id="kind" role="group" aria-label="Kind"></div>
    <select id="status" aria-label="Status"><option value="live">Active + suspect</option><option value="suspect">Suspect</option><option value="retired">Retired</option><option value="all">All</option></select>
    <select id="sort" aria-label="Order"><option value="id">Newest first</option><option value="injected">Most shown</option><option value="used">Most used</option></select>
  </div>
  <div class="count" id="count"></div>
  <div id="list"></div>
  <h2>Work log <small id="sessions-count"></small></h2>
  <div class="timeline" id="sessions"></div>
  <footer><i></i>Local only: this page reads your store on this computer and sends nothing anywhere.</footer>
</div>
<script id="data" type="application/json">__DATA__</script>
__SCRIPT__
</body>
</html>
"##;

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
