//! TikTok's API as the signed-in account: the access token renewed under
//! the family's refresh lock, TikTok's `{data, error}` envelope unwrapped,
//! and its error codes mapped onto the family's exit codes.
//!
//! The access token lasts about two hours; it is kept in the vault and
//! reused until five minutes before it expires, or until TikTok refuses
//! it. TikTok rotates the refresh token on every renewal, so a renewal holds
//! the lock from the read of the stored sign-in to the write of the new one.

use std::cell::RefCell;
use std::time::Duration;

use pk_cli_auth::oauth::TokenSet;
use pk_cli_auth::refresh_lock::{RefreshLock, Renewing};
use pk_cli_core::transport::{HttpRequest, HttpResponse, Transport};
use pk_cli_core::{block_on, CliError, Reason};
use serde_json::Value;

use crate::oauth::{self, App};
use crate::store::Store;
use crate::{now, BIN};

/// How many times one request is tried on a 429 or a 5xx.
const ATTEMPTS: u32 = 3;

/// The longest a `Retry-After` is honored before giving up.
const MAX_WAIT: Duration = Duration::from_secs(30);

/// Renews an expiring access token five minutes early.
const SKEW_SECS: u64 = 300;

/// TikTok refused the post or upload for a reason a retry does not fix
/// soon: a posting cap, a ban, an unaudited app on a public account.
pub const POSTING_REFUSED: Reason = Reason::Provider("posting_refused");

/// The sign-in lacks a scope the command needs.
pub const SCOPE_MISSING: Reason = Reason::Provider("scope_missing");

pub fn login_remedy() -> String {
    format!("`{}`", crate::cmd("auth login"))
}

/// The TikTok account a sign-in is for: TikTok sends its open id with the
/// tokens, and a renewal keeps it.
pub fn open_id(tokens: &TokenSet) -> Option<&str> {
    tokens
        .extra
        .get("open_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// The signed-in account, for a run of requests.
pub struct Session<'a, T: Transport> {
    transport: &'a T,
    store: &'a Store,
    lock: &'a RefreshLock,
    app: App,
    api_root: String,
    tokens: RefCell<TokenSet>,
    /// How a wait between tries is spent; the tests pass one that returns.
    pub sleep: fn(Duration),
}

impl<'a, T: Transport> Session<'a, T> {
    pub fn new(
        transport: &'a T,
        store: &'a Store,
        lock: &'a RefreshLock,
        app: App,
        api_root: String,
        tokens: TokenSet,
    ) -> Self {
        Session {
            transport,
            store,
            lock,
            app,
            api_root,
            tokens: RefCell::new(tokens),
            sleep: std::thread::sleep,
        }
    }

    pub fn transport(&self) -> &T {
        self.transport
    }

    /// The scopes the stored sign-in carries, comma-separated.
    pub fn scopes(&self) -> Option<String> {
        self.tokens.borrow().scope.clone()
    }

    /// When the access token expires, RFC 3339.
    pub fn expires_at(&self) -> Option<String> {
        self.tokens.borrow().expires_at_rfc3339()
    }

    /// Fail before any request when the sign-in lacks `scope`.
    pub fn require_scope(&self, scope: &str, for_what: &str) -> Result<(), CliError> {
        match self.scopes() {
            Some(s) if !crate::tiktok::granted(&s, scope) => Err(CliError::Auth(format!(
                "the sign-in does not include the `{scope}` scope, which {for_what} needs"
            ))
            .because(SCOPE_MISSING)
            .with_remedy(format!(
                "add `{scope}` to the app at developers.tiktok.com, then `{}` and allow it",
                crate::cmd("auth login")
            ))),
            _ => Ok(()),
        }
    }

    /// The current access token, renewed first when it is due.
    fn access_token(&self) -> Result<String, CliError> {
        let due = self.tokens.borrow().is_expired(now(), SKEW_SECS);
        if due {
            self.renew(None)?;
        }
        Ok(self.tokens.borrow().access_token.clone())
    }

    /// Renew under the lock. With `refused`, only when the stored token is
    /// still the one TikTok refused (another process may have renewed
    /// meanwhile); without, when the stored one is due.
    fn renew(&self, refused: Option<&str>) -> Result<(), CliError> {
        let token_url = self.url(crate::tiktok::TOKEN_PATH);
        let account = open_id(&self.tokens.borrow()).map(str::to_string);
        let same = |latest: &TokenSet| Ok(open_id(latest) == account.as_deref());
        let fresh = self.lock.renew(
            Renewing::For(&same),
            || {
                self.store.session()?.ok_or_else(|| {
                    CliError::Auth("the sign-in was removed".into())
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
                    CliError::Auth("the stored sign-in has no refresh token".into())
                        .because(Reason::CredentialRefused)
                        .with_remedy(login_remedy())
                })?;
                let answer = oauth::refresh(self.transport, &token_url, &self.app, &refresh)
                    .map_err(|e| {
                        if e.is_auth() {
                            CliError::Auth(format!(
                                "TikTok no longer accepts this sign-in ({}): it was revoked in \
                                 the TikTok app, it is older than its 180 days, or another \
                                 copy renewed it first",
                                e.message()
                            ))
                            .because(Reason::CredentialRefused)
                            .with_remedy(login_remedy())
                        } else {
                            e
                        }
                    })?;
                let fresh = TokenSet::from_response(answer, now(), Some(&latest));
                self.store.set_session(&fresh)?;
                Ok(fresh)
            },
        )?;
        *self.tokens.borrow_mut() = fresh;
        Ok(())
    }

    /// `path` under the API host.
    pub fn url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.api_root.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    /// One request with the token, retried on TikTok's transient answers
    /// and once more after a renewal when the token is refused. Answers the
    /// raw response; an error status is mapped.
    pub fn send(&self, build: impl Fn() -> HttpRequest) -> Result<HttpResponse, CliError> {
        let mut renewed = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let token = self.access_token()?;
            let req = build()
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/json")
                .user_agent(BIN, env!("CARGO_PKG_VERSION"));
            let resp = block_on(self.transport.send(req))?;
            match resp.status {
                200..=299 => return Ok(resp),
                401 if !renewed && token_refused(&resp) => {
                    renewed = true;
                    self.renew(Some(&token))?;
                }
                429 | 500 | 502 | 503 | 504 if attempt < ATTEMPTS => {
                    let wait = resp
                        .retry_after(now() as i64)
                        .unwrap_or(Duration::from_secs(1 << attempt));
                    if wait > MAX_WAIT {
                        return Err(api_error(&resp));
                    }
                    (self.sleep)(wait);
                }
                _ => return Err(api_error(&resp)),
            }
        }
    }

    /// The `data` of a GET.
    pub fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, CliError> {
        let url = self.url(path);
        let resp = self.send(|| HttpRequest::get(url.clone()).query(query))?;
        data(&resp)
    }

    /// The `data` of a POST with a JSON body (or none, for `creator_info`).
    pub fn post_json(
        &self,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value, CliError> {
        let url = self.url(path);
        let text = body.map(Value::to_string);
        let resp = self.send(|| {
            let req = HttpRequest::new("POST", url.clone())
                .query(query)
                .header("Content-Type", "application/json; charset=UTF-8");
            match &text {
                Some(t) => req.body(t.clone()),
                None => req,
            }
        })?;
        data(&resp)
    }
}

/// Whether a 401 is TikTok refusing the token itself (renewing may fix
/// it), not a missing scope (renewing cannot).
fn token_refused(resp: &HttpResponse) -> bool {
    let v: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
    let code = error_code(&v);
    code.is_empty() || code == "access_token_invalid"
}

/// `error.code`, or the empty string.
fn error_code(v: &Value) -> String {
    v["error"]["code"]
        .as_str()
        .or_else(|| v["code"].as_str())
        .unwrap_or("")
        .to_string()
}

/// The `data` member of a successful answer. TikTok wraps every resource
/// answer in `{"data": …, "error": {"code", "message", "log_id"}}`, and
/// some refusals (a posting cap on `creator_info`) come with a 200, so
/// `error.code` decides, never the status alone.
pub fn data(resp: &HttpResponse) -> Result<Value, CliError> {
    let v: Value = serde_json::from_str(&resp.body).map_err(|_| {
        CliError::Upstream(format!(
            "TikTok answered {} with a body that is not JSON",
            resp.status
        ))
    })?;
    let code = error_code(&v);
    if !code.is_empty() && code != "ok" {
        return Err(error_from(resp.status, &v));
    }
    match v.get("data") {
        Some(d) => Ok(d.clone()),
        None if v.get("error").is_some() => Ok(Value::Null),
        None => Err(CliError::Upstream(
            "TikTok's answer has neither `data` nor `error`".into(),
        )),
    }
}

/// An error answer, mapped. The message quotes TikTok's code, message and
/// log id, never the rest of the body.
pub fn api_error(resp: &HttpResponse) -> CliError {
    let v: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
    let mut e = error_from(resp.status, &v);
    if resp.status == 429 || resp.status >= 500 {
        if let Some(w) = resp.retry_after(now() as i64) {
            e = e.with_remedy(format!("try again in {}s", w.as_secs()));
        }
    }
    e
}

pub fn printable(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn error_from(status: u16, v: &Value) -> CliError {
    let code = error_code(v);
    let message = v["error"]["message"]
        .as_str()
        .or_else(|| v["message"].as_str())
        .map(|m| printable(m, 200))
        .unwrap_or_default();
    let log_id = v["error"]["log_id"]
        .as_str()
        .or_else(|| v["error"]["logid"].as_str())
        .map(|l| printable(l, 64));
    let mut what = format!("TikTok answered {status}");
    let detail = [Some(printable(&code, 80)), Some(message)]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(": ");
    if !detail.is_empty() {
        what = format!("{what} ({detail})");
    }
    if let Some(l) = log_id.filter(|l| !l.is_empty()) {
        what = format!("{what} [log_id {l}]");
    }
    match code.as_str() {
        "access_token_invalid" => CliError::Auth(what)
            .because(Reason::CredentialRefused)
            .with_remedy(login_remedy()),
        "scope_not_authorized" | "scope_permission_missed" => CliError::Auth(what)
            .because(SCOPE_MISSING)
            .with_remedy(format!(
                "the sign-in lacks a scope this needs: add it to the app at \
                 developers.tiktok.com, then `{}`",
                crate::cmd("auth login")
            )),
        "spam_risk_too_many_posts" | "spam_risk_too_many_pending_share" => CliError::Upstream(what)
            .because(POSTING_REFUSED)
            .with_remedy(
                "TikTok's daily cap for this account is reached (about 15 direct posts, or 5 \
                     drafts waiting in the inbox, per 24 hours); post the waiting drafts or try \
                     tomorrow",
            ),
        "spam_risk_user_banned_from_posting" => CliError::Upstream(what)
            .because(POSTING_REFUSED)
            .with_remedy("TikTok does not let this account post now; check the TikTok app"),
        "reached_active_user_cap" => CliError::Upstream(what)
            .because(POSTING_REFUSED)
            .with_remedy("the app's daily cap of posting accounts is reached; try tomorrow"),
        "unaudited_client_can_only_post_to_private_accounts" => CliError::Upstream(what)
            .because(POSTING_REFUSED)
            .with_remedy(format!(
                "an app TikTok has not audited posts only to a private account, as \"only me\": \
                 set the account to private in the TikTok app, or send a draft instead \
                 (`{}`)",
                crate::cmd("posts create --draft")
            )),
        "privacy_level_option_mismatch" => CliError::Usage(what).with_remedy(format!(
            "pick a privacy level the account offers now (`{}` lists them)",
            crate::cmd("account")
        )),
        "invalid_publish_id" | "token_not_authorized_for_specified_publish_id" => {
            CliError::NotFound(what)
        }
        "rate_limit_exceeded" => CliError::Upstream(what),
        "invalid_param" | "invalid_params" | "invalid_file_upload" => {
            CliError::Upstream(what).because(Reason::BadRequest)
        }
        _ => match status {
            401 => CliError::Auth(what)
                .because(Reason::CredentialRefused)
                .with_remedy(login_remedy()),
            403 => CliError::Auth(what).because(Reason::Forbidden),
            404 => CliError::NotFound(what),
            400 => CliError::Upstream(what).because(Reason::BadRequest),
            _ => CliError::Upstream(what),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Entries;
    use pk_cli_auth::vault::{MemoryKeys, Vault};
    use pk_cli_secrets::Secret;
    use serde_json::json;
    use std::cell::Cell;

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
        let dir = std::env::temp_dir().join(format!("tiktok-client-{}", std::process::id()));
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
            let app = App {
                client_key: "awexamplekey0001".into(),
                client_secret: Secret::new("synthetic"),
            };
            Session::new(&net, &store, &lock, app, "https://api.example".into(), t)
        };
        for refused in [None, Some("theirs")] {
            store.set_session(&tokens("_000002", "theirs")).unwrap();
            let e = session(tokens("_000001", "ours"))
                .renew(refused)
                .unwrap_err();
            assert_eq!(e.reason(), Some(Reason::AccountMismatch), "{e}");
            assert_eq!(e.exit_code(), 3);
            assert_eq!(net.0.get(), 0, "no refresh token was sent");
        }

        store.set_session(&tokens("_000001", "ours")).unwrap();
        let ours = session(tokens("_000001", "ours"));
        ours.renew(None).unwrap();
        assert_eq!(net.0.get(), 1);
        for kept in [
            store.session().unwrap().unwrap(),
            ours.tokens.borrow().clone(),
        ] {
            assert_eq!(kept.access_token, "renewed");
            assert_eq!(open_id(&kept), Some("_000001"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/tiktok/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn errors_map_onto_exit_codes() {
        let e = api_error(&HttpResponse::new(
            401,
            fixture("error-access-token-invalid.json"),
        ));
        assert_eq!(e.exit_code(), 3);
        assert!(
            e.message().contains("access_token_invalid"),
            "{}",
            e.message()
        );
        assert!(e.message().contains("log_id"), "{}", e.message());
        let e = api_error(&HttpResponse::new(
            401,
            fixture("error-scope-not-authorized.json"),
        ));
        assert_eq!(e.exit_code(), 3);
        assert_eq!(e.reason(), Some(SCOPE_MISSING));
        let e = api_error(&HttpResponse::new(403, fixture("error-unaudited.json")));
        assert_eq!(e.exit_code(), 5);
        assert_eq!(e.reason(), Some(POSTING_REFUSED));
        assert!(e.remedy().unwrap().contains("--draft"));
        assert_eq!(api_error(&HttpResponse::new(404, "")).exit_code(), 4);
        assert_eq!(api_error(&HttpResponse::new(500, "<html>")).exit_code(), 5);
        let e = api_error(&HttpResponse::new(
            403,
            fixture("error-privacy-mismatch.json"),
        ));
        assert_eq!(e.exit_code(), 2);
    }

    #[test]
    fn a_cap_inside_a_200_is_an_error() {
        let ok = HttpResponse::new(200, fixture("creator-info.json"));
        assert!(data(&ok).unwrap()["creator_nickname"].is_string());
        let capped = HttpResponse::new(200, fixture("creator-info-capped.json"));
        let e = data(&capped).unwrap_err();
        assert_eq!(e.exit_code(), 5);
        assert_eq!(e.reason(), Some(POSTING_REFUSED));
        assert_eq!(
            data(&HttpResponse::new(200, "nope"))
                .unwrap_err()
                .exit_code(),
            5
        );
    }

    #[test]
    fn only_a_refused_token_is_worth_a_renewal() {
        assert!(token_refused(&HttpResponse::new(
            401,
            fixture("error-access-token-invalid.json")
        )));
        assert!(!token_refused(&HttpResponse::new(
            401,
            fixture("error-scope-not-authorized.json")
        )));
        assert!(token_refused(&HttpResponse::new(401, "")));
    }
}
