//! `tiktok auth login|status|logout|set-client|key`.

use std::cell::RefCell;
use std::io::Read;
use std::time::Duration;

use pk_cli_auth::oauth::{
    self as shared, AuthorizationCodeFlow, ClientAuth, ClientMetadata, LoopbackListener,
    OAuthClient, TokenSet,
};
use pk_cli_auth::refresh_lock::RefreshLock;
use pk_cli_auth::sign_out::SignOut;
use pk_cli_auth::vault::Held;
use pk_cli_config::profile::{ProfileName, StoredProfile};
use pk_cli_core::transport::{HttpRequest, Transport};
use pk_cli_core::{block_on, output, CliError, Reason};
use pk_cli_secrets::Secret;
use serde_json::{json, Value};

use super::{name_now, Ctx};
use crate::cli::{AuthCmd, LoginArgs, LogoutArgs, SetClientArgs, StatusArgs};
use crate::config::{check_client_key, Account, Config};
use crate::oauth::{self, Pkce};
use crate::social::{self, Endpoints, Social};
use crate::store::{Entries, Store};
use crate::{client, now, tiktok, BIN};

pub fn run(ctx: &Ctx, cmd: &AuthCmd) -> Result<(), CliError> {
    match cmd {
        AuthCmd::Login(a) => login(ctx, a),
        AuthCmd::Status(a) => status(ctx, a),
        AuthCmd::Logout(a) => logout(ctx, a),
        AuthCmd::SetClient(a) => set_client(ctx, a),
        AuthCmd::Key(a) => {
            let store = ctx.store()?;
            let code = store.vault().check_key(a)?.emit(ctx.json());
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
    }
}

fn login(ctx: &Ctx, a: &LoginArgs) -> Result<(), CliError> {
    if a.timeout == 0 {
        return Err(CliError::Usage(
            "--timeout must be at least 1 minute".into(),
        ));
    }
    if a.comments {
        return login_comments(ctx, a);
    }
    let cfg = ctx.config()?;
    let profile = ctx.profile()?;
    let scopes = match &a.scopes {
        Some(s) => tiktok::parse_scopes(s)?,
        None => cfg.scopes()?,
    };
    ctx.client_key(&cfg)?;
    let lock = ctx.lock()?;
    lock.before_signin()?;
    let store = ctx.profile_store()?;
    store.before_signin()?;
    let app = ctx.app(&cfg, &store)?;
    let hosts = ctx.hosts();

    let listener = LoopbackListener::bind_port(BIN, cfg.port())?;
    let redirect_uri = listener.redirect_uri();
    let pkce = Pkce::generate()?;
    let url = oauth::authorize_url(
        &hosts.authorize_url,
        &app.client_key,
        &scopes,
        &redirect_uri,
        &pkce,
    );
    let opened = !a.no_browser && shared::open_browser(&url);
    if opened {
        ctx.note(format!(
            "Sign in to TikTok in the browser and allow tiktok. Waiting up to {} minutes.",
            a.timeout
        ));
    } else {
        // The address carries no secret: PKCE keeps the code useless to
        // anyone but this process.
        eprintln!("Open this address to sign in:\n{url}");
    }
    let code = listener.wait_for_code_with(
        pkce.state.expose(),
        None,
        Duration::from_secs(a.timeout * 60),
        |reason| eprintln!("{reason}. Still waiting; press Ctrl-C to start again."),
    )?;

    let transport = pk_cli_http::BlockingTransport::new()?;
    let token_url = format!("{}{}", hosts.api, tiktok::TOKEN_PATH);
    let answer = oauth::exchange_code(&transport, &token_url, &app, &code, &redirect_uri, &pkce)?;
    let tokens = TokenSet::from_response(answer, now(), None);
    if tokens.refresh_token.is_none() {
        return Err(CliError::Upstream(
            "TikTok gave no refresh token, so the sign-in would last two hours".into(),
        )
        .with_remedy(format!("`{}` again", crate::cmd("auth login"))));
    }
    let granted = tokens.scope.clone().unwrap_or_default();

    // Read the account with the new token before storing it, so a sign-in
    // that cannot read even the basics is not kept.
    let user = user_info(&transport, &hosts.api, &tokens.access_token, &granted)?;
    let (name, acct) = NewSignIn {
        ctx,
        lock: &lock,
        store: &store,
        profile,
        kind: Kind::Posting,
        client_key: Some(&app.client_key),
    }
    .keep(&tokens, |acct| {
        acct.open_id =
            str_field(&user, "open_id").or_else(|| client::open_id(&tokens).map(str::to_string));
        acct.username = str_field(&user, "username");
        acct.display_name = str_field(&user, "display_name");
        acct.granted_scopes = Some(granted.clone());
    })?;

    let asked: Vec<&str> = scopes.split(',').collect();
    let not_granted: Vec<&str> = asked
        .iter()
        .copied()
        .filter(|s| !tiktok::granted(&granted, s))
        .collect();
    output::emit(
        ctx.json(),
        "auth-login",
        json!({
            "stored": true,
            "verified": true,
            "profile": name.as_str(),
            "open_id": acct.open_id,
            "username": acct.username,
            "display_name": acct.display_name,
            "scope": granted,
            "not_granted": not_granted,
            "expires_at": tokens.expires_at_rfc3339(),
            "refresh_expires_at": refresh_expires_at(&tokens),
        }),
        |v| {
            println!(
                "Signed in as {} ({}).",
                v["display_name"].as_str().unwrap_or("-"),
                v["username"]
                    .as_str()
                    .map(|u| format!("@{u}"))
                    .unwrap_or_else(|| "username not granted".into())
            );
            if let Some(m) = v["not_granted"].as_array().filter(|m| !m.is_empty()) {
                let names: Vec<&str> = m.iter().filter_map(Value::as_str).collect();
                println!(
                    "Not granted: {}. Sign in again and allow them, or add them to the app.",
                    names.join(", ")
                );
            }
        },
    );
    Ok(())
}

/// Which of a profile's two sign-ins.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Posting,
    Comments,
}

impl Kind {
    /// Its name in `auth-logout`.
    fn name(self) -> &'static str {
        match self {
            Kind::Posting => "posting",
            Kind::Comments => "comments",
        }
    }

    fn held(self, store: &Store) -> Result<Held<TokenSet>, CliError> {
        match self {
            Kind::Posting => store.held_session(),
            Kind::Comments => store.held_social_session(),
        }
    }

    fn set(self, store: &Store, tokens: &TokenSet) -> Result<(), CliError> {
        match self {
            Kind::Posting => store.set_session(tokens),
            Kind::Comments => store.set_social_session(tokens),
        }
    }

    fn delete(self, store: &Store) -> Result<bool, CliError> {
        match self {
            Kind::Posting => store.delete_session(),
            Kind::Comments => store.delete_social_session(),
        }
    }
}

/// A finished sign-in to keep: its tokens in the vault and its account in
/// the config, both or neither.
struct NewSignIn<'a> {
    ctx: &'a Ctx,
    lock: &'a RefreshLock,
    store: &'a Store,
    profile: &'a StoredProfile,
    kind: Kind,
    /// The app the tokens were issued to, for a posting sign-in.
    client_key: Option<&'a str>,
}

impl NewSignIn<'_> {
    /// What the sign-in relied on while it waited on a person: the profile,
    /// and the app.
    fn check(&self, cfg: &Config) -> Result<ProfileName, CliError> {
        let name = name_now(cfg, self.profile)?;
        if self.client_key.is_some() && cfg.client_key.as_deref() != self.client_key {
            return Err(CliError::Other(
                "the TikTok app was changed while this sign-in ran, so it was not kept".into(),
            )
            .with_remedy(format!("`{}` again", crate::cmd("auth login"))));
        }
        Ok(name)
    }

    /// Store `tokens` and `record` the account. When the account cannot be
    /// recorded, the sign-in stored before is put back, so a new account's
    /// tokens never sit beside the old one's details. Answers the name the
    /// profile has now.
    fn keep(
        &self,
        tokens: &TokenSet,
        record: impl FnOnce(&mut Account),
    ) -> Result<(ProfileName, Account), CliError> {
        let before = self.lock.store_signin(|| {
            self.check(&self.ctx.config()?)?;
            // One that is lost is what this sign-in replaces. A key that was
            // not given is an error: there may be a sign-in to put back.
            let before = match self.kind.held(self.store)? {
                Held::Is(tokens) => Some(tokens),
                Held::Nothing | Held::Lost(_) => None,
            };
            self.kind.set(self.store, tokens)?;
            Ok(before)
        })?;
        self.ctx
            .update_config(|cfg| {
                let name = self.check(cfg)?;
                let mut account = cfg.account(&name)?;
                record(&mut account);
                cfg.set_account(&name, &account)?;
                Ok((name, account))
            })
            .inspect_err(|_| {
                if let Err(e) = self.put_back(tokens, before.as_ref()) {
                    eprintln!(
                        "warning: the new sign-in is stored without its account's details, and \
                         the one before could not be put back ({}); run `{}`, then sign in again",
                        e.message(),
                        crate::cmd("auth logout")
                    );
                }
            })
    }

    /// Put `before` back, only while the entry still holds `ours`: another
    /// run may have signed in, signed out or renewed since.
    fn put_back(&self, ours: &TokenSet, before: Option<&TokenSet>) -> Result<(), CliError> {
        self.lock.hold(|| {
            let now = self.kind.held(self.store)?.into_result()?;
            if now.is_none_or(|t| t.access_token != ours.access_token) {
                return Ok(());
            }
            match before {
                Some(b) => self.kind.set(self.store, b),
                None => self.kind.delete(self.store).map(|_| ()),
            }
        })
    }
}

/// The comments sign-in: TikTok's Social MCP server, as a public client it
/// registers once (RFC 7591), PKCE and the loopback redirect.
fn login_comments(ctx: &Ctx, a: &LoginArgs) -> Result<(), CliError> {
    let port = ctx.config()?.port();
    let (_, acct) = ctx.account()?;
    let profile = ctx.profile()?;
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let lock = ctx.lock()?;
    lock.before_signin()?;
    let store = ctx.profile_store()?;
    store.before_signin()?;
    let endpoints = Endpoints::at(&ctx.hosts().social);
    let transport = pk_cli_http::BlockingTransport::new()?;
    let oauth_client = OAuthClient::new(&transport, BIN, env!("CARGO_PKG_VERSION"));

    let registered = acct
        .social_client_id
        .clone()
        .filter(|_| acct.social_redirect_uri.as_deref() == Some(redirect.as_str()));
    let client_id = match registered {
        Some(id) => id,
        None => {
            let metadata = ClientMetadata::native_public("tiktok-cli", vec![redirect.clone()])
                .software("tiktok-cli", env!("CARGO_PKG_VERSION"));
            let client = block_on(oauth_client.register(&endpoints.register, &metadata, None))?;
            let id = client.client_id.clone();
            // Kept at once: a sign-in that stops here reuses it next time.
            ctx.update_account(profile, |acct| {
                acct.social_client_id = Some(id.clone());
                acct.social_redirect_uri = Some(redirect.clone());
                Ok(())
            })?;
            id
        }
    };

    let pending = AuthorizationCodeFlow::new(BIN, &endpoints.authorize, &client_id)
        .port(port)
        .param("resource", &endpoints.mcp)
        .start()?;
    if pending.redirect_uri() != redirect {
        return Err(CliError::Other(format!(
            "the listener's redirect {} is not the registered {redirect}",
            pending.redirect_uri()
        )));
    }
    let opened = !a.no_browser && shared::open_browser(pending.url());
    if opened {
        ctx.note(format!(
            "Sign in to TikTok in the browser and allow tiktok to read and answer comments. \
             Waiting up to {} minutes.",
            a.timeout
        ));
    } else {
        eprintln!("Open this address to sign in:\n{}", pending.url());
    }
    let code = pending.wait_for_code_with(Duration::from_secs(a.timeout * 60), |reason| {
        eprintln!("{reason}. Still waiting; press Ctrl-C to start again.")
    })?;
    let request = pending
        .token_request(&code)
        .param("resource", &endpoints.mcp);
    let answer = block_on(oauth_client.token(
        &endpoints.token,
        &ClientAuth::public(client_id.clone()),
        &request,
    ))?;
    let tokens = TokenSet::from_response(answer, now(), None);

    // Read the tools with the new token before storing it: a sign-in that
    // cannot even list them is not kept.
    let offered: Vec<String> = {
        let check = Social::new(
            &transport,
            &store,
            &lock,
            endpoints.clone(),
            client_id.clone(),
            tokens.clone(),
        );
        check
            .tools()?
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect()
    };
    // The client with the scopes: the stored sign-in renews only with the
    // client it was issued to, and another sign-in may have registered one
    // while this waited on a person.
    let (name, _) = NewSignIn {
        ctx,
        lock: &lock,
        store: &store,
        profile,
        kind: Kind::Comments,
        client_key: None,
    }
    .keep(&tokens, |acct| {
        acct.social_client_id = Some(client_id.clone());
        acct.social_redirect_uri = Some(redirect.clone());
        acct.social_scopes = tokens.scope.clone();
    })?;

    let needed = [
        social::TOOL_POSTS,
        social::TOOL_COMMENTS,
        social::TOOL_REPLIES,
        social::TOOL_REPLY,
    ];
    let missing: Vec<&str> = needed
        .iter()
        .copied()
        .filter(|n| !offered.iter().any(|o| o == n))
        .collect();
    let granted = tokens.scope.clone().unwrap_or_default();
    let not_granted: Vec<&str> = [social::COMMENT_READ, social::COMMENT_MANAGE]
        .into_iter()
        .filter(|s| !granted.is_empty() && !tiktok::granted(&granted, s))
        .collect();
    output::emit(
        ctx.json(),
        "auth-login",
        json!({
            "stored": true,
            "verified": true,
            "profile": name.as_str(),
            "for": "comments",
            "scope": tokens.scope,
            "not_granted": not_granted,
            "tools_offered": offered.len(),
            "missing_tools": missing,
            "renewable": tokens.refresh_token.is_some(),
            "expires_at": tokens.expires_at_rfc3339(),
            "refresh_expires_at": refresh_expires_at(&tokens),
        }),
        |v| {
            println!("Signed in for comments.");
            if let Some(m) = v["missing_tools"].as_array().filter(|m| !m.is_empty()) {
                let names: Vec<&str> = m.iter().filter_map(Value::as_str).collect();
                println!(
                    "TikTok does not offer this account {}: comments may not work. A free \
                     TikTok for Business account, linked in the TikTok app, may add them.",
                    names.join(", ")
                );
            }
            if let Some(m) = v["not_granted"].as_array().filter(|m| !m.is_empty()) {
                let names: Vec<&str> = m.iter().filter_map(Value::as_str).collect();
                println!("Not granted: {}.", names.join(", "));
            }
            if v["renewable"] != true {
                println!("TikTok gave no refresh token: sign in again when it lapses.");
            }
        },
    );
    Ok(())
}

/// When the refresh token runs out, RFC 3339, from the sign-in's
/// `refresh_expires_in` (Login Kit) or `refresh_token_expires_in` (the
/// Social MCP server), kept in the token set's extra members.
fn refresh_expires_at(tokens: &TokenSet) -> Option<String> {
    let secs = ["refresh_expires_in", "refresh_token_expires_in"]
        .iter()
        .find_map(|k| tokens.extra.get(*k).and_then(Value::as_u64))?;
    Some(pk_cli_core::dates::fmt_rfc3339(
        tokens.obtained_at.saturating_add(secs) as i64,
    ))
}

fn str_field(v: &Value, name: &str) -> Option<String> {
    v.get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The fields of `/v2/user/info/` the granted scopes reach.
pub fn user_fields(granted: &str) -> String {
    let mut fields = vec!["open_id", "union_id", "avatar_url", "display_name"];
    if tiktok::granted(granted, "user.info.profile") {
        fields.extend([
            "username",
            "bio_description",
            "profile_deep_link",
            "is_verified",
        ]);
    }
    if tiktok::granted(granted, "user.info.stats") {
        fields.extend([
            "follower_count",
            "following_count",
            "likes_count",
            "video_count",
        ]);
    }
    fields.join(",")
}

/// `GET /v2/user/info/` with a token that is not stored yet.
fn user_info(
    transport: &impl Transport,
    api: &str,
    token: &str,
    granted: &str,
) -> Result<Value, CliError> {
    let req = HttpRequest::get(format!("{api}{}", tiktok::USER_INFO_PATH))
        .query(&[("fields", user_fields(granted))])
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .user_agent(BIN, env!("CARGO_PKG_VERSION"));
    let resp = block_on(transport.send(req))?;
    if !resp.is_success() {
        return Err(client::api_error(&resp));
    }
    let data = client::data(&resp)?;
    Ok(data.get("user").cloned().unwrap_or(Value::Null))
}

fn status(ctx: &Ctx, a: &StatusArgs) -> Result<(), CliError> {
    let cfg = ctx.config()?;
    let (profile, acct) = ctx.account()?;
    let store = ctx.profile_store()?;
    let stored = store.has_session()?;
    let social_stored = store.has_social_session()?;
    let mut v = json!({
        "required": true,
        "authenticated": stored || social_stored,
        "method": "browser-session",
        "profile": profile.as_str(),
        "username": acct.username,
        "account": acct.open_id,
        "display_name": acct.display_name,
        "credential_in_keychain": stored || social_stored,
        "client_configured": cfg.client_key.is_some(),
        "client_secret_stored": store.has_client_secret()?,
        "scope": acct.granted_scopes,
        "posting": {"signed_in": stored, "scope": acct.granted_scopes},
        "comments": {
            "signed_in": social_stored,
            "client_registered": acct.social_client_id.is_some(),
            "scope": acct.social_scopes,
        },
    });
    let mut code = 0;
    if a.check {
        // The posting sign-in is checked unless only comments are signed
        // in; then nothing stored is an error, as for any check.
        if stored || !social_stored {
            match check(ctx) {
                Ok(expires) => {
                    v["posting"]["session_valid"] = true.into();
                    v["posting"]["expires_at"] = expires.into();
                }
                // Not checked, and a new sign-in would need the same key.
                Err(e) if e.key_not_given() => return Err(e),
                Err(e) => {
                    v["posting"]["session_valid"] = false.into();
                    v["posting"]["error"] = e.to_json()["error"].clone();
                    code = e.exit_code();
                }
            }
        }
        if social_stored {
            match check_comments(ctx) {
                Ok(expires) => {
                    v["comments"]["session_valid"] = true.into();
                    v["comments"]["expires_at"] = expires.into();
                }
                Err(e) if e.key_not_given() => return Err(e),
                Err(e) => {
                    v["comments"]["session_valid"] = false.into();
                    v["comments"]["error"] = e.to_json()["error"].clone();
                    if code == 0 {
                        code = e.exit_code();
                    }
                }
            }
        }
        let any_valid =
            v["posting"]["session_valid"] == true || v["comments"]["session_valid"] == true;
        let first_error = [&v["posting"]["error"], &v["comments"]["error"]]
            .into_iter()
            .find(|e| !e.is_null())
            .cloned();
        v["session_valid"] = (code == 0).into();
        v["verified"] = (code == 0).into();
        v["authenticated"] = any_valid.into();
        if let Some(e) = first_error {
            if ctx.json() {
                eprintln!("error: {}", e["message"].as_str().unwrap_or("-"));
            }
            v["error"] = e;
        }
    }
    output::emit(ctx.json(), "auth-status", v, |v| {
        if v["posting"]["signed_in"] == true && v["posting"]["error"].is_null() {
            println!(
                "Posting: signed in as {} ({}).",
                v["display_name"].as_str().unwrap_or("-"),
                v["username"]
                    .as_str()
                    .map(|u| format!("@{u}"))
                    .unwrap_or_else(|| "-".into())
            );
        } else if let Some(m) = v["posting"]["error"]["message"].as_str() {
            println!("Posting: not usable: {m}");
        } else {
            println!("Posting: not signed in (`{}`).", crate::cmd("auth login"));
        }
        if v["comments"]["signed_in"] == true && v["comments"]["error"].is_null() {
            println!("Comments: signed in.");
        } else if let Some(m) = v["comments"]["error"]["message"].as_str() {
            println!("Comments: not usable: {m}");
        } else {
            println!(
                "Comments: not signed in (`{}`).",
                crate::cmd("auth login --comments")
            );
        }
        if v["client_configured"] != true || v["client_secret_stored"] != true {
            println!("The TikTok app for posting is not fully set (`{BIN} registration`).");
        }
    });
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// Renew if due and read the account: proof the sign-in works.
fn check(ctx: &Ctx) -> Result<Option<String>, CliError> {
    let parts = ctx.parts()?;
    let session = ctx.session(&parts)?;
    let granted = session.scopes().unwrap_or_default();
    session.get(tiktok::USER_INFO_PATH, &[("fields", user_fields(&granted))])?;
    Ok(session.expires_at())
}

/// Renew if due and list the server's tools: proof the comments sign-in
/// works.
fn check_comments(ctx: &Ctx) -> Result<Option<String>, CliError> {
    let parts = ctx.parts()?;
    let social = ctx.social(&parts)?;
    social.tools()?;
    Ok(social.expires_at())
}

/// What [`sign_out`] did.
#[derive(Clone, Debug, Default, PartialEq)]
struct Gone {
    removed: Vec<&'static str>,
    /// The sign-ins TikTok confirmed the end of, and those it did not: they are
    /// removed here and may still work there.
    revoked: Vec<&'static str>,
    not_revoked: Vec<&'static str>,
}

/// Asks TikTok to revoke one sign-in; whether it confirmed that.
type Revoke<'a> = &'a dyn Fn(Kind, &TokenSet) -> Result<bool, CliError>;

/// Remove the sign-ins `kinds` of the profile `store` is for and, with
/// `revoke`, end each at TikTok, in the order cli-common's `SignOut` keeps: one
/// that is stored while this runs is revoked too, and each once. Without
/// `revoke` no key is read.
fn sign_out(
    lock: &RefreshLock,
    store: &Store,
    kinds: &[Kind],
    revoke: Option<Revoke<'_>>,
) -> Result<Gone, CliError> {
    let gone = RefCell::new(Gone::default());
    let add = |list: &mut Vec<&'static str>, kind: Kind| {
        if !list.contains(&kind.name()) {
            list.push(kind.name());
        }
    };
    let read = || {
        let mut held = Vec::new();
        for &kind in kinds.iter().filter(|_| revoke.is_some()) {
            held.push(match kind.held(store)? {
                Held::Nothing => Held::Nothing,
                Held::Is(tokens) => Held::Is((kind, tokens)),
                Held::Lost(e) => {
                    add(&mut gone.borrow_mut().not_revoked, kind);
                    Held::Lost(e)
                }
            });
        }
        Ok(held)
    };
    let delete = || {
        let mut any = false;
        for &kind in kinds {
            if kind.delete(store)? {
                add(&mut gone.borrow_mut().removed, kind);
                any = true;
            }
        }
        Ok(any)
    };
    let end = |(kind, tokens): &(Kind, TokenSet)| {
        let done = revoke.map_or(Ok(false), |revoke| revoke(*kind, tokens));
        // Said at once, whatever fails later: no later run finds this sign-in.
        match &done {
            Ok(true) => {}
            Ok(false) => eprintln!(
                "warning: TikTok did not confirm that the {} sign-in is revoked",
                kind.name()
            ),
            Err(e) => eprintln!("warning: revoking the {} sign-in: {e}", kind.name()),
        }
        let ok = done.unwrap_or(false);
        let mut gone = gone.borrow_mut();
        match ok {
            true => add(&mut gone.revoked, *kind),
            false => add(&mut gone.not_revoked, *kind),
        }
        ok
    };
    SignOut {
        lock,
        read: &read,
        delete: &delete,
        // A renewal changes both tokens, and then the newer pair is tried too.
        same: &|a: &(Kind, TokenSet), b| a.0 == b.0 && a.1.access_token == b.1.access_token,
        end: &end,
    }
    .logout(None)
    .map_err(|e| {
        // One that is still stored is not lost: the next run revokes it.
        let mut gone = gone.borrow().clone();
        gone.not_revoked.retain(|kind| gone.removed.contains(kind));
        with_not_revoked(e, &gone.not_revoked)
    })?;
    let mut gone = gone.into_inner();
    let failed = gone.not_revoked.clone();
    gone.revoked.retain(|kind| !failed.contains(kind));
    Ok(gone)
}

/// A sign-in removed here that TikTok did not confirm the end of.
const NOT_REVOKED: Reason = Reason::Provider("not_revoked");
const NOT_REVOKED_REMEDY: &str = "remove the app in TikTok: Settings and privacy, Security & \
                                  permissions, the apps with access";

/// What to say of the sign-ins `kinds`, removed here and not confirmed revoked.
fn not_revoked_text(kinds: &[&str]) -> String {
    format!(
        "TikTok did not confirm that the {} sign-in is revoked; it is removed here and may still \
         work there",
        kinds.join(" and ")
    )
}

/// `e`, a later step's failure, saying too what TikTok did not revoke: running
/// the logout again finds nothing to revoke, and would not say it.
fn with_not_revoked(e: CliError, kinds: &[&str]) -> CliError {
    match kinds {
        [] => e,
        _ => e.with_note(format!(
            "also, {}: {NOT_REVOKED_REMEDY}",
            not_revoked_text(kinds)
        )),
    }
}

fn logout(ctx: &Ctx, a: &LogoutArgs) -> Result<(), CliError> {
    let cfg = ctx.config()?;
    let (_, acct) = ctx.account()?;
    let profile = ctx.profile()?;
    let store = ctx.profile_store()?;
    let lock = ctx.lock()?;
    let kinds: &[Kind] = match a.comments {
        true => &[Kind::Comments],
        false => &[Kind::Posting, Kind::Comments],
    };
    let Gone {
        removed,
        revoked,
        not_revoked,
    } = if a.revoke {
        let transport = pk_cli_http::BlockingTransport::new()?;
        // Read before anything goes: a key that was not given stops this. An
        // app that is not set, or whose secret is lost, cannot revoke, and must
        // not keep the sign-in here.
        let app = match !a.comments && store.has_session()? {
            true => Some(ctx.app(&cfg, &store)),
            false => None,
        };
        if let Some(Err(e)) = &app {
            if e.key_not_given() {
                return Err(e.clone());
            }
        }
        // The comments sign-in that `acct` names the client of.
        let first = match Kind::Comments.held(&store)? {
            Held::Is(tokens) => Some(tokens.access_token.clone()),
            Held::Nothing | Held::Lost(_) => None,
        };
        let revoke = |kind: Kind, tokens: &TokenSet| match kind {
            Kind::Posting => {
                // One stored since the first look: the app as it is now.
                let app = match &app {
                    Some(Ok(app)) => app,
                    _ => &ctx.app(&ctx.config()?, &store)?,
                };
                let url = format!("{}{}", ctx.hosts().api, tiktok::REVOKE_PATH);
                oauth::revoke(
                    &transport,
                    &url,
                    app,
                    &Secret::new(tokens.access_token.clone()),
                )
            }
            Kind::Comments => {
                // One stored since the first look: the client as it is now.
                let client = match first.as_deref() == Some(tokens.access_token.as_str()) {
                    true => acct.social_client_id.clone(),
                    false => ctx.account()?.1.social_client_id,
                };
                match (client, tokens.refresh_token()) {
                    (Some(client_id), Some(token)) => {
                        let url = Endpoints::at(&ctx.hosts().social).revoke;
                        oauth::revoke_public(&transport, &url, &client_id, &token)
                    }
                    _ => Ok(false),
                }
            }
        };
        sign_out(&lock, &store, kinds, Some(&revoke))?
    } else {
        sign_out(&lock, &store, kinds, None)?
    };
    let also = |e| with_not_revoked(e, &not_revoked);
    let vault = if a.forget {
        clear_vault(ctx, &lock, &store).map_err(also)?
    } else {
        VaultCleared::default()
    };
    let (name, _) = forget_account(ctx, &store, a).map_err(also)?;
    if a.forget && profile.legacy_credential().is_some() {
        let scrub = |path: std::path::PathBuf| crate::config::scrub_pre_profiles(&path);
        ctx.store_cfg.path().and_then(scrub).map_err(also)?;
    }
    let error = (!not_revoked.is_empty()).then(|| {
        CliError::Other(not_revoked_text(&not_revoked))
            .because(NOT_REVOKED)
            .with_remedy(NOT_REVOKED_REMEDY)
    });
    let mut dto = json!({
        "deleted": !removed.is_empty(),
        "removed": removed,
        "revoked": revoked,
        "not_revoked": not_revoked,
        "profile": name.as_str(),
        "forgot": a.forget,
        "entries_cleared": vault.entries,
        "vault_kept_for": vault.kept_for,
        "unadopted_sign_in_kept": vault.unadopted_kept,
        "unclaimed_entries_kept": vault.unclaimed,
    });
    if let Some(e) = &error {
        dto["error"] = e.to_json()["error"].clone();
    }
    output::emit(ctx.json(), "auth-logout", dto, |v| {
        let list = |k: &str| -> Vec<String> {
            v[k].as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        };
        let removed = list("removed");
        if removed.is_empty() {
            println!("No sign-in was stored.");
        } else {
            println!("Signed out: {}.", removed.join(" and "));
        }
        let revoked = list("revoked");
        if !revoked.is_empty() {
            println!("Revoked at TikTok: {}.", revoked.join(" and "));
        }
        let kept = list("vault_kept_for");
        let unadopted = v["unadopted_sign_in_kept"] == true;
        let unclaimed = v["unclaimed_entries_kept"].as_u64().unwrap_or(0);
        if a.forget && kept.is_empty() && !unadopted && unclaimed == 0 {
            println!("The client secret and the vault's key are removed too.");
        } else if a.forget {
            let mut holders = Vec::new();
            if !kept.is_empty() {
                holders.push(format!("profile(s) {}", kept.join(", ")));
            }
            if unadopted {
                holders.push(format!(
                    "the sign-in from before profiles (`{BIN} profiles adopt <NAME>` names \
                         it)"
                ));
            }
            if unclaimed > 0 {
                holders.push(format!(
                    "{unclaimed} sign-in file(s) that no profile names (`{BIN} profiles \
                         leftovers` lists them, and --remove deletes one; with the key lost, or \
                         for a file that does not decrypt, delete the files in {}, which removes \
                         every sign-in kept there)",
                    store.vault().dir().display()
                ));
            }
            println!(
                "The client secret and the vault's key are kept for {}.",
                holders.join(" and ")
            );
        }
    });
    if let Some(e) = error {
        eprintln!("error: {e}");
        std::process::exit(e.exit_code());
    }
    Ok(())
}

/// What `auth logout --forget` did with the vault.
#[derive(Default)]
struct VaultCleared {
    entries: usize,
    /// The profiles whose sign-ins kept it.
    kept_for: Vec<String>,
    /// A sign-in from before profiles that none has adopted kept it.
    unadopted_kept: bool,
    /// Entries that belong to no configured profile kept it: those of a
    /// profile an older version dropped, or of another `--config`.
    unclaimed: usize,
}

/// `--forget`, after the profile's own sign-ins went: clear the vault (the
/// client secret and its key) only when no other entry is left in it: a
/// profile's, this one's included if another run just stored one, one from
/// before profiles that no profile has adopted yet, or one nothing points
/// to. Entries are counted by their files, so no key is read.
///
/// The client secret is every profile's, so it goes last. The look, its
/// delete and the key's are one critical section, under the lock that every
/// sign-in, renewal, rename and `auth set-client` writes the vault under: no
/// entry can appear between them. `clear_if_empty` looks again under the
/// vault's own lock, so even a writer outside this one keeps its key.
fn clear_vault(ctx: &Ctx, lock: &RefreshLock, store: &Store) -> Result<VaultCleared, CliError> {
    lock.hold(|| {
        let cfg = ctx.config()?;
        let mut out = VaultCleared::default();
        let mut known = 0;
        for name in cfg.profiles.names() {
            let e = Entries::of(&cfg.profiles.stored(name)?)?;
            let held = store.sign_ins_at(&e)?;
            known += held;
            if held > 0 {
                out.kept_for.push(name.to_string());
            }
        }
        if cfg.profiles.legacy_owner().is_none() {
            let held = store.sign_ins_at(&Entries::before_profiles())?;
            known += held;
            out.unadopted_kept = held > 0;
        }
        let secret = usize::from(store.has_client_secret()?);
        let count = store.entry_count()?;
        out.unclaimed = count.saturating_sub(known + secret);
        if known == 0 && out.unclaimed == 0 {
            // A count below what is known to be there cannot say the secret
            // is the last entry: it stays, and so does the key.
            if count == secret {
                out.entries = usize::from(store.delete_client_secret()?);
            }
            if !store.vault().clear_if_empty()? {
                out.unclaimed = store.entry_count()?.max(1);
            }
        }
        Ok(out)
    })
}

/// Forget what a logout deleted the sign-ins of. The settings of a sign-in
/// stored since the deletes (the revoke and the lock may have waited) are
/// that sign-in's: kept. Looking for one reads no keychain item.
fn forget_account(
    ctx: &Ctx,
    store: &Store,
    a: &LogoutArgs,
) -> Result<(ProfileName, Account), CliError> {
    ctx.update_account(ctx.profile()?, |acct| {
        let (posting, comments) = (store.has_session()?, store.has_social_session()?);
        if a.forget && !posting && !comments {
            *acct = Account::default();
            return Ok(());
        }
        if !a.comments && !posting {
            acct.clear_posting();
        }
        if !comments {
            acct.clear_social();
        }
        Ok(())
    })
}

fn set_client(ctx: &Ctx, a: &SetClientArgs) -> Result<(), CliError> {
    if a.client_key.is_none() && !a.stdin {
        return Err(CliError::Usage(
            "give --client-key, --stdin (the client secret), or both".into(),
        ));
    }
    if let Some(k) = &a.client_key {
        check_client_key(k)?;
    }
    let store = ctx.store()?;
    let secret = if a.stdin {
        store.before_signin()?;
        Some(read_stdin_secret("client secret")?)
    } else {
        None
    };
    // The keychain first, outside the config's lock: it can prompt. Under the
    // lock a sign-in is stored under, so a `logout --forget` in another run
    // does not delete the secret as a leftover.
    if let Some(s) = &secret {
        ctx.lock()?.store_signin(|| store.set_client_secret(s))?;
    }
    let client_key = ctx.update_config(|cfg| {
        if let Some(k) = &a.client_key {
            cfg.client_key = Some(k.clone());
        }
        Ok(cfg.client_key.clone())
    })?;
    output::emit(
        ctx.json(),
        "auth-set-client",
        json!({"client_key": client_key, "secret_stored": secret.is_some(), "shared": true}),
        |v| {
            println!(
                "TikTok app {} set for every profile{}",
                v["client_key"].as_str().unwrap_or("-"),
                if secret.is_some() {
                    "; its client secret is in the Keychain vault"
                } else {
                    ""
                }
            )
        },
    );
    Ok(())
}

/// One secret from standard input, trimmed. Never echoed, never logged.
fn read_stdin_secret(what: &str) -> Result<Secret, CliError> {
    let mut s = String::new();
    std::io::stdin()
        .take(64 * 1024)
        .read_to_string(&mut s)
        .map_err(|e| CliError::Usage(format!("reading standard input: {e}")))?;
    let s = s.trim().to_string();
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return Err(
            CliError::Usage(format!("no {what} on standard input (one line, no spaces)"))
                .because(Reason::BadRequest),
        );
    }
    Ok(Secret::new(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pk_cli_auth::vault::{KeyStore, MemoryKeys, Refusal, Vault, KEY_ACCOUNT};
    use pk_cli_config::profile::ProfileArg;
    use pk_cli_config::ConfigStore;
    use pk_cli_core::CommonArgs;

    const APP: &str = "awexamplekey0001";

    /// Profile `work`, signed in for posting as `old.example`, with the app
    /// set; everything in a directory of the test's own.
    struct Fixture {
        dir: std::path::PathBuf,
        ctx: Ctx,
        lock: RefreshLock,
        store: Store,
        keys: std::sync::Arc<MemoryKeys>,
        work: StoredProfile,
    }

    fn fixture(name: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!("tiktok-auth-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let profile = ProfileArg::new(Some("work".into()));
        let mut ctx = Ctx::new(CommonArgs::default(), None, profile);
        ctx.store_cfg = ConfigStore::new(BIN)
            .with_override(Some(dir.join("config.json")))
            .with_lock_dir(&dir)
            .with_lock_wait(Duration::from_millis(500));
        let work = ProfileName::parse("work").unwrap();
        let work = ctx
            .update_config(|cfg| {
                cfg.set("client_key", APP)?;
                cfg.profiles.add(work.clone());
                let old = Account {
                    username: Some("old.example".into()),
                    social_scopes: Some("comment.list".into()),
                    ..Account::default()
                };
                cfg.set_account(&work, &old)?;
                cfg.profiles.stored(&work)
            })
            .unwrap();
        let keys = std::sync::Arc::new(MemoryKeys::new());
        let store = Store::with_vault(Vault::new(keys.clone(), dir.join("vault")))
            .for_profile(Entries::of(ctx.profile().unwrap()).unwrap());
        store.set_session(&tokens("old")).unwrap();
        Fixture {
            lock: RefreshLock::at(dir.join("token-refresh.lock")),
            dir,
            ctx,
            store,
            keys,
            work,
        }
    }

    fn tokens(access: &str) -> TokenSet {
        serde_json::from_value(json!({
            "access_token": access,
            "token_type": "Bearer",
            "refresh_token": "synthetic-refresh",
            "obtained_at": 1
        }))
        .unwrap()
    }

    impl Fixture {
        fn sign_in(&self, access: &str) -> Result<Account, CliError> {
            NewSignIn {
                ctx: &self.ctx,
                lock: &self.lock,
                store: &self.store,
                profile: &self.work,
                kind: Kind::Posting,
                client_key: Some(APP),
            }
            .keep(&tokens(access), |a| a.username = Some("new.example".into()))
            .map(|(_, account)| account)
        }

        fn stored(&self) -> Option<String> {
            self.store
                .session()
                .unwrap()
                .map(|t| t.access_token.clone())
        }

        fn username(&self) -> Option<String> {
            let cfg = self.ctx.config().unwrap();
            let name = cfg.profiles.holder(&self.work).unwrap();
            cfg.account(&name).unwrap().username
        }

        fn rename_away(&self) {
            let home = ProfileName::parse("home").unwrap();
            self.ctx
                .update_config(|cfg| cfg.profiles.rename(self.work.name(), &home))
                .unwrap();
        }

        /// Remove the profile, and add one of its name.
        fn replace(&self) {
            self.ctx
                .update_config(|cfg| {
                    let name = cfg.profiles.holder(&self.work)?;
                    cfg.profiles.remove(&name);
                    cfg.profiles.add(name);
                    Ok(())
                })
                .unwrap();
        }

        /// The vault as a process that has not read its key sees it.
        fn read_afresh(&mut self) {
            let vault = Vault::new(self.keys.clone(), self.dir.join("vault"));
            self.store = Store::with_vault(vault).for_profile(Entries::of(&self.work).unwrap());
        }

        /// The config's lock, held as another run would.
        fn hold_config(&self) -> std::fs::File {
            let file = std::fs::File::create(self.ctx.store_cfg.lock_path().unwrap()).unwrap();
            file.lock().unwrap();
            file
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn logout_args(forget: bool) -> LogoutArgs {
        LogoutArgs {
            revoke: false,
            comments: false,
            forget,
        }
    }

    #[test]
    fn a_sign_in_is_kept_with_its_account() {
        let f = fixture("login");
        f.sign_in("new").unwrap();
        assert_eq!(f.stored().as_deref(), Some("new"));
        assert_eq!(f.username().as_deref(), Some("new.example"));
    }

    #[test]
    fn a_sign_in_whose_account_is_not_recorded_puts_the_old_one_back() {
        let f = fixture("login-restore");
        let held = f.hold_config();
        assert_eq!(f.sign_in("new").unwrap_err().exit_code(), 5);
        assert_eq!(f.stored().as_deref(), Some("old"));
        // With none before, none is left.
        f.store.delete_session().unwrap();
        f.sign_in("new").unwrap_err();
        assert_eq!(f.stored(), None);
        drop(held);
        assert_eq!(f.username().as_deref(), Some("old.example"));
    }

    #[test]
    fn a_failed_sign_in_leaves_what_another_run_stored_since() {
        let f = fixture("login-other");
        let _held = f.hold_config();
        std::thread::scope(|scope| {
            let f = &f;
            scope.spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while f.stored().as_deref() != Some("new") {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the new sign-in was never seen in the vault"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                f.lock
                    .hold(|| f.store.set_session(&tokens("theirs")))
                    .unwrap();
            });
            f.sign_in("new").unwrap_err();
        });
        assert_eq!(f.stored().as_deref(), Some("theirs"));
    }

    #[test]
    fn a_sign_in_is_refused_when_its_profile_or_app_changed_meanwhile() {
        let f = fixture("login-app");
        f.ctx
            .update_config(|cfg| cfg.set("client_key", "awexamplekey0002"))
            .unwrap();
        assert_eq!(f.sign_in("new").unwrap_err().exit_code(), 1);
        assert_eq!(f.stored().as_deref(), Some("old"));

        let f = fixture("login-renamed");
        f.rename_away();
        f.sign_in("new").unwrap();
        assert_eq!(f.username().as_deref(), Some("new.example"));
        f.replace();
        assert_eq!(f.sign_in("newer").unwrap_err().exit_code(), 1);
        assert_eq!(f.stored().as_deref(), Some("new"));
    }

    /// A key that is not given stops a sign-in: the one it would replace may be
    /// fine. A stored one that does not read is replaced.
    #[test]
    fn a_sign_in_replaces_a_lost_one_and_stops_for_a_key_not_given() {
        let mut f = fixture("login-held");
        for how in Refusal::ALL {
            f.keys.refuse(how);
            f.read_afresh();
            assert!(f.store.before_signin().unwrap_err().key_not_given());
            assert!(f.sign_in("new").unwrap_err().key_not_given(), "{how:?}");
        }
        f.keys.reconnect();
        f.read_afresh();
        assert_eq!(f.stored().as_deref(), Some("old"));
        let entry = f.work.storage().entry(crate::store::SESSION);
        let junk = Secret::new("{nope");
        f.store.vault().put(&entry, &junk).unwrap();
        f.sign_in("new").unwrap();
        assert_eq!(f.stored().as_deref(), Some("new"));
    }

    /// `auth logout --revoke` that could not have the key changes nothing, and
    /// the same command does it later. Without `--revoke` no key is read.
    #[test]
    fn a_key_that_is_not_given_stops_a_revocation_alone() {
        let revoke = |_: Kind, _: &TokenSet| Ok(true);
        for how in Refusal::ALL {
            let mut f = fixture(&format!("revoke-{how:?}"));
            f.store.set_social_session(&tokens("social")).unwrap();
            f.keys.refuse(how);
            f.read_afresh();
            let both = [Kind::Posting, Kind::Comments];
            let out = |revoke| sign_out(&f.lock, &f.store, &both, revoke);
            assert!(out(Some(&revoke)).unwrap_err().key_not_given());
            assert!(f.store.has_session().unwrap() && f.store.has_social_session().unwrap());
            let gone = out(None).unwrap();
            assert_eq!(gone.removed, ["posting", "comments"]);
            assert!(gone.revoked.is_empty() && gone.not_revoked.is_empty());
        }
    }

    /// Each sign-in is revoked while it is still stored. One TikTok does not
    /// confirm, or that does not read, is removed all the same and said.
    #[test]
    fn what_is_not_revoked_is_removed_and_said() {
        let f = fixture("revoke");
        f.store.set_social_session(&tokens("social")).unwrap();
        let both = [Kind::Posting, Kind::Comments];
        let asked = RefCell::new(Vec::new());
        let revoke = |kind: Kind, t: &TokenSet| {
            assert!(f.store.has_session()? && f.store.has_social_session()?);
            asked.borrow_mut().push(t.access_token.clone());
            match kind {
                Kind::Posting => Ok(true),
                Kind::Comments => Err(CliError::Upstream("down".into())),
            }
        };
        let gone = sign_out(&f.lock, &f.store, &both, Some(&revoke)).unwrap();
        assert_eq!(*asked.borrow(), ["old", "social"]);
        assert_eq!(gone.removed, ["posting", "comments"]);
        assert_eq!(
            (gone.revoked, gone.not_revoked),
            (vec!["posting"], vec!["comments"])
        );

        f.store.set_session(&tokens("new")).unwrap();
        f.keys.forget();
        let mut f = f;
        f.read_afresh();
        let revoke = |_: Kind, _: &TokenSet| panic!("nothing reads");
        let gone = sign_out(&f.lock, &f.store, &both, Some(&revoke)).unwrap();
        assert_eq!(
            (gone.removed, gone.not_revoked),
            (vec!["posting"], vec!["posting"])
        );
        assert!(!f.store.has_session().unwrap());
    }

    /// One another run stores while the first is being revoked is revoked too.
    #[test]
    fn a_sign_in_stored_during_a_revocation_is_revoked_too() {
        let f = fixture("revoke-again");
        let asked = RefCell::new(Vec::new());
        let revoke = |_: Kind, t: &TokenSet| {
            if asked.borrow().is_empty() {
                f.store.set_session(&tokens("theirs"))?;
            }
            asked.borrow_mut().push(t.access_token.clone());
            Ok(true)
        };
        let gone = sign_out(&f.lock, &f.store, &[Kind::Posting], Some(&revoke)).unwrap();
        assert_eq!(*asked.borrow(), ["old", "theirs"]);
        assert_eq!(gone.revoked, ["posting"]);
        assert!(!f.store.has_session().unwrap());
    }

    #[test]
    fn a_logout_forgets_only_what_is_not_signed_in_again() {
        for forget in [false, true] {
            // Another run signed in between the deletes and the config.
            let f = fixture(&format!("logout-again-{forget}"));
            f.store.delete_session().unwrap();
            f.sign_in("theirs").unwrap();
            let args = logout_args(forget);
            if forget {
                let vault = clear_vault(&f.ctx, &f.lock, &f.store).unwrap();
                assert_eq!((vault.entries, vault.kept_for), (0, vec!["work".into()]));
            }
            let (_, left) = forget_account(&f.ctx, &f.store, &args).unwrap();
            assert_eq!(f.stored().as_deref(), Some("theirs"));
            assert_eq!(left.username.as_deref(), Some("new.example"));
            assert_eq!(left.social_scopes, None);

            // With nobody signed in again, the account goes.
            f.store.delete_session().unwrap();
            forget_account(&f.ctx, &f.store, &args).unwrap();
            assert_eq!(f.username(), None);
        }
    }

    #[test]
    fn a_forget_keeps_the_vault_while_any_entry_is_left() {
        let f = fixture("forget-unclaimed");
        let secret = Secret::new("synthetic-client-secret");
        f.store.set_client_secret(&secret).unwrap();
        // No profile names `home/session`.
        f.store.delete_session().unwrap();
        let stray = Secret::new("{}");
        f.store.vault().put("home/session", &stray).unwrap();
        let vault = clear_vault(&f.ctx, &f.lock, &f.store).unwrap();
        assert_eq!((vault.entries, vault.unclaimed), (0, 1));
        assert!(vault.kept_for.is_empty() && !vault.unadopted_kept);
        assert!(f.store.vault().contains("home/session").unwrap());
        assert!(f.store.has_client_secret().unwrap());
        assert!(f.keys.get(KEY_ACCOUNT).unwrap().is_some());
        // With only the app's secret left, it goes.
        f.store.vault().delete("home/session").unwrap();
        let vault = clear_vault(&f.ctx, &f.lock, &f.store).unwrap();
        assert_eq!((vault.entries, vault.unclaimed), (1, 0));
        assert!(!f.store.has_client_secret().unwrap());
        assert!(f.keys.get(KEY_ACCOUNT).unwrap().is_none());
    }

    #[test]
    fn a_logout_refuses_a_profile_replaced_meanwhile() {
        let f = fixture("logout-replaced");
        f.store.delete_session().unwrap();
        f.ctx.profile().unwrap();
        f.replace();
        let before = f.ctx.config().unwrap();
        let err = forget_account(&f.ctx, &f.store, &logout_args(true)).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(f.ctx.config().unwrap(), before);
    }

    #[test]
    fn a_forget_waits_for_a_sign_in_being_stored_and_keeps_the_vault() {
        let f = fixture("forget-wait");
        f.store.delete_session().unwrap();
        let (held, wait) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let f = &f;
            scope.spawn(move || {
                RefreshLock::at(f.lock.path())
                    .hold(|| {
                        held.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(400));
                        f.store.set_session(&tokens("theirs"))
                    })
                    .unwrap();
            });
            wait.recv().unwrap();
            let vault = clear_vault(&f.ctx, &f.lock, &f.store).unwrap();
            assert_eq!(vault.kept_for, ["work"]);
        });
        assert_eq!(f.stored().as_deref(), Some("theirs"));
    }

    #[test]
    fn user_fields_follow_the_granted_scopes() {
        let basic = user_fields("user.info.basic");
        assert!(basic.contains("display_name") && !basic.contains("username"));
        let all = user_fields("user.info.basic,user.info.profile,user.info.stats");
        assert!(all.contains("username") && all.contains("follower_count"));
    }

    #[test]
    fn the_refresh_lifetime_is_read_from_the_extra_members() {
        let t: TokenSet = serde_json::from_value(json!({
            "access_token": "act.synthetic",
            "token_type": "Bearer",
            "refresh_token": "rft.synthetic",
            "obtained_at": 1_800_000_000u64,
            "extra": {"refresh_expires_in": 86400, "open_id": "_000001"}
        }))
        .unwrap();
        assert_eq!(refresh_expires_at(&t).unwrap(), "2027-01-16T08:00:00Z");
    }
}
