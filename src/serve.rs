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
//! * Each launch makes a random access token (from the operating system's
//!   random source) and prints the page's address with the token in the
//!   URL fragment, which browsers never send to a server. The page sends it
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
    let path = state_path(db_path);
    let text = std::fs::read_to_string(&path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let port = u16::try_from(v["port"].as_u64()?).ok()?;
    let token = v["token"].as_str()?;
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, PROBE_TIMEOUT) else {
        let _ = std::fs::remove_file(&path);
        return None;
    };
    stream.set_read_timeout(Some(PROBE_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT)).ok()?;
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
}

impl Panel {
    /// Bind `127.0.0.1:port` (0: any free port) and open the store.
    pub fn bind(db_path: &Path, port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .with_context(|| format!("cannot listen on 127.0.0.1:{port}"))?;
        let port = listener.local_addr()?.port();
        Ok(Self {
            listener,
            port,
            token: new_token()?,
            store: Store::open(db_path)?,
            own_changes: 0,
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
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut f = options
            .open(&path)
            .with_context(|| format!("cannot write {}", path.display()))?;
        let state = json!({ "port": self.port, "token": self.token, "pid": std::process::id() });
        f.write_all(state.to_string().as_bytes())?;
        Ok(Published(path))
    }

    /// Serve until the process is stopped. A failed request is answered or
    /// dropped and the panel goes on.
    pub fn run(&mut self) -> Result<()> {
        loop {
            let (stream, _) = self.listener.accept()?;
            if let Err(e) = self.handle(stream) {
                crate::paths::log_line(&format!("serve: {e:#}"));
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

    #[test]
    fn a_running_panel_is_found_and_a_dead_one_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        assert_eq!(live_url(&db), None, "no panel");
        let mut panel = Panel::bind(&db, 0).unwrap();
        let url = panel.url();
        let guard = panel.publish(&db).unwrap();
        let listener = panel.listener.try_clone().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            panel.handle(stream).unwrap();
            panel
        });
        assert_eq!(live_url(&db).as_deref(), Some(url.as_str()));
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
        assert_eq!(live_url(&db), None);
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
        assert_eq!(live_url(&db), None);
        assert!(
            !state_path(&db).exists(),
            "a killed panel's file is removed"
        );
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
