//! A TikTok on 127.0.0.1 that answers as docs/api.md says the real one
//! does: Login Kit's token and revoke endpoints, user info, the Content
//! Posting API (creator info, direct post and draft init, the chunked
//! upload, status), the Display API's video list and query, and the Social
//! MCP server (registration, its token endpoint, and JSON-RPC over HTTP,
//! answering `tools/call` as an event stream). Invented throughout: the
//! answers are `tests/fixtures/tiktok` and `tests/fixtures/social`.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

pub const MCP_PATH: &str = "/open_mcp/tt-ads-mcp-organic-social";
pub const SOCIAL_OPEN_ID: &str = "_000000000000000000000000000000009";
pub const CODE: &str = "synthetic-code";
pub const SESSION: &str = "synthetic-mcp-session-1";

pub fn fixture(dir: &str, name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/{dir}/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

pub fn fixture_json(dir: &str, name: &str) -> Value {
    serde_json::from_str(&fixture(dir, name)).unwrap()
}

#[derive(Default)]
pub struct State {
    /// The access tokens the APIs take now.
    pub access: String,
    pub social_access: String,
    /// How many tokens each token endpoint issued.
    pub grants: usize,
    pub social_grants: usize,
    /// Every request line, in order.
    pub requests: Vec<String>,
    /// JSON bodies sent, with their line.
    pub bodies: Vec<(String, Value)>,
    /// `Content-Range` of each upload PUT.
    pub ranges: Vec<String>,
    /// MCP `tools/call` requests: name and arguments.
    pub calls: Vec<(String, Value)>,
    /// Replies `account_user_comment_reply_create` made.
    pub created: Vec<Value>,
    /// The refresh token is refused.
    pub refresh_revoked: bool,
    pub refuses_revocation: bool,
    /// creator_info answers the daily cap.
    pub capped: bool,
    /// The MCP session the server knows.
    pub session: Option<String>,
    /// Run once while a post's init is being answered.
    pub on_init: Option<Box<dyn FnOnce() + Send>>,
    /// Run once while a revocation is being refused.
    pub on_refusal: Option<Box<dyn FnOnce() + Send>>,
}

pub struct Mock {
    pub root: String,
    pub state: Arc<Mutex<State>>,
}

impl Mock {
    pub fn start() -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let root = format!("http://127.0.0.1:{port}");
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        let r = root.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                handle(stream, &shared, &r);
            }
        });
        Mock { root, state }
    }

    pub fn expire_access(&self) {
        let mut s = self.state.lock().unwrap();
        s.access = "expired".into();
        s.social_access = "expired".into();
    }

    pub fn requests(&self) -> Vec<String> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn calls(&self) -> Vec<(String, Value)> {
        self.state.lock().unwrap().calls.clone()
    }
}

struct Req {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn form(&self, name: &str) -> Option<String> {
        self.text()
            .split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(n, _)| *n == name)
            .map(|(_, v)| decode(v))
    }
}

pub fn decode(s: &str) -> String {
    let s = s.replace('+', " ");
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_req(stream: &mut TcpStream) -> Option<Req> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((n, v)) = h.split_once(':') {
            headers.push((n.trim().to_string(), v.trim().to_string()));
        }
    }
    let len: usize = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; len];
    reader.read_exact(&mut body).ok()?;
    let (path, qs) = target.split_once('?').unwrap_or((&target, ""));
    let query = qs
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(n, v)| (n.to_string(), decode(v)))
        .collect();
    Some(Req {
        method,
        path: path.to_string(),
        query,
        headers,
        body,
    })
}

struct Answer {
    status: u16,
    body: String,
    content_type: &'static str,
    headers: Vec<(&'static str, String)>,
}

fn answer(status: u16, body: impl Into<String>) -> Answer {
    Answer {
        status,
        body: body.into(),
        content_type: "application/json",
        headers: Vec::new(),
    }
}

fn handle(mut stream: TcpStream, state: &Arc<Mutex<State>>, root: &str) {
    let Some(req) = read_req(&mut stream) else {
        return;
    };
    state
        .lock()
        .unwrap()
        .requests
        .push(format!("{} {}", req.method, req.path));
    let a = route(&req, state, root);
    let mut head = format!(
        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        a.status,
        a.content_type,
        a.body.len()
    );
    for (n, v) in &a.headers {
        head.push_str(&format!("{n}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(a.body.as_bytes());
}

fn ok(data: Value) -> Answer {
    answer(
        200,
        json!({"data": data, "error": {"code": "ok", "message": "", "log_id": "00000000000000000000000000000099"}})
            .to_string(),
    )
}

fn route(req: &Req, state: &Arc<Mutex<State>>, root: &str) -> Answer {
    let p = req.path.clone();
    if let Some(rest) = p.strip_prefix(MCP_PATH) {
        return social(req, rest, state);
    }
    let mut s = state.lock().unwrap();
    if p.ends_with("/video/init/") {
        if let Some(run) = s.on_init.take() {
            run();
        }
    }
    match (req.method.as_str(), p.as_str()) {
        ("POST", "/v2/oauth/token/") => return token(req, &mut s),
        ("POST", "/v2/oauth/revoke/") if s.refuses_revocation => {
            if let Some(run) = s.on_refusal.take() {
                run();
            }
            return answer(400, r#"{"error":"invalid_request"}"#);
        }
        ("POST", "/v2/oauth/revoke/") => return answer(200, "{}"),
        ("PUT", x) if x.starts_with("/upload/") => return upload(req, &mut s),
        _ => {}
    }
    let auth = req.header("Authorization").unwrap_or("");
    if s.access.is_empty() || auth != format!("Bearer {}", s.access) {
        return answer(401, fixture("tiktok", "error-access-token-invalid.json"));
    }
    if !req.body.is_empty() {
        s.bodies.push((format!("{} {p}", req.method), req.json()));
    }
    match (req.method.as_str(), p.as_str()) {
        ("GET", "/v2/user/info/") => answer(200, fixture("tiktok", "user-info.json")),
        ("POST", "/v2/post/publish/creator_info/query/") => {
            if s.capped {
                answer(200, fixture("tiktok", "creator-info-capped.json"))
            } else {
                answer(200, fixture("tiktok", "creator-info.json"))
            }
        }
        ("POST", "/v2/post/publish/video/init/") => {
            let mut v = fixture_json("tiktok", "init-direct.json");
            v["data"]["upload_url"] = json!(format!("{root}/upload/direct"));
            answer(200, v.to_string())
        }
        ("POST", "/v2/post/publish/inbox/video/init/") => {
            let mut v = fixture_json("tiktok", "init-draft.json");
            v["data"]["upload_url"] = json!(format!("{root}/upload/draft"));
            answer(200, v.to_string())
        }
        ("POST", "/v2/post/publish/status/fetch/") => {
            let id = req.json()["publish_id"].as_str().unwrap_or("").to_string();
            if id.starts_with("v_inbox") {
                answer(200, fixture("tiktok", "status-inbox.json"))
            } else {
                answer(200, fixture("tiktok", "status-complete.json"))
            }
        }
        ("POST", "/v2/video/list/") => answer(200, fixture("tiktok", "video-list.json")),
        ("POST", "/v2/video/query/") => {
            let ids: Vec<String> = req.json()["filters"]["video_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            let videos: Vec<Value> = fixture_json("tiktok", "video-list.json")["data"]["videos"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| ids.iter().any(|i| v["id"] == i.as_str()))
                .cloned()
                .collect();
            ok(json!({"videos": videos}))
        }
        _ => answer(
            404,
            json!({"error": {"code": "not_found", "message": p}}).to_string(),
        ),
    }
}

fn token(req: &Req, s: &mut State) -> Answer {
    let grant = req.form("grant_type").unwrap_or_default();
    if req.form("client_key").is_none() || req.form("client_secret").is_none() {
        return answer(
            200,
            json!({"error": "invalid_client", "error_description": "client_key or client_secret missing", "log_id": "x"})
                .to_string(),
        );
    }
    match grant.as_str() {
        "authorization_code" => {
            if req.form("code").as_deref() != Some(CODE) || req.form("code_verifier").is_none() {
                return answer(200, fixture("tiktok", "error-oauth-invalid-grant.json"));
            }
        }
        "refresh_token" => {
            if s.refresh_revoked {
                return answer(200, fixture("tiktok", "error-oauth-invalid-grant.json"));
            }
        }
        _ => return answer(400, r#"{"error":"unsupported_grant_type"}"#),
    }
    s.grants += 1;
    let mut t = fixture_json("tiktok", "token.json");
    let access = format!("act.mock-access-{:03}", s.grants);
    t["access_token"] = json!(access);
    t["refresh_token"] = json!(format!("rft.mock-refresh-{:03}", s.grants));
    s.access = access;
    answer(200, t.to_string())
}

fn upload(req: &Req, s: &mut State) -> Answer {
    let range = req.header("Content-Range").unwrap_or("").to_string();
    s.ranges.push(range.clone());
    // bytes a-b/total: the last chunk answers 201.
    let last = range
        .strip_prefix("bytes ")
        .and_then(|r| r.split_once('/'))
        .and_then(|(span, total)| {
            let (_, b) = span.split_once('-')?;
            Some(b.parse::<u64>().ok()? + 1 == total.parse::<u64>().ok()?)
        })
        .unwrap_or(false);
    if req.body.len().to_string() != req.header("Content-Length").unwrap_or("") {
        return answer(400, "{}");
    }
    answer(if last { 201 } else { 206 }, "")
}

fn social(req: &Req, rest: &str, state: &Arc<Mutex<State>>) -> Answer {
    let mut s = state.lock().unwrap();
    match rest {
        "/oauth/tiktok/register" => {
            let asked = req.json();
            let mut v = fixture_json("social", "register.json");
            v["redirect_uris"] = asked["redirect_uris"].clone();
            return answer(201, v.to_string());
        }
        "/oauth/tiktok/token" => {
            let grant = req.form("grant_type").unwrap_or_default();
            if req.form("client_id").as_deref() != Some("synthetic-client-000001") {
                return answer(401, r#"{"error":"invalid_client"}"#);
            }
            if grant == "authorization_code"
                && (req.form("code").as_deref() != Some(CODE)
                    || req.form("code_verifier").is_none())
            {
                return answer(400, r#"{"error":"invalid_grant"}"#);
            }
            if grant == "refresh_token" && s.refresh_revoked {
                return answer(400, r#"{"error":"invalid_grant"}"#);
            }
            s.social_grants += 1;
            let mut t = fixture_json("social", "token.json");
            let access = format!("act.mock-social-{:03}", s.social_grants);
            t["access_token"] = json!(access);
            s.social_access = access;
            return answer(200, t.to_string());
        }
        "/oauth/tiktok/revoke" => return answer(200, "{}"),
        "" => {}
        _ => return answer(404, "{}"),
    }
    let auth = req.header("Authorization").unwrap_or("");
    if s.social_access.is_empty() || auth != format!("Bearer {}", s.social_access) {
        return answer(401, r#"{"error":"invalid_token"}"#);
    }
    let msg = req.json();
    let id = msg["id"].clone();
    let method = msg["method"].as_str().unwrap_or("").to_string();
    if method == "initialize" {
        s.session = Some(SESSION.into());
        let mut v = fixture_json("social", "initialize.json");
        v["id"] = id;
        let mut a = answer(200, v.to_string());
        a.headers.push(("Mcp-Session-Id", SESSION.into()));
        return a;
    }
    if req.header("Mcp-Session-Id") != s.session.as_deref() {
        return answer(404, "{}");
    }
    if method == "notifications/initialized" {
        return answer(202, "");
    }
    let mut out = match method.as_str() {
        "tools/list" => fixture_json("social", "tools-list.json"),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("").to_string();
            let args = msg["params"]["arguments"].clone();
            s.calls.push((name.clone(), args.clone()));
            if args["business_id"] != SOCIAL_OPEN_ID {
                return answer(200, json!({"jsonrpc": "2.0", "id": id, "result": {"isError": true, "content": [{"type": "text", "text": "business_id is required"}]}}).to_string());
            }
            tool(&name, &args, &mut s)
        }
        _ => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
        }
    };
    out["id"] = id;
    // Tool calls answer as an event stream, the rest as JSON: both forms
    // Streamable HTTP allows.
    if method == "tools/call" {
        let mut a = answer(200, format!("event: message\ndata: {out}\n\n"));
        a.content_type = "text/event-stream";
        a
    } else {
        answer(200, out.to_string())
    }
}

fn envelope_text(v: &Value) -> Value {
    serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn with_envelope(mut call: Value, envelope: &Value) -> Value {
    call["result"]["content"][0]["text"] = json!(envelope.to_string());
    call
}

fn tool(name: &str, args: &Value, s: &mut State) -> Value {
    match name {
        "account_user_post_list_get" => fixture_json("social", "call-post-list.json"),
        "account_user_comment_list_get" => {
            let call = fixture_json("social", "call-comment-list.json");
            let mut env = envelope_text(&call);
            if args["video_id"] != "7000000000000000001" {
                env["data"]["comments"] = json!([]);
                return with_envelope(call, &env);
            }
            for c in env["data"]["comments"].as_array_mut().unwrap() {
                let made: Vec<Value> = s
                    .created
                    .iter()
                    .filter(|r| r["parent_comment_id"] == c["comment_id"])
                    .cloned()
                    .collect();
                if made.is_empty() {
                    continue;
                }
                let list = c["reply_list"].as_array().cloned().unwrap_or_default();
                let all: Vec<Value> = list.into_iter().chain(made).collect();
                c["replies"] = json!(all.len());
                c["reply_list"] = json!(all);
            }
            with_envelope(call, &env)
        }
        "account_user_comment_reply_list_get" => {
            let call = fixture_json("social", "call-reply-list.json");
            let mut env = envelope_text(&call);
            if args["comment_id"] != "7100000000000000001" {
                env["data"]["comments"] = json!([]);
            }
            let made: Vec<Value> = s
                .created
                .iter()
                .filter(|r| r["parent_comment_id"] == args["comment_id"])
                .cloned()
                .collect();
            env["data"]["comments"].as_array_mut().unwrap().extend(made);
            with_envelope(call, &env)
        }
        "account_user_comment_reply_create" => {
            let call = fixture_json("social", "call-reply-create.json");
            let mut env = envelope_text(&call);
            let n = s.created.len() as u64;
            let d = &mut env["data"];
            d["comment_id"] = json!(format!("71000000000000001{n:02}"));
            d["parent_comment_id"] = args["comment_id"].clone();
            d["text"] = args["text"].clone();
            let mut stored = d.clone();
            stored["owner"] = json!(true);
            stored["likes"] = json!(0);
            stored["status"] = json!("PUBLIC");
            s.created.push(stored);
            with_envelope(call, &env)
        }
        _ => {
            json!({"jsonrpc": "2.0", "result": {"isError": true, "content": [{"type": "text", "text": "unknown tool"}]}})
        }
    }
}
