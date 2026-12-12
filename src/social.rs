//! TikTok's Social MCP server: comments on the account's own videos.
//!
//! TikTok's Login Kit API (open.tiktokapis.com) has no comment endpoints.
//! The Accounts API that has them (business-api.tiktok.com) takes only
//! companies as developers and only `https` redirects without a port. The
//! Social MCP server wraps the same endpoints, needs no developer app, and
//! signs in with OAuth 2.1: dynamic client registration, PKCE (S256,
//! base64url) and a loopback redirect. Its tools answer the Accounts API's
//! `{code, message, request_id, data}` envelope as text inside an MCP tool
//! result. docs/api.md has the details and the traps.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use pk_cli_auth::oauth::{ClientAuth, OAuthClient, TokenRequest, TokenSet};
use pk_cli_auth::refresh_lock::{RefreshLock, Renewing};
use pk_cli_core::transport::{HttpRequest, HttpResponse, Transport};
use pk_cli_core::{block_on, CliError, Reason};
use serde_json::{json, Map, Value};

use crate::client::{open_id, printable};
use crate::store::Store;
use crate::{now, BIN};

/// The server, which is also the `resource` a token is for (RFC 8707).
pub const MCP_URL: &str = "https://business-api.tiktok.com/open_mcp/tt-ads-mcp-organic-social";

/// The MCP revision tiktok speaks; the server answers the one it uses.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

pub const TOOL_ACCOUNT: &str = "account_user_get";
pub const TOOL_POSTS: &str = "account_user_post_list_get";
pub const TOOL_COMMENTS: &str = "account_user_comment_list_get";
pub const TOOL_REPLIES: &str = "account_user_comment_reply_list_get";
pub const TOOL_REPLY: &str = "account_user_comment_reply_create";

/// The scopes comments need: reading them, and replying.
pub const COMMENT_READ: &str = "comment.list";
pub const COMMENT_MANAGE: &str = "comment.list.manage";

/// The server does not offer a tool tiktok needs to this account.
pub const TOOL_MISSING: Reason = Reason::Provider("social_tool_missing");
/// TikTok is throttling the account (`40100`).
pub const THROTTLED: Reason = Reason::Provider("rate_limited");
/// The server no longer knows the MCP session: start another.
const SESSION_GONE: Reason = Reason::Provider("mcp_session_gone");

const SKEW_SECS: u64 = 300;
const ATTEMPTS: u32 = 3;
const MAX_WAIT: Duration = Duration::from_secs(30);

pub fn login_remedy() -> String {
    format!("`{}`", crate::cmd("auth login --comments"))
}

/// The server's OAuth endpoints, under its own path.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub mcp: String,
    pub authorize: String,
    pub token: String,
    pub register: String,
    pub revoke: String,
}

impl Endpoints {
    pub fn at(mcp: &str) -> Endpoints {
        let mcp = mcp.trim_end_matches('/').to_string();
        let oauth = format!("{mcp}/oauth/tiktok");
        Endpoints {
            authorize: format!("{oauth}/authorize"),
            token: format!("{oauth}/token"),
            register: format!("{oauth}/register"),
            revoke: format!("{oauth}/revoke"),
            mcp,
        }
    }
}

/// One JSON-RPC answer out of a response that is either JSON or a
/// `text/event-stream` (MCP's Streamable HTTP): the message whose `id` is
/// `id`.
pub fn rpc_answer(resp: &HttpResponse, id: u64) -> Result<Value, CliError> {
    let sse = resp
        .header_value("content-type")
        .is_some_and(|c| c.to_ascii_lowercase().starts_with("text/event-stream"));
    let messages: Vec<Value> = if sse {
        sse_data(&resp.body)
            .iter()
            .filter_map(|d| serde_json::from_str(d).ok())
            .collect()
    } else {
        match serde_json::from_str::<Value>(&resp.body) {
            Ok(Value::Array(batch)) => batch,
            Ok(v) => vec![v],
            Err(_) => vec![],
        }
    };
    messages
        .into_iter()
        .find(|m| m["id"].as_u64() == Some(id))
        .ok_or_else(|| {
            CliError::Upstream(format!(
                "TikTok's MCP server answered {} without a reply to request {id}",
                resp.status
            ))
        })
}

/// The `data` of each event in an event stream.
pub fn sse_data(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut data: Vec<&str> = Vec::new();
    for line in body.lines().chain(std::iter::once("")) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            if !data.is_empty() {
                out.push(data.join("\n"));
                data.clear();
            }
        } else if let Some(d) = line.strip_prefix("data:") {
            data.push(d.strip_prefix(' ').unwrap_or(d));
        }
    }
    out
}

/// A tool's result as the Accounts API's `data`: the envelope from the
/// structured content or the first text item, its `code` checked.
pub fn tool_data(tool: &str, result: &Value) -> Result<Value, CliError> {
    let text = result["content"]
        .as_array()
        .and_then(|c| c.iter().find(|i| i["type"] == "text"))
        .and_then(|i| i["text"].as_str())
        .unwrap_or("");
    if result["isError"].as_bool() == Some(true) {
        return Err(CliError::Upstream(format!(
            "TikTok's `{tool}` failed: {}",
            printable(text, 300)
        )));
    }
    let envelope = match &result["structuredContent"] {
        Value::Object(o) if !o.is_empty() => Value::Object(o.clone()),
        _ => serde_json::from_str::<Value>(text).map_err(|_| {
            CliError::Upstream(format!(
                "TikTok's `{tool}` answered something other than JSON: {}",
                printable(text, 200)
            ))
        })?,
    };
    if envelope.get("code").is_none() {
        // Already the data, without the Accounts API's envelope.
        return Ok(envelope);
    }
    let code = envelope["code"].as_i64().unwrap_or(-1);
    if code == 0 {
        return Ok(envelope["data"].clone());
    }
    Err(envelope_error(
        tool,
        code,
        envelope["message"].as_str().unwrap_or(""),
    ))
}

/// What an Accounts API code means for a run.
pub fn envelope_error(tool: &str, code: i64, message: &str) -> CliError {
    let message = printable(message, 300);
    match code {
        40100 => CliError::Upstream(format!(
            "TikTok is throttling this account ({message}); wait five minutes"
        ))
        .because(THROTTLED),
        40102 | 40104 | 40105 => CliError::Auth(format!(
            "TikTok refused the comments sign-in ({code}: {message})"
        ))
        .because(Reason::CredentialRefused)
        .with_remedy(login_remedy()),
        40001 | 40002 | 40006 => CliError::Upstream(format!(
            "TikTok refused `{tool}`'s arguments ({code}: {message})"
        ))
        .because(Reason::BadRequest),
        _ => CliError::Upstream(format!("TikTok's `{tool}` answered {code}: {message}")),
    }
}

/// `args` fitted to a tool's input schema: arguments it does not name are
/// dropped, `business_id` is added where it names one, and a required one
/// tiktok cannot fill is an error rather than a request TikTok refuses.
pub fn fit_arguments(
    tool: &Value,
    mut args: Map<String, Value>,
    business_id: Option<&str>,
) -> Result<Map<String, Value>, CliError> {
    let name = tool["name"].as_str().unwrap_or("?");
    let schema = &tool["inputSchema"];
    if let Some(props) = schema["properties"].as_object() {
        if props.contains_key("business_id") {
            if let Some(b) = business_id {
                args.insert("business_id".into(), json!(b));
            }
        }
        args.retain(|k, _| props.contains_key(k));
    }
    for r in schema["required"].as_array().into_iter().flatten() {
        let Some(r) = r.as_str() else { continue };
        if !args.contains_key(r) {
            return Err(CliError::Upstream(format!(
                "TikTok's `{name}` asks for `{r}`, which this sign-in does not give tiktok"
            ))
            .with_remedy(format!(
                "`{}` shows what each tool asks for; send it to tiktok's maintainers",
                crate::cmd("social tools --json")
            )));
        }
    }
    Ok(args)
}

/// A signed-in connection to the Social MCP server.
pub struct Social<'a, T: Transport> {
    transport: &'a T,
    store: &'a Store,
    lock: &'a RefreshLock,
    endpoints: Endpoints,
    client_id: String,
    business_id: Option<String>,
    tokens: RefCell<TokenSet>,
    session: RefCell<Option<String>>,
    protocol: RefCell<Option<String>>,
    initialized: Cell<bool>,
    next_id: Cell<u64>,
    tools: RefCell<Option<Vec<Value>>>,
    pub sleep: fn(Duration),
}

impl<'a, T: Transport> Social<'a, T> {
    pub fn new(
        transport: &'a T,
        store: &'a Store,
        lock: &'a RefreshLock,
        endpoints: Endpoints,
        client_id: String,
        tokens: TokenSet,
    ) -> Self {
        let business_id = open_id(&tokens).map(str::to_string);
        Social {
            transport,
            store,
            lock,
            endpoints,
            client_id,
            business_id,
            tokens: RefCell::new(tokens),
            session: RefCell::new(None),
            protocol: RefCell::new(None),
            initialized: Cell::new(false),
            next_id: Cell::new(1),
            tools: RefCell::new(None),
            sleep: std::thread::sleep,
        }
    }

    pub fn scopes(&self) -> Option<String> {
        self.tokens.borrow().scope.clone()
    }

    pub fn expires_at(&self) -> Option<String> {
        self.tokens.borrow().expires_at_rfc3339()
    }

    /// Exit 3 when the sign-in lacks `scope`. A sign-in that names no scope
    /// is let through: TikTok decides.
    pub fn require_scope(&self, scope: &str, for_what: &str) -> Result<(), CliError> {
        let Some(granted) = self.scopes() else {
            return Ok(());
        };
        if crate::tiktok::granted(&granted, scope) {
            return Ok(());
        }
        Err(CliError::Auth(format!(
            "the comments sign-in does not allow {for_what} (it lacks `{scope}`)"
        ))
        .because(crate::client::SCOPE_MISSING)
        .with_remedy(format!(
            "{}, allowing {for_what} on TikTok's page",
            login_remedy()
        )))
    }

    fn access_token(&self) -> Result<String, CliError> {
        if self.tokens.borrow().is_expired(now(), SKEW_SECS) {
            self.renew(None)?;
        }
        Ok(self.tokens.borrow().access_token.clone())
    }

    fn renew(&self, refused: Option<&str>) -> Result<(), CliError> {
        let account = open_id(&self.tokens.borrow()).map(str::to_string);
        let same = |latest: &TokenSet| Ok(open_id(latest) == account.as_deref());
        let fresh = self.lock.renew(
            Renewing::For(&same),
            || {
                self.store.social_session()?.ok_or_else(|| {
                    CliError::Auth("the comments sign-in was removed".into())
                        .because(Reason::NoCredential)
                        .with_remedy(login_remedy())
                })
            },
            |latest| match refused {
                Some(token) => latest.access_token == token,
                None => latest.is_expired(now(), SKEW_SECS),
            },
            |latest| {
                let refresh = latest.refresh_token().ok_or_else(|| {
                    CliError::Auth("the comments sign-in has no refresh token".into())
                        .because(Reason::CredentialRefused)
                        .with_remedy(login_remedy())
                })?;
                let client = OAuthClient::new(self.transport, BIN, env!("CARGO_PKG_VERSION"));
                let answer = block_on(client.token(
                    &self.endpoints.token,
                    &ClientAuth::public(self.client_id.clone()),
                    &TokenRequest::refresh(&refresh).param("resource", &self.endpoints.mcp),
                ))
                .map_err(|e| {
                    if e.is_auth() {
                        CliError::Auth(format!(
                            "TikTok no longer accepts the comments sign-in ({}): it was revoked, \
                             it is older than its year, or another copy renewed it first",
                            e.message()
                        ))
                        .because(Reason::CredentialRefused)
                        .with_remedy(login_remedy())
                    } else {
                        e
                    }
                })?;
                let fresh = TokenSet::from_response(answer, now(), Some(&latest));
                self.store.set_social_session(&fresh)?;
                Ok(fresh)
            },
        )?;
        *self.tokens.borrow_mut() = fresh;
        Ok(())
    }

    /// POST one JSON-RPC message, renewing once on a 401 and retrying
    /// throttling and server errors.
    fn post(&self, message: &Value) -> Result<HttpResponse, CliError> {
        let body = message.to_string();
        let mut renewed = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let token = self.access_token()?;
            let mut req = HttpRequest::new("POST", self.endpoints.mcp.clone())
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream")
                .header("Authorization", format!("Bearer {token}"))
                .user_agent(BIN, env!("CARGO_PKG_VERSION"))
                .body(body.clone());
            if let Some(s) = self.session.borrow().as_deref() {
                req = req.header("Mcp-Session-Id", s);
            }
            if let Some(p) = self.protocol.borrow().as_deref() {
                req = req.header("MCP-Protocol-Version", p);
            }
            let resp = block_on(self.transport.send(req))?;
            match resp.status {
                200..=299 => return Ok(resp),
                401 if !renewed => {
                    renewed = true;
                    self.renew(Some(&token))?;
                }
                404 if self.session.borrow().is_some() => {
                    return Err(CliError::Upstream(
                        "TikTok's MCP server no longer knows this session".into(),
                    )
                    .because(SESSION_GONE))
                }
                429 | 500 | 502 | 503 | 504 if attempt < ATTEMPTS => {
                    let wait = resp
                        .retry_after(now() as i64)
                        .unwrap_or(Duration::from_secs(1 << attempt));
                    if wait > MAX_WAIT {
                        return Err(http_error(&resp));
                    }
                    (self.sleep)(wait);
                }
                _ => return Err(http_error(&resp)),
            }
        }
    }

    fn initialize(&self) -> Result<(), CliError> {
        *self.session.borrow_mut() = None;
        *self.protocol.borrow_mut() = None;
        let id = self.take_id();
        let resp = self.post(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": BIN, "version": env!("CARGO_PKG_VERSION")},
            },
        }))?;
        let result = rpc_result("initialize", rpc_answer(&resp, id)?)?;
        *self.session.borrow_mut() = resp.header_value("mcp-session-id").map(str::to_string);
        let negotiated = result["protocolVersion"]
            .as_str()
            .unwrap_or(PROTOCOL_VERSION)
            .to_string();
        *self.protocol.borrow_mut() = Some(negotiated);
        self.post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        self.initialized.set(true);
        Ok(())
    }

    fn take_id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        id
    }

    /// One request; a session the server forgot (404) is started again once.
    pub fn rpc(&self, method: &str, params: Value) -> Result<Value, CliError> {
        if !self.initialized.get() {
            self.initialize()?;
        }
        let mut restarted = false;
        loop {
            let id = self.take_id();
            let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            match self.post(&message) {
                Ok(resp) => return rpc_result(method, rpc_answer(&resp, id)?),
                Err(e) if !restarted && e.reason() == Some(SESSION_GONE) => {
                    restarted = true;
                    self.initialize()?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The tools the server offers this account.
    pub fn tools(&self) -> Result<Vec<Value>, CliError> {
        if let Some(t) = self.tools.borrow().as_ref() {
            return Ok(t.clone());
        }
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let page = self.rpc("tools/list", params)?;
            tools.extend(page["tools"].as_array().cloned().unwrap_or_default());
            cursor = page["nextCursor"]
                .as_str()
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        *self.tools.borrow_mut() = Some(tools.clone());
        Ok(tools)
    }

    pub fn tool(&self, name: &str) -> Result<Value, CliError> {
        self.tools()?
            .into_iter()
            .find(|t| t["name"] == name)
            .ok_or_else(|| {
                CliError::Upstream(format!(
                    "TikTok's Social MCP server offers this account no `{name}`; TikTok says its \
                     tools vary by region and account type"
                ))
                .because(TOOL_MISSING)
                .with_remedy(format!(
                    "`{}` lists what it offers; a free TikTok for Business account linked in \
                     the TikTok app may add it",
                    crate::cmd("social tools")
                ))
            })
    }

    /// Call `name` with `args` fitted to its schema, renewing once when the
    /// Accounts API refuses the token inside a 200.
    pub fn call(&self, name: &str, args: Map<String, Value>) -> Result<Value, CliError> {
        let tool = self.tool(name)?;
        let args = fit_arguments(&tool, args, self.business_id.as_deref())?;
        let mut renewed = false;
        loop {
            let token = self.tokens.borrow().access_token.clone();
            let result = self.rpc(
                "tools/call",
                json!({"name": name, "arguments": Value::Object(args.clone())}),
            )?;
            match tool_data(name, &result) {
                Err(e) if !renewed && e.is_auth() => {
                    renewed = true;
                    self.renew(Some(&token))?;
                }
                other => return other,
            }
        }
    }
}

fn rpc_result(method: &str, answer: Value) -> Result<Value, CliError> {
    if let Some(err) = answer.get("error") {
        return Err(CliError::Upstream(format!(
            "TikTok's MCP server refused {method} ({}: {})",
            err["code"],
            printable(err["message"].as_str().unwrap_or(""), 300)
        )));
    }
    Ok(answer["result"].clone())
}

fn http_error(resp: &HttpResponse) -> CliError {
    let detail = printable(&resp.body, 200);
    match resp.status {
        401 => CliError::Auth(format!(
            "TikTok refused the comments sign-in (401) {detail}"
        ))
        .because(Reason::CredentialRefused)
        .with_remedy(login_remedy()),
        403 => CliError::Auth(format!(
            "TikTok refused this request to the comments sign-in (403) {detail}"
        ))
        .because(Reason::Forbidden),
        s => CliError::Upstream(format!("TikTok's MCP server answered {s} {detail}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Entries;
    use pk_cli_auth::vault::{MemoryKeys, Vault};

    /// A renewal's answer, and how often one was asked for.
    struct Renewer(Cell<usize>);

    impl Transport for Renewer {
        async fn send(&self, _: HttpRequest) -> Result<HttpResponse, CliError> {
            self.0.set(self.0.get() + 1);
            // TikTok may leave the open id out of it.
            let answer =
                json!({"access_token": "renewed", "expires_in": 7200, "token_type": "Bearer"});
            Ok(HttpResponse::new(200, answer.to_string()))
        }
    }

    /// A renewal is for the account the command started for. Signed in to
    /// another meanwhile, its tokens are neither renewed nor used.
    #[test]
    fn a_renewal_keeps_to_the_account_and_keeps_its_open_id() {
        let dir = std::env::temp_dir().join(format!("tiktok-social-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let vault = Vault::new(MemoryKeys::new(), dir.join("vault"));
        let store = Store::with_vault(vault).for_profile(Entries::before_profiles());
        let lock = RefreshLock::for_test();
        let tokens = |open_id: &str, access: &str| -> TokenSet {
            serde_json::from_value(json!({
                "access_token": access, "token_type": "Bearer", "refresh_token": "synthetic-refresh",
                "obtained_at": 1, "expires_at": 2, "extra": {"open_id": open_id},
            }))
            .unwrap()
        };
        let net = Renewer(Cell::new(0));
        let session = |t: TokenSet| {
            let endpoints = Endpoints::at("https://social.example");
            Social::new(&net, &store, &lock, endpoints, "synthetic-client".into(), t)
        };
        for refused in [None, Some("theirs")] {
            store
                .set_social_session(&tokens("_000002", "theirs"))
                .unwrap();
            let e = session(tokens("_000001", "ours"))
                .renew(refused)
                .unwrap_err();
            assert_eq!(e.reason(), Some(Reason::AccountMismatch), "{e}");
            assert_eq!(e.exit_code(), 3);
            assert_eq!(net.0.get(), 0, "no refresh token was sent");
        }

        store
            .set_social_session(&tokens("_000001", "ours"))
            .unwrap();
        let ours = session(tokens("_000001", "ours"));
        ours.renew(None).unwrap();
        assert_eq!(net.0.get(), 1);
        for kept in [
            store.social_session().unwrap().unwrap(),
            ours.tokens.borrow().clone(),
        ] {
            assert_eq!(kept.access_token, "renewed");
            assert_eq!(open_id(&kept), Some("_000001"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/social/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn resp(content_type: &str, body: &str) -> HttpResponse {
        HttpResponse::new(200, body).header("content-type", content_type)
    }

    #[test]
    fn answers_come_as_json_or_as_an_event_stream() {
        let j = resp("application/json", &fixture("tools-list.json"));
        assert!(rpc_answer(&j, 2).unwrap()["result"]["tools"].is_array());
        let sse = resp(
            "text/event-stream",
            "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\r\n\r\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\n\
             data: \"result\":{\"ok\":true}}\n\n",
        );
        assert_eq!(rpc_answer(&sse, 7).unwrap()["result"]["ok"], true);
        assert_eq!(rpc_answer(&sse, 8).unwrap_err().exit_code(), 5);
    }

    #[test]
    fn a_tool_result_is_the_accounts_api_envelope() {
        let call: Value = serde_json::from_str(&fixture("call-comment-list.json")).unwrap();
        let data = tool_data(TOOL_COMMENTS, &call["result"]).unwrap();
        assert!(data["comments"].is_array());
        let throttled = json!({"content": [{"type": "text", "text": "{\"code\":40100,\"message\":\"Too many requests\",\"request_id\":\"x\",\"data\":{}}"}]});
        let e = tool_data(TOOL_COMMENTS, &throttled).unwrap_err();
        assert_eq!(e.exit_code(), 5);
        assert_eq!(e.reason(), Some(THROTTLED));
        let expired = json!({"content": [{"type": "text", "text": "{\"code\":40105,\"message\":\"Access token is invalid\",\"data\":{}}"}]});
        assert_eq!(
            tool_data(TOOL_COMMENTS, &expired).unwrap_err().exit_code(),
            3
        );
        let failed = json!({"isError": true, "content": [{"type": "text", "text": "boom"}]});
        assert!(tool_data(TOOL_COMMENTS, &failed)
            .unwrap_err()
            .message()
            .contains("boom"));
    }

    #[test]
    fn arguments_follow_the_tools_schema() {
        let list: Value = serde_json::from_str(&fixture("tools-list.json")).unwrap();
        let tool = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == TOOL_COMMENTS)
            .unwrap()
            .clone();
        let mut args = Map::new();
        args.insert("video_id".into(), json!("7000000000000000001"));
        args.insert("not_in_schema".into(), json!(1));
        let fitted = fit_arguments(&tool, args.clone(), Some("_000001")).unwrap();
        assert_eq!(fitted["business_id"], "_000001");
        assert!(fitted.get("not_in_schema").is_none());
        let e = fit_arguments(&tool, args, None).unwrap_err();
        assert!(e.message().contains("business_id"), "{}", e.message());
    }

    #[test]
    fn endpoints_sit_under_the_server() {
        let e = Endpoints::at(MCP_URL);
        assert_eq!(
            e.token,
            "https://business-api.tiktok.com/open_mcp/tt-ads-mcp-organic-social/oauth/tiktok/token"
        );
    }
}
