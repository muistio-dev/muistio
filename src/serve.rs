//! `muistio serve`: the store as a live page in the browser, on this
//! machine only.
//!
//! The same page as `muistio view`, fed by a small HTTP server instead of
//! embedded data: it refreshes when a hook or another command changes the
//! store, and it can approve or reject lesson suggestions and retire
//! memories, through the same functions as the command line.
//!
//! Who can use it:
//!
//! * It listens on `127.0.0.1` only.
//! * It has a random access token (from the operating system's random
//!   source), made at the first launch and kept in `<store>.token`,
//!   readable by its owner only, so the address stays the same from launch
//!   to launch and can be bookmarked (`--new-token` makes a new one). The
//!   page's address carries the token in the URL fragment, which browsers
//!   never send to a server. The page sends it
//!   back in an `X-Muistio-Token` header on every `/api/` call, reads
//!   included. Another web page cannot add that header to a request here
//!   without a CORS preflight, which this server never answers, and it
//!   cannot know the token.
//! * A request whose `Host` is not this server's own address is refused:
//!   that stops DNS rebinding, where a foreign site's name is pointed at
//!   127.0.0.1 so its page counts as same-origin.
//! * Changes are POST only, and a request that names a foreign `Origin` is
//!   refused.
//! * The page's content security policy allows only its own script and
//!   style files; notes and suggestions are written by a model, so the page
//!   puts their text in as text, never as markup.
//!
//! It serves one request at a time and closes every connection: it is a
//! page for one person on one machine, not a web server.
//!
//! While it runs, its address (token included) is kept in
//! `<store>.serve`, readable by its owner only, so the session-start hook
//! can show the link to the user ([`live_url`]). The hook puts it in the
//! message shown to the user, never in the model's context. The file is
//! removed when the panel stops; one left by a killed panel is removed by
//! the next session start that finds nothing answering at its address.
//!
//! It listens on [`DEFAULT_PORT`] unless told otherwise, so the address is
//! the same every time. A new Claude Code session starts it in the
//! background when none runs ([`autostart`]); `muistio serve --stop`
//! stops it. A panel whose store a newer muistio has upgraded stops by
//! itself, so the next session start runs the new program.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::gate::{self, ApproveEdits};
use crate::model::SuggestionStatus;
use crate::redact::scrub;
use crate::store::Store;

/// Longest request line or header line, and most header lines.
const MAX_LINE: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
/// Largest request body: the actions send `{"id": n}`.
const MAX_BODY: usize = 16 * 1024;
/// How long a connection may take to send its request.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                   connect-src 'self'; img-src 'self'; base-uri 'none'; \
                   form-action 'none'; frame-ancestors 'none'";

/// The panel's port unless `--port` says otherwise: one address to
/// bookmark, as claude-mem's viewer has.
pub const DEFAULT_PORT: u16 = 37780;

/// A fresh access token: 32 random bytes as hex.
pub fn new_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no random source: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Where a running panel keeps its address: `<store>.serve`.
pub fn state_path(db_path: &Path) -> std::path::PathBuf {
    let mut p = db_path.as_os_str().to_os_string();
    p.push(".serve");
    std::path::PathBuf::from(p)
}

/// Where the panel keeps its access token between launches:
/// `<store>.token`.
pub fn token_path(db_path: &Path) -> std::path::PathBuf {
    let mut p = db_path.as_os_str().to_os_string();
    p.push(".token");
    std::path::PathBuf::from(p)
}

fn valid_token(t: &str) -> bool {
    t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Write `text` to `path`, readable and writable by the owner only.
fn write_private(path: &Path, text: &str) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut f = options
        .open(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

/// The store's panel token: the kept one, or a new one that is then kept.
/// `renew` replaces the kept one, which ends every link given out before.
pub fn panel_token(db_path: &Path, renew: bool) -> Result<String> {
    let path = token_path(db_path);
    if !renew
        && let Ok(text) = std::fs::read_to_string(&path)
        && valid_token(text.trim())
    {
        return Ok(text.trim().to_string());
    }
    let token = new_token()?;
    write_private(&path, &token)?;
    Ok(token)
}

/// Removes the panel's address file when the panel stops.
pub struct Published(std::path::PathBuf);

impl Drop for Published {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// How long the session-start hook waits for a panel to answer.
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// The address of the panel running for `db_path`, when one answers with
/// the token it published; `None` otherwise. A file whose panel does not
/// answer at all is removed (the panel was killed), so a stale file costs
/// one session start at most.
pub fn live_url(db_path: &Path) -> Option<String> {
    probe(db_path, PROBE_TIMEOUT)
}

/// `live_url`, waiting up to `timeout` for the panel to answer. Tests wait
/// longer than a session start may, so a loaded machine does not fail them.
fn probe(db_path: &Path, timeout: Duration) -> Option<String> {
    let path = state_path(db_path);
    let text = std::fs::read_to_string(&path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let port = u16::try_from(v["port"].as_u64()?).ok()?;
    let token = v["token"].as_str()?;
    if !valid_token(token) {
        return None;
    }
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
        let _ = std::fs::remove_file(&path);
        return None;
    };
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    let request = format!(
        "GET /api/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         X-Muistio-Token: {token}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut status = String::new();
    BufReader::new(stream).read_line(&mut status).ok()?;
    status
        .starts_with("HTTP/1.1 200")
        .then(|| format!("http://127.0.0.1:{port}/#t={token}"))
}

/// Ask the panel running for `db_path` to stop. `Ok(false)`: none runs.
pub fn stop(db_path: &Path) -> Result<bool> {
    let Some(url) = live_url(db_path) else {
        return Ok(false);
    };
    let (port, token) = parse_url(&url).context("unreadable panel address")?;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let request = format!(
        "POST /api/stop HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         X-Muistio-Token: {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    let mut status = String::new();
    BufReader::new(stream).read_line(&mut status)?;
    anyhow::ensure!(
        status.starts_with("HTTP/1.1 200"),
        "the panel refused to stop: {}",
        status.trim()
    );
    Ok(true)
}

/// Port and token of an address [`Panel::url`] made.
fn parse_url(url: &str) -> Option<(u16, String)> {
    let rest = url.strip_prefix("http://127.0.0.1:")?;
    let (port, token) = rest.split_once("/#t=")?;
    Some((port.parse().ok()?, token.to_string()))
}

/// Whether the session-start hook starts a panel for `db_path` when none
/// runs. `MUISTIO_PANEL=0` (or `off`) never, `=1` (or `on`) always; unset,
/// only for the default store (`~/.muistio/muistio.db`), so a test or a
/// store given with `--db` or `$MUISTIO_DB` never starts one by itself.
pub fn autostart_wanted(db_path: &Path) -> bool {
    let default = std::env::home_dir().map(|h| h.join(".muistio").join("muistio.db"));
    autostart_decision(
        std::env::var("MUISTIO_PANEL").ok().as_deref(),
        db_path,
        default.as_deref(),
    )
}

fn autostart_decision(setting: Option<&str>, db_path: &Path, default: Option<&Path>) -> bool {
    match setting.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "off" | "false" | "no") => false,
        Some("1" | "on" | "true" | "yes") => true,
        _ => default.is_some_and(|d| d == db_path),
    }
}

/// How long the session-start hook waits for a panel it started to answer.
const AUTOSTART_WAIT: Duration = Duration::from_millis(1500);

/// Start `muistio serve` for `db_path` in the background, detached from
/// the hook (no console, no inherited handles, so the agent does not wait
/// on it), and return its address once it answers. `None` when it did not
/// answer in time (the port may be taken; see the log).
pub fn autostart(db_path: &Path) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--db").arg(db_path).arg("serve");
    // Tests run their own panel on a port of their own.
    if let Some(port) = std::env::var("MUISTIO_PANEL_PORT")
        .ok()
        .and_then(|p| p.trim().parse::<u16>().ok())
    {
        cmd.arg("--port").arg(port.to_string());
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Err(e) = detach::spawn(&mut cmd) {
        crate::paths::log_line(&format!("panel autostart: {e:#}"));
        return None;
    }
    let until = std::time::Instant::now() + AUTOSTART_WAIT;
    while std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
        if let Some(url) = live_url(db_path) {
            return Some(url);
        }
    }
    crate::paths::log_line("panel autostart: no answer in time");
    None
}

/// Starting a process that outlives the hook that starts it.
mod detach {
    use std::process::Command;

    #[cfg(windows)]
    pub fn spawn(cmd: &mut Command) -> std::io::Result<()> {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        // The child gets NUL for its standard handles, but Windows also
        // hands it every inheritable handle of this process, among them the
        // pipes the agent reads the hook's answer from: the agent would
        // then wait for the panel to exit. Mark them not inheritable first.
        std_handles_not_inheritable();
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
        match cmd.spawn() {
            Ok(_) => Ok(()),
            // A job that does not allow breaking away: stay in it.
            Err(_) => {
                cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
                cmd.spawn().map(drop)
            }
        }
    }

    #[cfg(windows)]
    fn std_handles_not_inheritable() {
        type Handle = *mut core::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(which: u32) -> Handle;
            fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
        }
        const HANDLE_FLAG_INHERIT: u32 = 1;
        // STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE.
        for which in [-10i32, -11, -12] {
            // SAFETY: plain Win32 calls on this process's own standard
            // handles; an invalid or missing handle makes them fail, which
            // is ignored.
            unsafe {
                let h = GetStdHandle(which as u32);
                if !h.is_null() && h as isize != -1 {
                    SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    }

    #[cfg(unix)]
    pub fn spawn(cmd: &mut Command) -> std::io::Result<()> {
        use std::os::unix::process::CommandExt;
        // Its own process group: Ctrl+C in the agent's terminal does not
        // reach it. Rust opens its own descriptors close-on-exec, and the
        // three standard ones are /dev/null here.
        cmd.process_group(0);
        cmd.spawn().map(drop)
    }

    #[cfg(not(any(windows, unix)))]
    pub fn spawn(cmd: &mut Command) -> std::io::Result<()> {
        cmd.spawn().map(drop)
    }
}

/// Whether two strings are equal, taking the same time wherever they differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// The panel: a listener, its token and the store it shows.
pub struct Panel {
    listener: TcpListener,
    port: u16,
    token: String,
    store: Store,
    /// Bumped by the panel's own changes: `PRAGMA data_version` moves only
    /// for other connections' commits.
    own_changes: u64,
    /// Set by `POST /api/stop`: the panel exits after answering.
    stopping: bool,
}

impl Panel {
    /// Bind `127.0.0.1:port` (0: any free port) and open the store, with
    /// the store's kept token ([`panel_token`]).
    pub fn bind(db_path: &Path, port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .with_context(|| format!("cannot listen on 127.0.0.1:{port}"))?;
        let port = listener.local_addr()?.port();
        Ok(Self {
            listener,
            port,
            token: panel_token(db_path, false)?,
            store: Store::open(db_path)?,
            own_changes: 0,
            stopping: false,
        })
    }

    /// The address to open, token included (in the fragment).
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/#t={}", self.port, self.token)
    }

    /// Write the panel's address to [`state_path`] (owner-only), for the
    /// session-start hook; the file goes when the returned guard drops.
    pub fn publish(&self, db_path: &Path) -> Result<Published> {
        let path = state_path(db_path);
        let state = json!({ "port": self.port, "token": self.token, "pid": std::process::id() });
        write_private(&path, &state.to_string())?;
        Ok(Published(path))
    }

    /// Serve until asked to stop (`POST /api/stop`), the process is
    /// stopped, or a newer muistio has upgraded the store: this program can
    /// no longer write to it, and the next session start runs the new one.
    /// A failed request is answered or dropped and the panel goes on.
    pub fn run(&mut self) -> Result<()> {
        loop {
            let (stream, _) = self.listener.accept()?;
            if let Err(e) = self.handle(stream) {
                crate::paths::log_line(&format!("serve: {e:#}"));
            }
            if self.stopping {
                return Ok(());
            }
            if self
                .store
                .schema_version()
                .is_ok_and(|v| v > crate::store::build_schema())
            {
                crate::paths::log_line("serve: a newer muistio upgraded the store; stopping");
                return Ok(());
            }
        }
    }

    fn handle(&mut self, mut stream: TcpStream) -> Result<()> {
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        stream.set_write_timeout(Some(READ_TIMEOUT))?;
        let response = match read_request(&stream) {
            Ok(req) => self.respond(&req),
            Err(e) => Response::text(400, &format!("bad request: {e}")),
        };
        stream.write_all(&response.bytes())?;
        stream.flush()?;
        Ok(())
    }

    /// The answer to one request: the access rules first, then the route.
    pub fn respond(&mut self, req: &Request) -> Response {
        let own = [
            format!("127.0.0.1:{}", self.port),
            format!("localhost:{}", self.port),
        ];
        let host = req.header("host").unwrap_or("");
        if !own.iter().any(|h| h.eq_ignore_ascii_case(host)) {
            return Response::text(403, "wrong Host");
        }
        if let Some(origin) = req.header("origin") {
            let ok = own
                .iter()
                .any(|h| origin.eq_ignore_ascii_case(&format!("http://{h}")));
            if !ok {
                return Response::text(403, "foreign Origin");
            }
        }
        let path = req.path.split(['?', '#']).next().unwrap_or("");
        match (req.method.as_str(), path) {
            ("GET", "/") => {
                Response::new(200, "text/html; charset=utf-8", crate::view::live_page())
            }
            ("GET", "/app.js") => Response::new(
                200,
                "text/javascript; charset=utf-8",
                crate::view::SCRIPT.to_string(),
            ),
            ("GET", "/app.css") => Response::new(
                200,
                "text/css; charset=utf-8",
                crate::view::STYLE.to_string(),
            ),
            (_, p) if p.starts_with("/api/") => {
                let token = req.header("x-muistio-token").unwrap_or("");
                if !same(token, &self.token) {
                    return Response::text(403, "missing or wrong token");
                }
                match self.api(&req.method, p, &req.body) {
                    Ok(Some(v)) => Response::json(200, &v),
                    Ok(None) => Response::text(404, "not found"),
                    Err(e) => Response::text(400, &format!("{e:#}")),
                }
            }
            _ => Response::text(404, "not found"),
        }
    }

    fn version(&self) -> Result<String> {
        let data: i64 = self
            .store
            .connection()
            .query_row("PRAGMA data_version", [], |r| r.get(0))?;
        Ok(format!("{data}.{}", self.own_changes))
    }

    fn api(&mut self, method: &str, path: &str, body: &[u8]) -> Result<Option<Value>> {
        if method == "GET" {
            return Ok(match path {
                "/api/version" => Some(json!({ "version": self.version()? })),
                "/api/data" => {
                    let mut data = crate::view::data(&self.store)?;
                    data["suggestions"] = pending(&self.store)?;
                    data["version"] = json!(self.version()?);
                    Some(data)
                }
                _ => None,
            });
        }
        if method != "POST" {
            return Ok(None);
        }
        if path == "/api/stop" {
            self.stopping = true;
            return Ok(Some(json!({ "stopping": true })));
        }
        let id = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| v["id"].as_i64())
            .context("expected a JSON body {\"id\": n}")?;
        let result = match path {
            "/api/approve" => {
                let memory = gate::approve(&self.store, id, ApproveEdits::default())?;
                json!({ "approved": id, "memory": memory })
            }
            "/api/reject" => {
                if !self.store.reject_suggestion(id)? {
                    bail!("no pending suggestion #{id}");
                }
                json!({ "rejected": id })
            }
            "/api/retire" => {
                if !self.store.retire(id, Some("retired in the panel"))? {
                    bail!("no active or suspect memory #{id}");
                }
                json!({ "retired": id })
            }
            _ => return Ok(None),
        };
        self.own_changes += 1;
        Ok(Some(result))
    }
}

/// Pending suggestions as the page shows them.
fn pending(store: &Store) -> Result<Value> {
    let list: Vec<Value> = store
        .suggestions(SuggestionStatus::Pending)?
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "kind": s.kind.as_str(),
                "title": scrub(&s.title).text,
                "body": scrub(&s.body).text,
                "project": s.project,
                "created": s.created_at.get(0..10).unwrap_or(&s.created_at),
            })
        })
        .collect();
    Ok(Value::Array(list))
}

/// One HTTP request, as far as the panel needs it.
#[derive(Debug, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// Lowercase names.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

fn read_line(r: &mut impl BufRead) -> Result<String> {
    let mut buf = Vec::new();
    let n = r.take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf)?;
    if n == 0 {
        bail!("connection closed");
    }
    if buf.len() > MAX_LINE {
        bail!("line too long");
    }
    let line = String::from_utf8(buf).context("not UTF-8")?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Read a request: request line, headers, and a body of `Content-Length`
/// bytes, each within its limit.
pub fn read_request(stream: impl Read) -> Result<Request> {
    let mut r = BufReader::new(stream);
    let line = read_line(&mut r)?;
    let mut parts = line.split(' ');
    let (Some(method), Some(path), Some(_)) = (parts.next(), parts.next(), parts.next()) else {
        bail!("not an HTTP request line");
    };
    let mut req = Request {
        method: method.to_string(),
        path: path.to_string(),
        ..Request::default()
    };
    loop {
        let line = read_line(&mut r)?;
        if line.is_empty() {
            break;
        }
        if req.headers.len() == MAX_HEADERS {
            bail!("too many headers");
        }
        let (name, value) = line.split_once(':').context("bad header line")?;
        req.headers
            .push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    let len: usize = match req.header("content-length") {
        Some(v) => v.parse().context("bad Content-Length")?,
        None => 0,
    };
    if len > MAX_BODY {
        bail!("body too large");
    }
    req.body = vec![0; len];
    r.read_exact(&mut req.body)?;
    Ok(req)
}

/// An answer, with the headers every answer carries.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

impl Response {
    fn new(status: u16, content_type: &'static str, body: String) -> Self {
        Self {
            status,
            content_type,
            body,
        }
    }

    fn text(status: u16, body: &str) -> Self {
        Self::new(status, "text/plain; charset=utf-8", body.to_string())
    }

    fn json(status: u16, v: &Value) -> Self {
        Self::new(status, "application/json", v.to_string())
    }

    pub fn bytes(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            400 => "Bad Request",
            403 => "Forbidden",
            _ => "Not Found",
        };
        let mut head = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
             Connection: close\r\nCache-Control: no-store\r\n\
             X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
             X-Frame-Options: DENY\r\n",
            self.status,
            self.content_type,
            self.body.len()
        );
        if self.content_type.starts_with("text/html") {
            head.push_str(&format!("Content-Security-Policy: {CSP}\r\n"));
        }
        head.push_str("\r\n");
        let mut out = head.into_bytes();
        out.extend_from_slice(self.body.as_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Kind;

    fn panel() -> (tempfile::TempDir, Panel) {
        let dir = tempfile::tempdir().unwrap();
        let p = Panel::bind(&dir.path().join("m.db"), 0).unwrap();
        (dir, p)
    }

    fn get(p: &Panel, path: &str, token: Option<&str>) -> Request {
        let mut headers = vec![("host".to_string(), format!("127.0.0.1:{}", p.port))];
        if let Some(t) = token {
            headers.push(("x-muistio-token".into(), t.into()));
        }
        Request {
            method: "GET".into(),
            path: path.into(),
            headers,
            body: Vec::new(),
        }
    }

    fn post(p: &Panel, path: &str, body: &str) -> Request {
        let mut r = get(p, path, Some(&p.token.clone()));
        r.method = "POST".into();
        r.body = body.as_bytes().to_vec();
        r
    }

    /// A probe's wait in tests: far above a session start's, for loaded CI.
    const PATIENT: Duration = Duration::from_secs(10);

    #[test]
    fn a_running_panel_is_found_and_a_dead_one_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        assert_eq!(probe(&db, PATIENT), None, "no panel");
        let mut panel = Panel::bind(&db, 0).unwrap();
        let url = panel.url();
        let guard = panel.publish(&db).unwrap();
        let listener = panel.listener.try_clone().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            panel.handle(stream).unwrap();
            panel
        });
        assert_eq!(probe(&db, PATIENT).as_deref(), Some(url.as_str()));
        let panel = server.join().unwrap();

        // Another token at the same address: not this panel.
        let wrong = json!({ "port": panel.port, "token": "0".repeat(64) });
        std::fs::write(state_path(&db), wrong.to_string()).unwrap();
        let listener = panel.listener.try_clone().unwrap();
        let mut panel = panel;
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            panel.handle(stream).unwrap();
        });
        assert_eq!(probe(&db, PATIENT), None);
        server.join().unwrap();
        assert!(state_path(&db).exists(), "it answered: the file stays");

        // Stopped (guard dropped) or killed (nothing listening): gone.
        drop(guard);
        assert!(!state_path(&db).exists());
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let dead = json!({ "port": port, "token": "a".repeat(64) });
        std::fs::write(state_path(&db), dead.to_string()).unwrap();
        assert_eq!(probe(&db, PATIENT), None);
        assert!(
            !state_path(&db).exists(),
            "a killed panel's file is removed"
        );
    }

    #[test]
    fn the_token_is_kept_between_launches_until_renewed() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        let first = Panel::bind(&db, 0).unwrap().token;
        assert!(valid_token(&first));
        assert_eq!(
            Panel::bind(&db, 0).unwrap().token,
            first,
            "same link next launch"
        );
        let renewed = panel_token(&db, true).unwrap();
        assert_ne!(renewed, first, "--new-token ends the old link");
        assert_eq!(Panel::bind(&db, 0).unwrap().token, renewed);
        // A damaged file is replaced, not served.
        std::fs::write(token_path(&db), "short").unwrap();
        assert!(valid_token(&Panel::bind(&db, 0).unwrap().token));
    }

    #[test]
    fn stop_is_a_tokened_post_and_ends_the_run() {
        let (_dir, mut p) = panel();
        let mut r = get(&p, "/api/stop", None);
        r.method = "POST".into();
        assert_eq!(p.respond(&r).status, 403, "no token, no stop");
        assert!(!p.stopping);
        assert_eq!(
            p.respond(&get(&p, "/api/stop", Some(&p.token.clone())))
                .status,
            404,
            "GET does not stop"
        );
        assert_eq!(p.respond(&post(&p, "/api/stop", "")).status, 200);
        assert!(p.stopping);
    }

    #[test]
    fn a_panel_is_stopped_by_its_store_and_its_file_goes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        assert!(!stop(&db).unwrap(), "none runs");
        let mut panel = Panel::bind(&db, 0).unwrap();
        let server = std::thread::spawn(move || {
            let _published = panel.publish(&db).unwrap();
            panel.run()
        });
        let db = dir.path().join("m.db");
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while live_url(&db).is_none() {
            assert!(std::time::Instant::now() < until, "panel never answered");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(stop(&db).unwrap());
        server.join().unwrap().unwrap();
        assert!(!state_path(&db).exists());
        assert_eq!(live_url(&db), None);
    }

    #[test]
    fn only_the_default_store_starts_a_panel_unless_told() {
        let home = Path::new("/home/u/.muistio/muistio.db");
        let other = Path::new("/tmp/test/m.db");
        assert!(autostart_decision(None, home, Some(home)));
        assert!(
            !autostart_decision(None, other, Some(home)),
            "tests and --db stores"
        );
        assert!(!autostart_decision(Some("0"), home, Some(home)));
        assert!(!autostart_decision(Some("OFF"), home, Some(home)));
        assert!(autostart_decision(Some("on"), other, Some(home)));
        assert!(!autostart_decision(None, home, None));
    }

    #[test]
    fn tokens_are_random_and_long() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(same(&a, &a.clone()) && !same(&a, &b) && !same(&a, "x"));
    }

    #[test]
    fn every_api_call_needs_the_token_reads_included() {
        let (_d, mut p) = panel();
        let token = p.token.clone();
        for path in ["/api/data", "/api/version"] {
            assert_eq!(p.respond(&get(&p, path, None)).status, 403, "{path}");
            assert_eq!(p.respond(&get(&p, path, Some("0"))).status, 403, "{path}");
            // The last character changed, whatever it was.
            let last = if token.ends_with('0') { '1' } else { '0' };
            let wrong = format!("{}{last}", &token[..63]);
            assert_eq!(p.respond(&get(&p, path, Some(&wrong))).status, 403);
            assert_eq!(p.respond(&get(&p, path, Some(&token))).status, 200);
        }
        let mut r = post(&p, "/api/retire", r#"{"id": 1}"#);
        r.headers.retain(|(n, _)| n != "x-muistio-token");
        assert_eq!(p.respond(&r).status, 403);
        // The page itself holds no data and needs no token.
        let page = p.respond(&get(&p, "/", None));
        assert_eq!(page.status, 200);
        assert!(!page.body.contains(&token));
    }

    #[test]
    fn a_foreign_host_or_origin_is_refused() {
        let (_d, mut p) = panel();
        let token = p.token.clone();
        let mut r = get(&p, "/api/data", Some(&token));
        r.headers[0].1 = format!("evil.example:{}", p.port);
        assert_eq!(p.respond(&r).status, 403, "DNS rebinding");
        r.headers[0].1 = "127.0.0.1:1".into();
        assert_eq!(p.respond(&r).status, 403, "another port");
        let mut r = get(&p, "/", None);
        r.headers.clear();
        assert_eq!(p.respond(&r).status, 403, "no Host at all");
        let mut r = post(&p, "/api/reject", r#"{"id": 1}"#);
        r.headers
            .push(("origin".into(), "http://evil.example".into()));
        assert_eq!(p.respond(&r).status, 403);
        let mut r = get(&p, "/api/version", Some(&token));
        r.headers[0].1 = format!("localhost:{}", p.port);
        r.headers
            .push(("origin".into(), format!("http://localhost:{}", p.port)));
        assert_eq!(p.respond(&r).status, 200);
    }

    #[test]
    fn approve_reject_and_retire_change_the_store_and_the_version() {
        let (_d, mut p) = panel();
        let token = p.token.clone();
        let a = p
            .store
            .insert_suggestion(
                Kind::Rule,
                "Run the migration check first",
                "body a",
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap();
        let b = p
            .store
            .insert_suggestion(
                Kind::Rule,
                "<img src=x onerror=alert(1)>",
                "body b",
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap();
        let before = p.respond(&get(&p, "/api/version", Some(&token))).body;
        let data: Value =
            serde_json::from_str(&p.respond(&get(&p, "/api/data", Some(&token))).body).unwrap();
        assert_eq!(data["suggestions"].as_array().unwrap().len(), 2);

        let r = p.respond(&post(&p, "/api/approve", &format!(r#"{{"id": {a}}}"#)));
        assert_eq!(r.status, 200, "{}", r.body);
        let memory = serde_json::from_str::<Value>(&r.body).unwrap()["memory"]
            .as_i64()
            .unwrap();
        assert_eq!(
            p.respond(&post(&p, "/api/reject", &format!(r#"{{"id": {b}}}"#)))
                .status,
            200
        );
        assert_eq!(
            p.respond(&post(&p, "/api/reject", &format!(r#"{{"id": {b}}}"#)))
                .status,
            400,
            "only a pending suggestion"
        );
        assert_eq!(
            p.respond(&post(&p, "/api/retire", &format!(r#"{{"id": {memory}}}"#)))
                .status,
            200
        );
        assert!(p.store.get(memory).unwrap().unwrap().status == crate::model::Status::Retired);
        let after = p.respond(&get(&p, "/api/version", Some(&token))).body;
        assert_ne!(before, after);
        assert_eq!(p.respond(&post(&p, "/api/retire", "nonsense")).status, 400);
        let mut r = post(&p, "/api/retire", &format!(r#"{{"id": {memory}}}"#));
        r.method = "PUT".into();
        assert_eq!(p.respond(&r).status, 404);
    }

    #[test]
    fn the_version_moves_when_another_connection_writes() {
        let (dir, mut p) = panel();
        let token = p.token.clone();
        let before = p.respond(&get(&p, "/api/version", Some(&token))).body;
        let other = Store::open(&dir.path().join("m.db")).unwrap();
        other
            .insert_suggestion(Kind::Rule, "A hook wrote this", "b", None, None, None)
            .unwrap();
        let after = p.respond(&get(&p, "/api/version", Some(&token))).body;
        assert_ne!(before, after);
    }

    #[test]
    fn requests_are_read_within_limits() {
        let ok = read_request(
            &b"POST /api/x HTTP/1.1\r\nHost: a\r\nContent-Length: 4\r\n\r\nabcdEXTRA"[..],
        )
        .unwrap();
        assert_eq!(
            (ok.method.as_str(), ok.body.as_slice()),
            ("POST", &b"abcd"[..])
        );
        assert_eq!(ok.header("host"), Some("a"));
        // The whole body is there: only the cap refuses it.
        let big = format!(
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n{}",
            MAX_BODY + 1,
            "a".repeat(MAX_BODY + 1)
        );
        assert!(read_request(big.as_bytes()).is_err());
        let long = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(MAX_LINE));
        assert!(read_request(long.as_bytes()).is_err());
        let many = format!(
            "GET / HTTP/1.1\r\n{}\r\n",
            "X: y\r\n".repeat(MAX_HEADERS + 1)
        );
        assert!(read_request(many.as_bytes()).is_err());
        assert!(read_request(&b"garbage\r\n\r\n"[..]).is_err());
    }

    #[test]
    fn every_answer_forbids_caching_framing_and_sniffing_and_the_page_any_inline_script() {
        let (_d, mut p) = panel();
        let page = String::from_utf8(p.respond(&get(&p, "/", None)).bytes()).unwrap();
        for h in [
            "Cache-Control: no-store",
            "X-Content-Type-Options: nosniff",
            "Referrer-Policy: no-referrer",
            "X-Frame-Options: DENY",
            "script-src 'self';",
            "frame-ancestors 'none'",
        ] {
            assert!(page.contains(h), "{h}");
        }
        assert!(!page.contains("'unsafe-inline'"));
        let body = &page[page.find("\r\n\r\n").unwrap()..];
        assert!(!body.contains("<script>"), "no inline script in the panel");
        assert!(body.contains(r#"<script src="/app.js"></script>"#));
    }
}
