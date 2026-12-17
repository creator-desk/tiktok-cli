//! The whole binary against the TikTok on 127.0.0.1 (`tests/support`): both
//! sign-ins through the loopback redirect, posting directly and as a draft
//! with the chunked upload, status, the post list, comments, unanswered
//! comments and a reply, renewal and logout. Offline; the vault's key is a
//! test file.

mod support;
mod support_bin;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command as StdCommand, Stdio};

use assert_cmd::Command;
use pk_cli_social::{
    Account, Comment, CommentReply, Document, Paged, Post, PostCreate, Unanswered,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use support::Mock;

/// The counts social/v1 emits as `null` when TikTok does not report them.
const COUNTS: [&str; 8] = [
    "views",
    "likes",
    "comments",
    "shares",
    "saves",
    "followers",
    "following",
    "posts",
];

/// A social/v1 document reads into the profile's type, as creator-portal
/// reads it, and writes back unchanged: a required field missing or an
/// optional one sent as `null` fails here. Nothing but a count is `null`,
/// TikTok's extras included. The messages name the schema only: the
/// documents carry account data, which a failing test would otherwise print.
fn conforms<T: Serialize + DeserializeOwned>(doc: &Value, schema: &'static str) -> T {
    let Ok(typed) = pk_cli_social::read::<T>(doc, schema) else {
        panic!("{schema} does not read as the profile's type");
    };
    let back = serde_json::to_value(&typed).unwrap();
    assert!(back == *doc, "{schema} does not write back unchanged");
    assert!(
        nulls_outside_counts(doc) == 0,
        "{schema} has a null outside the counts"
    );
    typed
}

fn nulls_outside_counts(v: &Value) -> usize {
    match v {
        Value::Object(m) => m
            .iter()
            .map(|(k, x)| {
                usize::from(x.is_null() && !COUNTS.contains(&k.as_str())) + nulls_outside_counts(x)
            })
            .sum(),
        Value::Array(a) => a.iter().map(nulls_outside_counts).sum(),
        _ => 0,
    }
}

const SERVICE: &str = "piekstra.tiktok.hermetic-tests";

/// The profile every test signs in as, unless it names another.
const PROFILE: &str = "work";

struct Env {
    mock: Mock,
    config: std::path::PathBuf,
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

impl Env {
    fn new() -> Env {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let config = std::env::temp_dir().join(format!(
            "tiktok-e2e-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&config);
        std::fs::create_dir_all(&config).unwrap();
        let env = Env {
            mock: Mock::start(),
            config,
        };
        env.tt()
            .args(["config", "set", "port", &free_port().to_string()])
            .assert()
            .success();
        env.tt()
            .args(["profiles", "add", PROFILE])
            .assert()
            .success();
        env
    }

    fn vars(&self) -> Vec<(&'static str, String)> {
        vec![
            ("TIKTOK_KEYCHAIN_SERVICE", SERVICE.into()),
            // The config's lock is under HOME whatever XDG_CONFIG_HOME says.
            ("HOME", self.config.join("home").display().to_string()),
            ("XDG_CONFIG_HOME", self.config.display().to_string()),
            ("TIKTOK_TEST_ROOT", self.mock.root.clone()),
        ]
    }

    /// Where what `work` keeps is stored.
    fn storage(&self) -> String {
        let path = self.config.join("tiktok").join("config.json");
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let name = &cfg["profiles"][PROFILE]["storage_name"];
        name.as_str().unwrap().to_string()
    }

    /// The vault entry of `work`'s posting sign-in.
    fn session_entry(&self) -> String {
        format!("{}/session", self.storage())
    }

    /// `tiktok --profile work`.
    fn tt(&self) -> Command {
        self.tt_as(PROFILE)
    }

    /// `tiktok --profile <profile>`.
    fn tt_as(&self, profile: &str) -> Command {
        let mut cmd = self.bare();
        cmd.args(["--profile", profile]);
        cmd
    }

    /// `tiktok` with no profile.
    fn bare(&self) -> Command {
        let mut cmd = support_bin::command();
        for (k, v) in self.vars() {
            cmd.env(k, v);
        }
        cmd.env_remove("TIKTOK_CONFIG");
        cmd
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.tt().args(args).arg("--json").assert().success();
        serde_json::from_slice(&out.get_output().stdout).unwrap()
    }

    fn json_as(&self, profile: &str, args: &[&str]) -> Value {
        let out = self
            .tt_as(profile)
            .args(args)
            .arg("--json")
            .assert()
            .success();
        serde_json::from_slice(&out.get_output().stdout).unwrap()
    }

    fn fails_as(&self, profile: &str, args: &[&str], code: i32) -> Value {
        let out = self
            .tt_as(profile)
            .args(args)
            .arg("--json")
            .assert()
            .code(code);
        serde_json::from_slice(&out.get_output().stdout).unwrap_or(Value::Null)
    }

    fn fails(&self, args: &[&str], code: i32) -> Value {
        let out = self.tt().args(args).arg("--json").assert().code(code);
        serde_json::from_slice(&out.get_output().stdout).unwrap_or(Value::Null)
    }

    /// `auth login [extra]`, answering TikTok's redirect the way the
    /// browser would: the printed address's `state`, and the code.
    fn sign_in(&self, extra: &[&str]) -> Value {
        self.sign_in_as(PROFILE, extra)
    }

    fn sign_in_as(&self, profile: &str, extra: &[&str]) -> Value {
        let mut cmd = StdCommand::new(support_bin::path());
        for (k, v) in self.vars() {
            cmd.env(k, v);
        }
        let mut child = cmd
            .args([
                "--profile",
                profile,
                "auth",
                "login",
                "--no-browser",
                "--json",
            ])
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut lines = BufReader::new(stderr).lines();
        let url = lines
            .by_ref()
            .map_while(Result::ok)
            .find(|l| l.starts_with("http"))
            .expect("the sign-in address on stderr");
        let query = url.split_once('?').unwrap().1;
        let param = |name: &str| {
            query
                .split('&')
                .find_map(|p| p.strip_prefix(&format!("{name}=")))
                .map(support::decode)
                .unwrap()
        };
        let redirect = param("redirect_uri");
        let state = param("state");
        let target = redirect.strip_prefix("http://").unwrap();
        let (host, path) = target.split_once('/').unwrap();
        let mut s = TcpStream::connect(host).unwrap();
        write!(
            s,
            "GET /{path}?code={}&state={state} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n",
            support::CODE
        )
        .unwrap();
        let mut page = String::new();
        let _ = s.read_to_string(&mut page);
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "login failed: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn with_client(self) -> Env {
        // The app is shared by every profile: no --profile.
        self.bare()
            .args([
                "auth",
                "set-client",
                "--client-key",
                "awexamplekey0001",
                "--stdin",
            ])
            .write_stdin("synthetic-client-secret\n")
            .assert()
            .success();
        self
    }

    fn signed_in() -> Env {
        let env = Env::new().with_client();
        let login = env.sign_in(&[]);
        assert_eq!(login["schema"], "auth-login/v1");
        env
    }

    fn video(&self, bytes: usize) -> std::path::PathBuf {
        let p = self.config.join(format!("clip-{bytes}.mp4"));
        let mut data = vec![0u8; bytes];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        std::fs::write(&p, data).unwrap();
        p
    }
}

#[test]
fn a_sign_in_stores_the_session_and_the_account() {
    let env = Env::signed_in();
    let status = env.json(&["auth", "status", "--check"]);
    assert_eq!(status["authenticated"], true);
    assert_eq!(status["posting"]["session_valid"], true);
    assert_eq!(status["username"], "pixel.example");
    assert_eq!(status["comments"]["signed_in"], false);
    let account = env.json(&["account"]);
    assert_eq!(account["schema"], "account/v1");
    assert_eq!(account["handle"], "pixel.example");
    assert_eq!(account["followers"], 120);
    assert_eq!(account["posting"]["can_post"], true);
    conforms::<Document<Account>>(&account, "account/v1");
    let accounts = env.json(&["accounts", "list"]);
    let accounts: Paged<Account> = conforms(&accounts, "account-list/v1");
    assert_eq!(accounts.items.len(), 1);
}

#[test]
fn a_direct_post_uploads_in_chunks_and_reports_the_post() {
    let env = Env::signed_in();
    let video = env.video(70_000_000);
    let video = video.to_str().unwrap();
    let post = env.json(&[
        "posts",
        "create",
        video,
        "--caption",
        "Aurora #pixelart",
        "--privacy",
        "everyone",
        "--allow-comment",
        "--force",
    ]);
    let created: PostCreate = conforms(&post, "post-create/v1");
    assert_eq!(
        (created.status.as_str(), created.dry_run),
        ("published", false)
    );
    assert_eq!(post["id"], "7000000000000000001");
    assert_eq!(
        post["url"],
        "https://www.tiktok.com/@pixel.example/video/7000000000000000001"
    );
    let ranges = env.mock.state.lock().unwrap().ranges.clone();
    assert_eq!(ranges.len(), 7, "{ranges:?}");
    assert_eq!(ranges[0], "bytes 0-9999999/70000000");
    assert_eq!(
        ranges[6],
        format!("bytes {}-{}/{}", 60_000_000, 70_000_000 - 1, 70_000_000)
    );
    let bodies = env.mock.state.lock().unwrap().bodies.clone();
    let (_, init) = bodies
        .iter()
        .find(|(l, _)| l.ends_with("/v2/post/publish/video/init/"))
        .unwrap();
    assert_eq!(init["post_info"]["title"], "Aurora #pixelart");
    assert_eq!(init["post_info"]["privacy_level"], "PUBLIC_TO_EVERYONE");
    assert_eq!(init["source_info"]["total_chunk_count"], 7);

    // The same file again is refused unless --again.
    let e = env.fails(
        &[
            "posts",
            "create",
            video,
            "--caption",
            "x",
            "--privacy",
            "everyone",
            "--force",
        ],
        2,
    );
    assert!(e["error"]["message"].as_str().unwrap().contains("--again"));
    let status = env.json(&["posts", "status", "--video", video]);
    assert_eq!(status["status"], "published");
    conforms::<PostCreate>(&status, "post-create/v1");
}

#[test]
fn a_draft_goes_to_the_inbox_without_a_caption() {
    let env = Env::signed_in();
    let video = env.video(1_000_000);
    let post = env.json(&[
        "posts",
        "create",
        video.to_str().unwrap(),
        "--caption",
        "Snow #pixelart",
        "--draft",
        "--force",
    ]);
    assert_eq!(post["status"], "draft");
    conforms::<PostCreate>(&post, "post-create/v1");
    assert_eq!(post["mode"], "draft");
    assert_eq!(post["caption"], "Snow #pixelart");
    let bodies = env.mock.state.lock().unwrap().bodies.clone();
    let (_, init) = bodies
        .iter()
        .find(|(l, _)| l.ends_with("/inbox/video/init/"))
        .unwrap();
    assert!(init.get("post_info").is_none());
    assert_eq!(init["source_info"]["total_chunk_count"], 1);
}

#[test]
fn a_dry_run_reads_but_sends_nothing() {
    let env = Env::signed_in();
    let video = env.video(1_000_000);
    let plan = env.json(&[
        "posts",
        "create",
        video.to_str().unwrap(),
        "--caption",
        "x",
        "--privacy",
        "only-me",
        "--dry-run",
    ]);
    let plan: PostCreate = conforms(&plan, "post-create/v1");
    assert_eq!((plan.status.as_str(), plan.dry_run), ("dry_run", true));
    // The account it would post to, as TikTok names it.
    assert!(plan.extra["creator_nickname"].is_string());
    assert!(!env
        .mock
        .requests()
        .iter()
        .any(|r| r.contains("/video/init/") || r.starts_with("PUT")));
}

#[test]
fn a_capped_account_is_refused_before_any_upload() {
    let env = Env::signed_in();
    env.mock.state.lock().unwrap().capped = true;
    let video = env.video(1_000_000);
    let e = env.fails(
        &[
            "posts",
            "create",
            video.to_str().unwrap(),
            "--privacy",
            "only-me",
            "--force",
        ],
        5,
    );
    assert_eq!(e["error"]["reason"], "posting_refused");
    assert!(!env.mock.requests().iter().any(|r| r.starts_with("PUT")));
}

#[test]
fn posts_list_in_the_shared_shape_with_the_public_only_warning() {
    let env = Env::signed_in();
    let list = env.json(&["posts", "list"]);
    conforms::<Paged<Post>>(&list, "post-list/v1");
    let first = &list["items"][0];
    assert_eq!(first["platform"], "tiktok");
    assert_eq!(first["views"], 1200);
    assert!(first["saves"].is_null());
    assert_eq!(list["warnings"][0]["code"], "public-only");
    let since = env.json(&["posts", "list", "--since", "2027-01-15"]);
    assert_eq!(since["items"].as_array().unwrap().len(), 1);
    let one = env.json(&["posts", "get", "7000000000000000002"]);
    conforms::<Document<Post>>(&one, "post/v1");
    assert_eq!(one["id"], "7000000000000000002");
    env.fails(&["posts", "get", "7000000000000000009"], 4);
}

#[test]
fn an_expired_token_is_renewed_once_and_stored() {
    let env = Env::signed_in();
    env.mock.expire_access();
    let list = env.json(&["posts", "list"]);
    assert_eq!(list["items"].as_array().unwrap().len(), 2);
    assert_eq!(env.mock.state.lock().unwrap().grants, 2);
    env.json(&["posts", "list"]);
    assert_eq!(
        env.mock.state.lock().unwrap().grants,
        2,
        "the renewal was stored"
    );
}

#[test]
fn a_refused_refresh_is_exit_3_with_the_sign_in_remedy() {
    let env = Env::signed_in();
    env.mock.expire_access();
    env.mock.state.lock().unwrap().refresh_revoked = true;
    let e = env.fails(&["posts", "list"], 3);
    assert!(e["error"]["remedy"]
        .as_str()
        .unwrap()
        .contains("auth login"));
}

fn comments_signed_in() -> Env {
    let env = Env::new();
    let login = env.sign_in(&["--comments"]);
    assert_eq!(login["for"], "comments");
    assert_eq!(login["missing_tools"].as_array().unwrap().len(), 0);
    env
}

#[test]
fn comments_need_their_own_sign_in() {
    let env = Env::signed_in();
    let e = env.fails(&["comments", "unanswered"], 3);
    assert!(e["error"]["remedy"]
        .as_str()
        .unwrap()
        .contains("--comments"));
}

#[test]
fn comments_list_threads_in_the_shared_shape() {
    let env = comments_signed_in();
    let list = env.json(&["comments", "list", "7000000000000000001"]);
    conforms::<Paged<Comment>>(&list, "comment-list/v1");
    let first = &list["items"][0];
    assert_eq!(first["platform"], "tiktok");
    assert_eq!(first["post_id"], "7000000000000000001");
    assert_eq!(first["answered"], true);
    assert_eq!(first["our_reply"]["comment_id"], "7100000000000000002");
    assert_eq!(first["we_liked"], true);
    assert_eq!(first["replies"][0]["yours"], true);
    assert_eq!(list["items"][1]["answered"], false);
    // Every tool call named the account the sign-in gave.
    for (_, args) in env.mock.calls() {
        assert_eq!(args["business_id"], support::SOCIAL_OPEN_ID);
    }
}

#[test]
fn unanswered_then_reply_then_nothing_waits() {
    let env = comments_signed_in();
    let waiting = env.json(&["comments", "unanswered"]);
    conforms::<Unanswered>(&waiting, "comment-unanswered/v1");
    assert_eq!(waiting["posts_checked"], 2);
    let items = waiting["unanswered"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["comment_id"], "7100000000000000003");
    assert_eq!(items[0]["author"], "Second Viewer");
    // The post with no comments was not read.
    assert!(!env.mock.calls().iter().any(
        |(n, a)| n == "account_user_comment_list_get" && a["video_id"] == "7000000000000000002"
    ));

    let dry = env.json(&[
        "comments",
        "reply",
        "7000000000000000001",
        "7100000000000000003",
        "Snow is next week.",
        "--dry-run",
    ]);
    assert_eq!(dry["dry_run"], true);
    conforms::<CommentReply>(&dry, "comment-reply/v1");
    assert!(env.mock.state.lock().unwrap().created.is_empty());

    // Non-interactive without --force: exit 6, nothing sent.
    env.tt()
        .args([
            "comments",
            "reply",
            "7100000000000000003",
            "Snow is next week.",
            "--post",
            "7000000000000000001",
            "--json",
        ])
        .assert()
        .code(6);
    assert!(env.mock.state.lock().unwrap().created.is_empty());

    let sent = env.json(&[
        "comments",
        "reply",
        "7100000000000000003",
        "Snow is next week.",
        "--post",
        "7000000000000000001",
        "--force",
    ]);
    conforms::<CommentReply>(&sent, "comment-reply/v1");
    assert_eq!(sent["reply_id"], "7100000000000000100");
    assert_eq!(sent["verified"], true);
    let after = env.json(&["comments", "unanswered"]);
    assert_eq!(after["unanswered"].as_array().unwrap().len(), 0);

    // The same reply again is not sent twice.
    let again = env.json(&[
        "comments",
        "reply",
        "7000000000000000001",
        "7100000000000000003",
        "Snow is next week.",
        "--force",
    ]);
    assert_eq!(again["already"], true);
    conforms::<CommentReply>(&again, "comment-reply/v1");
    assert_eq!(env.mock.state.lock().unwrap().created.len(), 1);
}

#[test]
fn a_reply_to_a_comment_not_on_our_post_is_not_found() {
    let env = comments_signed_in();
    env.fails(
        &[
            "comments",
            "reply",
            "7000000000000000001",
            "7100000000000000009",
            "hi",
            "--force",
        ],
        4,
    );
    assert!(env.mock.state.lock().unwrap().created.is_empty());
}

#[test]
fn social_call_passes_reads_only() {
    let env = comments_signed_in();
    let tools = env.json(&["social", "tools"]);
    assert_eq!(tools["schema"], "social-tools/v1");
    env.fails(
        &[
            "social",
            "call",
            "account_user_comment_like_update",
            "--data",
            "{}",
        ],
        2,
    );
    assert!(!env
        .mock
        .calls()
        .iter()
        .any(|(n, _)| n == "account_user_comment_like_update"));
}

#[test]
fn logout_comments_keeps_the_posting_sign_in() {
    let env = Env::signed_in();
    env.sign_in(&["--comments"]);
    let out = env.json(&["auth", "logout", "--comments"]);
    assert_eq!(out["removed"], serde_json::json!(["comments"]));
    let status = env.json(&["auth", "status"]);
    assert_eq!(status["posting"]["signed_in"], true);
    assert_eq!(status["comments"]["signed_in"], false);
    let all = env.json(&["auth", "logout"]);
    assert_eq!(all["removed"], serde_json::json!(["posting"]));
    env.fails(&["posts", "list"], 3);
}

#[test]
fn profiles_keep_their_sign_ins_apart() {
    let env = Env::signed_in();
    env.bare()
        .args(["profiles", "add", "home"])
        .assert()
        .success();
    // The other profile is not signed in: the app is shared, the sign-in
    // is not.
    let status = env.json_as("home", &["auth", "status"]);
    assert_eq!(status["profile"], "home");
    assert_eq!(status["posting"]["signed_in"], false);
    assert_eq!(status["client_secret_stored"], true);
    let err = env.fails_as("home", &["account"], 3);
    assert!(err["error"]["remedy"]
        .as_str()
        .unwrap()
        .contains("tiktok --profile home auth login"));
    // Signing out one leaves the other signed in, and --forget on it keeps
    // the vault for the other.
    let out = env.json_as("home", &["auth", "logout", "--forget"]);
    assert_eq!(out["vault_kept_for"], serde_json::json!(["work"]));
    let status = env.json(&["auth", "status", "--check"]);
    assert_eq!(status["posting"]["session_valid"], true);
    // Renamed, the profile keeps its sign-in.
    env.bare()
        .args(["profiles", "rename", "work", "studio"])
        .assert()
        .success();
    let status = env.json_as("studio", &["auth", "status", "--check"]);
    assert_eq!(status["posting"]["session_valid"], true);
    assert_eq!(status["username"], "pixel.example");
    env.fails(&["auth", "status"], 2);
}

/// Turn the signed-in profile `work` into what the version without profiles
/// left: the sign-in in the bare `session` entry, the account at the top
/// level of the config, no profiles.
fn lay_out_0_1(env: &Env) {
    let vault = tiktok::store::test_vault(&env.config.join("tiktok").join("vault"));
    let entry = env.session_entry();
    let session = vault.get(&entry).unwrap().unwrap();
    vault.put("session", &session).unwrap();
    vault.delete(&entry).unwrap();
    edit_config(env, |top| {
        let mut account = top["profiles"]["work"].as_object().unwrap().clone();
        account.remove("storage_name").unwrap();
        top.remove("profiles");
        top.remove("config_version");
        top.extend(account);
    });
}

/// The `sh` blocks under "Rolling back to 0.1" in CHANGELOG.md: the way back
/// to 0.1, then the way to 0.2 again.
fn rollback_steps() -> Vec<String> {
    let text =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/CHANGELOG.md")).unwrap();
    let section = text.split_once("### Rolling back to 0.1").unwrap().1;
    let section = section.split_once("\n### ").unwrap().0;
    section
        .split("```sh")
        .skip(1)
        .map(|block| block.split_once("```").unwrap().0.to_string())
        .collect()
}

#[cfg(unix)]
#[test]
fn the_rollback_steps_lead_to_0_1_and_back_to_every_profile() {
    use tiktok::history::{file_sha256, History, Record};
    let steps = rollback_steps();
    assert_eq!(steps.len(), 2);
    // 0.1's sign-in adopted as `home`, and `work` added and signed in since.
    let env = Env::signed_in();
    lay_out_0_1(&env);
    let dir = env.config.join("tiktok");
    let read = |name: &str| -> Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join(name)).unwrap()).unwrap()
    };
    let of_0_1 = read("config.json");
    for args in [["profiles", "adopt", "home"], ["profiles", "add", "work"]] {
        env.bare().args(args).assert().success();
    }
    env.sign_in_as("work", &[]);
    let posted = env.video(1_000);
    let post = |video: &std::path::Path| {
        let video = video.to_str().unwrap().to_string();
        [
            "posts".into(),
            "create".into(),
            video,
            "--draft".into(),
            "--force".into(),
        ]
    };
    let post_args = post(&posted);
    env.json_as("work", &post_args.each_ref().map(String::as_str));
    let of_0_2 = read("config.json");

    // The steps as written, with ~/.config/tiktok the test's directory.
    let home = env.config.join("shell-home");
    std::fs::create_dir_all(home.join(".config")).unwrap();
    std::os::unix::fs::symlink(&dir, home.join(".config/tiktok")).unwrap();
    // Nothing else is in their environment: a command added to a block can
    // reach neither an installed tiktok nor the real config.
    let sh = |script: &str| {
        let out = StdCommand::new("/bin/sh")
            .args(["-c", script])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        (out.status.success(), stderr)
    };
    let files = || {
        let mut all: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_file())
            .map(|p| (p.clone(), std::fs::read(p).unwrap()))
            .collect();
        all.sort();
        all
    };
    // Each block works once; run again, it stops and changes nothing.
    let run = |script: &str| {
        let (ok, stderr) = sh(script);
        assert!(ok, "{script}\n{stderr}");
        let after = files();
        let (ok, stderr) = sh(script);
        assert!(!ok, "ran twice: {script}\n{stderr}");
        assert_eq!(files(), after, "{script}");
    };
    run(&steps[0]);
    assert_eq!(read("config.json"), of_0_1);
    assert_eq!(read("config.json.profiles"), of_0_2);
    let vault = tiktok::store::test_vault(&dir.join("vault"));
    assert!(vault.contains("session").unwrap());

    // 0.1 changes a setting, and posts.
    edit_config(&env, |top| {
        top.insert("port".into(), 53_701.into());
    });
    let by_0_1 = read("config.json");
    let posted_by_0_1 = env.video(2_000);
    History::before_profiles(&dir.join("config.json"))
        .put(&Record {
            publish_id: "v_inbox_file~v2.9".into(),
            sha256: file_sha256(&posted_by_0_1).unwrap(),
            status: "draft".into(),
            ..Record::default()
        })
        .unwrap();

    run(&steps[1]);
    assert!(!dir.join("config.json.profiles").exists());
    assert_eq!(read("config.json"), of_0_2);
    for profile in ["home", "work"] {
        let status = env.json_as(profile, &["auth", "status", "--check"]);
        assert_eq!(status["posting"]["session_valid"], true, "{profile}");
        assert_eq!(status["username"], "pixel.example", "{profile}");
        assert_eq!(
            env.json_as(profile, &["account"])["handle"],
            "pixel.example"
        );
    }
    // Each has its own history, `home` with what 0.1 posted.
    env.fails_as("work", &post_args.each_ref().map(String::as_str), 2);
    let by_home = post(&posted_by_0_1);
    env.fails_as("home", &by_home.each_ref().map(String::as_str), 2);
    // The marker is back: adopting again changes nothing.
    let out = env
        .bare()
        .args(["profiles", "adopt", "home", "--json"])
        .assert()
        .success();
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["action"], "unchanged");
    // Another rollback restores 0.1's latest, also after 0.2 writes.
    env.bare()
        .args(["config", "set", "port", &free_port().to_string()])
        .assert()
        .success();
    assert_eq!(read("config.json.pre-profiles"), by_0_1);

    // With no copy of 0.1's, the config is saved and left for 0.1, and the
    // way back is the same.
    std::fs::remove_file(dir.join("config.json.pre-profiles")).unwrap();
    let started_by_0_2 = read("config.json");
    for _ in 0..2 {
        let (ok, stderr) = sh(&steps[0]);
        assert!(!ok, "{stderr}");
        assert_eq!(read("config.json"), started_by_0_2);
        assert_eq!(read("config.json.profiles"), started_by_0_2);
    }
    // 0.1 wrote nothing: 0.2's file is not kept as 0.1's.
    run(&steps[1]);
    assert_eq!(read("config.json"), started_by_0_2);
    assert!(!dir.join("config.json.pre-profiles").exists());
    // 0.1 wrote its own: that one is.
    assert!(!sh(&steps[0]).0);
    std::fs::write(dir.join("config.json"), by_0_1.to_string()).unwrap();
    run(&steps[1]);
    assert_eq!(read("config.json"), started_by_0_2);
    assert_eq!(read("config.json.pre-profiles"), by_0_1);
}

#[test]
fn adopt_names_the_sign_in_from_before_profiles() {
    let env = Env::signed_in();
    lay_out_0_1(&env);
    let vault = tiktok::store::test_vault(&env.config.join("tiktok").join("vault"));
    let path = env.config.join("tiktok").join("config.json");

    let out = env
        .bare()
        .args(["profiles", "adopt", "home", "--json"])
        .assert()
        .success();
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["action"], "adopted");
    let status = env.json_as("home", &["auth", "status", "--check"]);
    assert_eq!(status["posting"]["session_valid"], true);
    assert_eq!(status["username"], "pixel.example");
    assert_eq!(env.json_as("home", &["account"])["handle"], "pixel.example");
    // The entry stayed where it was.
    assert!(vault.contains("session").unwrap());
    assert_eq!(vault.names().unwrap(), ["client-secret", "session"]);
    // Adopting again changes nothing; under another name it is refused.
    let v: Value = serde_json::from_slice(
        &env.bare()
            .args(["profiles", "adopt", "home", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(v["action"], "unchanged");
    env.bare()
        .args(["profiles", "adopt", "other", "--json"])
        .assert()
        .code(2);

    // Forgetting it takes the account out of the rollback copy too.
    let copy = path.with_file_name("config.json.pre-profiles");
    assert!(std::fs::read_to_string(&copy)
        .unwrap()
        .contains("pixel.example"));
    env.json_as("home", &["auth", "logout", "--forget"]);
    let left = std::fs::read_to_string(&copy).unwrap();
    assert!(left.contains("awexamplekey0001"));
    assert!(!left.contains("pixel.example") && !left.contains("open_id"));
}

#[test]
fn forget_keeps_a_sign_in_from_before_profiles_no_profile_adopted() {
    let env = Env::signed_in();
    // A 0.1 sign-in, not adopted yet, beside the new profile's.
    let vault = tiktok::store::test_vault(&env.config.join("tiktok").join("vault"));
    let entry = env.session_entry();
    let session = vault.get(&entry).unwrap().unwrap();
    vault.put("session", &session).unwrap();

    let out = env.json(&["auth", "logout", "--forget"]);
    assert_eq!(out["unadopted_sign_in_kept"], true);
    assert_eq!(out["entries_cleared"], 0);
    assert!(!vault.contains(&entry).unwrap());
    // The earlier sign-in and the app's secret are still there, and adopting
    // it works.
    assert!(vault.contains("session").unwrap());
    assert!(vault.contains("client-secret").unwrap());
    env.bare()
        .args(["profiles", "adopt", "home"])
        .assert()
        .success();
    let status = env.json_as("home", &["auth", "status", "--check"]);
    assert_eq!(status["posting"]["session_valid"], true);

    // Once nothing else holds a sign-in, --forget clears the vault.
    env.bare()
        .args(["profiles", "remove", "work", "--force"])
        .assert()
        .success();
    let out = env.json_as("home", &["auth", "logout", "--forget"]);
    assert_eq!(out["unadopted_sign_in_kept"], false);
    assert_eq!(out["vault_kept_for"], serde_json::json!([]));
    assert!(!vault.contains("client-secret").unwrap());
}

/// Change the test config's JSON in place.
fn edit_config(env: &Env, change: impl FnOnce(&mut serde_json::Map<String, Value>)) {
    let path = env.config.join("tiktok").join("config.json");
    let mut cfg: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    change(cfg.as_object_mut().unwrap());
    std::fs::write(&path, cfg.to_string()).unwrap();
}

#[test]
fn a_video_0_1_sent_is_not_posted_again_by_an_unadopted_upgrade() {
    use tiktok::history::{file_sha256, History, Record};
    // 0.1's history, and the same account signed in again as `work`
    // instead of adopted.
    let env = Env::signed_in();
    let video = env.video(1_000);
    let old = History::before_profiles(&env.config.join("tiktok").join("config.json"));
    old.put(&Record {
        publish_id: "v_inbox_file~v2.1".into(),
        mode: "draft".into(),
        video: "clip.mp4".into(),
        sha256: file_sha256(&video).unwrap(),
        created_at: "2026-12-10T15:00:00Z".into(),
        status: "draft".into(),
        ..Record::default()
    })
    .unwrap();
    let post = ["posts", "create", video.to_str().unwrap(), "--draft"];
    let refused = || {
        let e = env.fails(&[&post[..], &["--force"]].concat(), 2);
        let remedy = e["error"]["remedy"].as_str().unwrap();
        assert!(remedy.contains("profiles adopt") && remedy.contains("--again"));
        assert!(env
            .mock
            .state
            .lock()
            .unwrap()
            .bodies
            .iter()
            .all(|(line, _)| !line.contains("/v2/post/publish/")));
    };
    // 0.1's account unknown, then the same one under another app's open id.
    refused();
    edit_config(&env, |cfg| {
        cfg.insert("username".into(), "pixel.example".into());
        cfg.insert("open_id".into(), "_other-app".into());
    });
    refused();
    // --again sends it; so does a video 0.1 never sent.
    env.json(&[&post[..], &["--again", "--dry-run"]].concat());
    let other = env.video(2_000);
    env.json(&[
        "posts",
        "create",
        other.to_str().unwrap(),
        "--draft",
        "--dry-run",
    ]);
    // Another account is not blocked.
    edit_config(&env, |cfg| {
        cfg.insert("username".into(), "other.example".into());
    });
    env.json(&[&post[..], &["--dry-run"]].concat());
    // Nor is this one once a profile has the history.
    edit_config(&env, |cfg| {
        cfg.remove("username");
        cfg.remove("open_id");
    });
    refused();
    env.bare()
        .args(["profiles", "adopt", "home"])
        .assert()
        .success();
    env.json(&[&post[..], &["--dry-run"]].concat());
    env.fails_as("home", &[&post[..], &["--force"]].concat(), 2);
}

#[test]
fn profiles_add_names_adopt_while_0_1_left_something() {
    let env = Env::new();
    let add = |name: &str| {
        let out = env
            .bare()
            .args(["profiles", "add", name, "--json"])
            .assert()
            .success();
        serde_json::from_slice::<Value>(&out.get_output().stdout).unwrap();
        String::from_utf8_lossy(&out.get_output().stderr).to_string()
    };
    assert!(!add("one").contains("adopt"));
    // A sign-in alone, then a history alone.
    let dir = env.config.join("tiktok");
    let vault = tiktok::store::test_vault(&dir.join("vault"));
    vault
        .put("social-session", &pk_cli_secrets::Secret::new("{}"))
        .unwrap();
    assert!(add("two").contains("tiktok profiles adopt two"));
    vault.delete("social-session").unwrap();
    assert!(!add("three").contains("adopt"));
    std::fs::write(dir.join("history.json"), "[]").unwrap();
    assert!(add("four").contains("tiktok profiles adopt four"));
    // --quiet hides it.
    let out = env
        .bare()
        .args(["profiles", "add", "quiet", "--json", "--quiet"])
        .assert()
        .success();
    assert_eq!(String::from_utf8_lossy(&out.get_output().stderr), "");
    env.bare()
        .args(["profiles", "adopt", "home"])
        .assert()
        .success();
    assert!(!add("five").contains("adopt"));
}

/// A rename meanwhile is no obstacle, and the post lands in the same history. A
/// removal stops the post before the upload and leaves no history.
#[test]
fn a_post_follows_a_rename_and_stops_when_its_profile_goes_meanwhile() {
    for change in [
        &["profiles", "rename", "work", "home"][..],
        &["profiles", "remove", "work", "--force"],
    ] {
        let env = Env::signed_in();
        let history = env
            .config
            .join("tiktok")
            .join(format!("history-{}.json", env.storage()));
        let post = |video: &std::path::Path| {
            let mut cmd = env.tt();
            cmd.args(["posts", "create"]).arg(video);
            cmd.args(["--draft", "--force", "--json"]);
            cmd
        };
        // An earlier post, so there is a history to remove.
        post(&env.video(1_000)).assert().success();
        assert!(history.exists());
        let uploads = env.mock.state.lock().unwrap().ranges.len();

        let mut run = env.bare();
        run.args(change);
        env.mock.state.lock().unwrap().on_init = Some(Box::new(move || {
            run.assert().success();
        }));
        let video = env.video(2_000);
        let second = post(&video).assert();
        let sent = env.mock.state.lock().unwrap().ranges.len() - uploads;
        if change[1] == "rename" {
            second.success();
            assert_eq!(sent, 1);
            let records = std::fs::read_to_string(&history).unwrap();
            let records: Value = serde_json::from_str(&records).unwrap();
            // The mock gives both posts one publish id, so the second record
            // is in the first one's place.
            let sha = tiktok::history::file_sha256(&video).unwrap();
            assert_eq!(records[0]["sha256"], sha);
            assert_eq!(records[0]["status"], "draft");
        } else {
            let out = second.code(1);
            let said = String::from_utf8_lossy(&out.get_output().stderr).to_string();
            assert!(said.contains("nothing was sent to TikTok"));
            assert_eq!(sent, 0);
            assert!(!history.exists());
        }
    }
}

/// `--revoke` with TikTok refusing it: signed out here, exit 1, and the answer
/// names what may still work there.
#[test]
fn a_revocation_tiktok_does_not_confirm_is_exit_1_and_signed_out() {
    let env = Env::signed_in();
    env.mock.state.lock().unwrap().refuses_revocation = true;
    let out = env
        .tt()
        .args(["auth", "logout", "--revoke", "--json"])
        .assert()
        .code(1);
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["removed"], serde_json::json!(["posting"]));
    assert_eq!(v["not_revoked"], serde_json::json!(["posting"]));
    assert_eq!(v["error"]["reason"], "not_revoked");
    assert_eq!(env.json(&["auth", "status"])["posting"]["signed_in"], false);

    // Confirmed, it is exit 0 and no error.
    let env = Env::signed_in();
    let v = env.json(&["auth", "logout", "--revoke"]);
    assert_eq!(v["revoked"], serde_json::json!(["posting"]));
    assert!(v.get("error").is_none() && v["not_revoked"] == serde_json::json!([]));
}

/// What TikTok did not confirm is said with a later step's failure too: the
/// logout run again finds nothing to revoke.
#[test]
fn a_later_failure_does_not_hide_what_was_not_revoked() {
    let env = Env::signed_in();
    let config = env.config.join("tiktok").join("config.json");
    {
        let mut tiktok = env.mock.state.lock().unwrap();
        tiktok.refuses_revocation = true;
        tiktok.on_refusal = Some(Box::new(move || std::fs::write(config, "{nope").unwrap()));
    }
    let out = env
        .tt()
        .args(["auth", "logout", "--revoke", "--json"])
        .assert()
        .failure();
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_ne!(v["error"]["reason"], "not_revoked", "{v}");
    let said = v["error"]["message"].as_str().unwrap();
    assert!(
        said.contains("posting sign-in is revoked") && said.contains("remove the app in TikTok"),
        "{said}"
    );
    let err = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    assert!(err.contains("warning: TikTok did not confirm"), "{err}");
}

/// A sign-in another run stores while a logout waits is revoked too, with the
/// app and the comments client as they are by then: there was neither before.
#[test]
fn a_sign_in_stored_during_a_logout_is_revoked_with_its_own_client() {
    for login in [&[][..], &["--comments"]] {
        let env = Env::new().with_client();
        let dir = env.config.join("tiktok");
        let config = std::fs::read(dir.join("config.json")).unwrap();
        let files = || -> std::collections::BTreeSet<_> {
            let all = std::fs::read_dir(dir.join("vault")).unwrap();
            all.map(|f| f.unwrap().path()).collect()
        };
        let before = files();
        env.sign_in(login);
        let mut new = files();
        new.retain(|f| !before.contains(f) && f.extension().is_some_and(|x| x == "pkv"));
        assert_eq!(new.len(), 1, "{new:?}");
        let entry = new.pop_first().unwrap();
        let (sealed, signed_in) = (
            std::fs::read(&entry).unwrap(),
            std::fs::read(dir.join("config.json")).unwrap(),
        );
        std::fs::remove_file(&entry).unwrap();
        std::fs::write(dir.join("config.json"), &config).unwrap();

        let mut cmd = StdCommand::new(support_bin::path());
        for (k, v) in env.vars() {
            cmd.env(k, v);
        }
        cmd.args(["--profile", PROFILE, "auth", "logout", "--revoke", "--json"]);
        let lock = pk_cli_auth::refresh_lock::RefreshLock::at(dir.join("token-refresh.lock"));
        let child = lock
            .hold(|| {
                let mut child = cmd
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                // It looked, found nothing, and waits for the lock.
                let mut err = BufReader::new(child.stderr.take().unwrap()).lines();
                assert!(err.any(|l| l.unwrap().contains("waiting up to")));
                std::fs::write(&entry, &sealed).unwrap();
                std::fs::write(dir.join("config.json"), &signed_in).unwrap();
                Ok((child, err))
            })
            .unwrap();
        let out = child.0.wait_with_output().unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["revoked"].as_array().unwrap().len(), 1, "{v}");
        assert_eq!(v["not_revoked"], serde_json::json!([]), "{v}");
        assert!(out.status.success() && !entry.exists());
    }
}

/// The vault's key is asked for before a secret is read, the client is
/// registered or an address to sign in at is printed.
#[test]
fn what_could_not_be_stored_is_not_asked_for() {
    let env = Env::new().with_client();
    let key = env.config.join("tiktok/test-keys/vault-key");
    std::fs::remove_file(&key).unwrap();
    std::fs::create_dir(&key).unwrap();
    let before = env.mock.requests().len();
    // Nothing on standard input: read first, it would be exit 2.
    for args in [
        &["auth", "set-client", "--stdin"][..],
        &["auth", "login", "--no-browser"],
        &["auth", "login", "--no-browser", "--comments"],
    ] {
        let out = env.tt().args(args).arg("--json").assert().code(1);
        let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
        assert_eq!(v["error"]["reason"], "key_not_read", "{args:?}: {v}");
        let err = String::from_utf8_lossy(&out.get_output().stderr).to_string();
        assert!(!err.contains("state="), "{args:?}: {err}");
    }
    assert_eq!(env.mock.requests().len(), before);
}

/// A keychain that does not give the key says nothing of the sign-ins, so
/// `status --check` calls neither lapsed.
#[test]
fn a_check_without_the_key_is_the_keychains_error() {
    for login in [&[][..], &["--comments"]] {
        let env = Env::new().with_client();
        env.sign_in(login);
        // A key file that does not read stands in for a denied dialog.
        let key = env
            .config
            .join("tiktok")
            .join("test-keys")
            .join("vault-key");
        std::fs::remove_file(&key).unwrap();
        std::fs::create_dir(&key).unwrap();
        let v = env.fails(&["auth", "status", "--check"], 1);
        assert_eq!(v["error"]["reason"], "key_not_read");
        assert!(v.get("session_valid").is_none() && v.get("posting").is_none());
    }
}

#[test]
fn set_client_waits_for_the_lock_a_forget_clears_the_vault_under() {
    let env = Env::signed_in();
    let lock = pk_cli_auth::refresh_lock::RefreshLock::at(
        env.config.join("tiktok").join("token-refresh.lock"),
    );
    let mut cmd = StdCommand::new(support_bin::path());
    for (k, v) in env.vars() {
        cmd.env(k, v);
    }
    let mut child = lock
        .hold(|| {
            let mut child = cmd
                .args(["auth", "set-client", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(b"synthetic-secret-two").unwrap();
            drop(stdin);
            std::thread::sleep(std::time::Duration::from_millis(500));
            assert!(child.try_wait().unwrap().is_none());
            Ok(child)
        })
        .unwrap();
    assert!(child.wait().unwrap().success());
    let vault = tiktok::store::test_vault(&env.config.join("tiktok").join("vault"));
    let stored = vault.get("client-secret").unwrap().unwrap();
    assert_eq!(stored.expose(), "synthetic-secret-two");
}

#[test]
fn setup_reports_saved_account_and_grants() {
    let env = Env::signed_in();
    let report = env.json(&["setup-check"]);
    assert_eq!(report["schema"], "setup-check/v1");
    for id in ["client", "account", "user.info.basic"] {
        assert!(
            report["steps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["id"] == id && s["done"] == true),
            "{report}"
        );
    }
}

#[test]
fn setup_explains_missing_and_unknown_steps() {
    let env = Env::new();
    let doc = env.json(&["setup-check"]);
    assert_eq!(doc["next_id"], "client");
    let out = env.tt().arg("setup-check").assert().success();
    let text = String::from_utf8_lossy(&out.get_output().stdout);
    assert!(text.contains("missing  client") && text.contains("unknown  tester"));
    let env = Env::signed_in();
    edit_config(&env, |cfg| {
        cfg["profiles"]["work"]["granted_scopes"] = "user.info.basic".into()
    });
    let doc = env.json(&["setup-check"]);
    assert_eq!(doc["next_id"], "user.info.profile");
    edit_config(&env, |cfg| {
        cfg["profiles"]["work"]["granted_scopes"] = Value::Null
    });
    let doc = env.json(&["setup-check"]);
    assert!(doc["steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == "user.info.basic" && s["done"].is_null()));
}
