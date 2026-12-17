//! Black-box tests of the binary's surface. None reaches TikTok: each
//! renders help or info, or is refused by argument checks that run before
//! the vault or the network is read, or reads an empty test vault. The
//! config directory is a temp dir, never the developer's.
//! `TIKTOK_KEYCHAIN_SERVICE` is set, so the vault's key is a test file,
//! never a keychain item, and `TIKTOK_TEST_ROOT` points every host at a
//! closed port.

mod support_bin;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

fn tmp() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "tiktok-surface-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn tt() -> Command {
    let mut cmd = support_bin::command();
    cmd.env("TIKTOK_KEYCHAIN_SERVICE", "piekstra.tiktok.hermetic-tests")
        // The config's lock is under HOME whatever XDG_CONFIG_HOME says.
        .env("HOME", tmp())
        .env("XDG_CONFIG_HOME", tmp())
        .env("TIKTOK_TEST_ROOT", "http://127.0.0.1:9")
        .env_remove("TIKTOK_CONFIG")
        .env_remove("NO_COLOR");
    cmd
}

/// A config directory with the profiles `names` configured.
fn seeded(names: &[&str]) -> std::path::PathBuf {
    let dir = tmp();
    std::fs::create_dir_all(dir.join("tiktok")).unwrap();
    let profiles: serde_json::Map<String, Value> = names
        .iter()
        .map(|n| (n.to_string(), serde_json::json!({})))
        .collect();
    std::fs::write(
        dir.join("tiktok").join("config.json"),
        serde_json::json!({ "profiles": profiles }).to_string(),
    )
    .unwrap();
    dir
}

/// `tiktok --profile work` over a config with that profile.
fn ttp() -> Command {
    let mut cmd = tt();
    cmd.env("XDG_CONFIG_HOME", seeded(&["work"]))
        .args(["--profile", "work"]);
    cmd
}

fn error_of(out: &assert_cmd::assert::Assert) -> Value {
    serde_json::from_slice(&out.get_output().stdout).expect("one JSON error document on stdout")
}

const COMMANDS: &[&str] = &[
    "auth login",
    "auth status",
    "auth logout",
    "auth set-client",
    "auth key",
    "registration",
    "setup-check",
    "account",
    "accounts list",
    "posts create",
    "posts status",
    "posts list",
    "posts get",
    "comments list",
    "comments unanswered",
    "comments reply",
    "social tools",
    "social call",
    "api",
    "config path",
    "config show",
    "config set",
    "config unset",
    "profiles list",
    "profiles add",
    "profiles rename",
    "profiles remove",
    "profiles adopt",
    "profiles leftovers",
    "self-update",
    "completions",
    "info",
];

#[test]
fn every_command_renders_help() {
    for c in COMMANDS {
        let args: Vec<&str> = c.split(' ').chain(["--help"]).collect();
        tt().args(&args).assert().success();
    }
}

#[test]
fn help_says_unofficial() {
    let out = tt().arg("--help").assert().success();
    let help = String::from_utf8_lossy(&out.get_output().stdout).to_lowercase();
    assert!(help.contains("unofficial"), "{help}");
}

#[test]
fn info_is_cli_info_v1_with_the_social_profile() {
    let out = tt().arg("info").assert().success();
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["schema"], "cli-info/v1");
    assert_eq!(v["name"], "tiktok");
    assert_eq!(v["spec"], "piekstra-cli/1");
    assert_eq!(v["profiles"], serde_json::json!(["social/v1"]));
    assert_eq!(v["client_configured"], false);
}

#[test]
fn version_names_the_build() {
    tt().arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::starts_with("tiktok "));
}

#[test]
fn completions_render() {
    for shell in ["bash", "zsh", "fish"] {
        tt().args(["completions", shell]).assert().success();
    }
}

#[test]
fn no_color_env_is_accepted() {
    tt().env("NO_COLOR", "1").arg("info").assert().success();
}

#[test]
fn status_logged_out_reads_nothing() {
    let out = ttp().args(["auth", "status", "--json"]).assert().success();
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["schema"], "auth-status/v1");
    assert_eq!(v["profile"], "work");
    assert_eq!(v["authenticated"], false);
    assert_eq!(v["posting"]["signed_in"], false);
    assert_eq!(v["comments"]["signed_in"], false);
}

#[test]
fn a_read_without_an_app_or_sign_in_is_exit_2_or_3() {
    let out = ttp().args(["posts", "list", "--json"]).assert().code(2);
    assert_eq!(error_of(&out)["error"]["code"], "usage");
    assert!(error_of(&out)["error"]["remedy"]
        .as_str()
        .unwrap()
        .contains("tiktok auth set-client"));
    let cfg = seeded(&["work"]);
    tt().env("XDG_CONFIG_HOME", &cfg)
        .args(["config", "set", "client_key", "awexamplekey0001"])
        .assert()
        .success();
    let out = tt()
        .env("XDG_CONFIG_HOME", &cfg)
        .args(["--profile", "work", "posts", "list", "--json"])
        .assert()
        .code(3);
    assert_eq!(error_of(&out)["error"]["reason"], "no_credential");
    let out = ttp()
        .args(["comments", "unanswered", "--json"])
        .assert()
        .code(3);
    assert!(error_of(&out)["error"]["remedy"]
        .as_str()
        .unwrap()
        .contains("tiktok --profile work auth login --comments"));
}

#[test]
fn bad_arguments_fail_before_anything_is_read() {
    for args in [
        vec!["posts", "list", "--limit", "0"],
        vec!["posts", "list", "--since", "soon"],
        vec![
            "posts",
            "list",
            "--since",
            "2027-02-01",
            "--until",
            "2027-01-01",
        ],
        vec!["posts", "list", "--cursor", "next"],
        vec!["posts", "get", "not-an-id"],
        vec!["posts", "status", "a b"],
        vec!["posts", "create", "Cargo.toml", "--draft", "--force"],
        vec![
            "posts",
            "create",
            "missing.mp4",
            "--privacy",
            "only-me",
            "--force",
        ],
        vec!["posts", "create", "x.mp4", "--privacy", "nobody"],
        vec![
            "posts",
            "create",
            "x.mp4",
            "--privacy",
            "everyone",
            "--publish-at",
            "2027-01-01T20:00:00Z",
        ],
        vec!["comments", "list", "abc"],
        vec!["comments", "unanswered", "--posts", "0"],
        vec!["comments", "reply", "7000000000000000001", "x", "hi"],
        vec!["comments", "reply", "7100000000000000001", "hi"],
        vec![
            "comments",
            "reply",
            "7000000000000000001",
            "7100000000000000001",
            " ",
        ],
        vec![
            "comments",
            "reply",
            "7100000000000000001",
            "hi",
            "--post",
            "x",
        ],
        vec!["social", "call", "account_user_comment_reply_create"],
        vec!["auth", "login", "--scopes", "nope"],
        vec!["api", "GET", "v2/user/info/"],
    ] {
        // With a profile, so the argument's own check is what refuses.
        let out = ttp().args(&args).arg("--json").assert();
        let code = out.get_output().status.code();
        assert!(
            matches!(code, Some(2) | Some(4)),
            "{args:?} exited {code:?}: {}",
            String::from_utf8_lossy(&out.get_output().stdout)
        );
        let err = error_of(&out);
        assert!(
            !err["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("needs `--profile"),
            "{args:?} was refused for its profile: {err}"
        );
    }
    for args in [
        vec!["config", "set", "client_key", "no"],
        vec!["config", "set", "port", "http"],
        vec!["config", "set", "scopes", "video.everything"],
    ] {
        tt().args(&args).arg("--json").assert().code(2);
    }
    // `auth set-client` needs no profile: its own check refuses it.
    let out = tt().args(["auth", "set-client", "--json"]).assert().code(2);
    assert!(!error_of(&out)["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--profile"));
}

#[test]
fn a_long_caption_is_refused_in_utf16_units() {
    let dir = tmp();
    let video = dir.join("clip.mp4");
    std::fs::write(&video, b"not really a video").unwrap();
    // 1,101 emoji are 2,202 UTF-16 units: over TikTok's 2,200.
    let caption = "🎄".repeat(1101);
    let out = ttp()
        .args([
            "posts",
            "create",
            video.to_str().unwrap(),
            "--privacy",
            "only-me",
        ])
        .args(["--caption", &caption, "--dry-run", "--json"])
        .assert()
        .code(2);
    assert!(error_of(&out)["error"]["message"]
        .as_str()
        .unwrap()
        .contains("2200"));
}

#[test]
fn writes_need_force_without_a_terminal() {
    let dir = tmp();
    let video = dir.join("clip.mp4");
    std::fs::write(&video, b"not really a video").unwrap();
    for args in [
        vec![
            "posts",
            "create",
            video.to_str().unwrap(),
            "--privacy",
            "only-me",
        ],
        vec!["posts", "create", video.to_str().unwrap(), "--draft"],
        vec![
            "comments",
            "reply",
            "7000000000000000001",
            "7100000000000000001",
            "thanks",
        ],
        vec!["api", "POST", "/v2/video/list/"],
    ] {
        let out = ttp().args(&args).arg("--json").assert().code(6);
        assert_eq!(
            error_of(&out)["error"]["code"],
            "confirmation_required",
            "{args:?}"
        );
    }
}

#[test]
fn registration_names_the_redirect_and_the_scopes() {
    let out = tt().args(["registration", "--json"]).assert().success();
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["redirect_uri"], "http://127.0.0.1:53690/callback");
    assert_eq!(v["platform"], "Desktop");
    assert_eq!(v["scopes"].as_array().unwrap().len(), 6);
}

#[test]
fn config_round_trips() {
    let cfg = tmp();
    tt().env("XDG_CONFIG_HOME", &cfg)
        .args(["config", "set", "port", "53700"])
        .assert()
        .success();
    let out = tt()
        .env("XDG_CONFIG_HOME", &cfg)
        .args(["config", "show", "--json"])
        .assert()
        .success();
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["port"], 53700);
    let out = tt()
        .env("XDG_CONFIG_HOME", &cfg)
        .args(["registration", "--json"])
        .assert()
        .success();
    let r: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(r["redirect_uri"], "http://127.0.0.1:53700/callback");
}

/// Every command that acts on an account, as the tests run it.
const ACCOUNT_COMMANDS: &[&[&str]] = &[
    &["setup-check"],
    &["auth", "login"],
    &["auth", "status"],
    &["auth", "logout"],
    &["auth", "key", "--no-dialog"],
    &["account"],
    &["accounts", "list"],
    &["posts", "create", "clip.mp4", "--draft"],
    &["posts", "status", "v_inbox_file~v2.1"],
    &["posts", "list"],
    &["posts", "get", "7000000000000000001"],
    &["comments", "list", "7000000000000000001"],
    &["comments", "unanswered"],
    &[
        "comments",
        "reply",
        "7000000000000000001",
        "7100000000000000001",
        "hi",
    ],
    &["social", "tools"],
    &["social", "call", "business_video_list_get"],
    &["api", "GET", "/v2/user/info/"],
];

#[test]
fn an_account_command_without_profile_exits_2_listing_the_profiles() {
    let cfg = seeded(&["work", "home"]);
    for args in ACCOUNT_COMMANDS {
        let out = tt()
            .env("XDG_CONFIG_HOME", &cfg)
            .args(*args)
            .arg("--json")
            .assert()
            .code(2);
        let err = error_of(&out);
        assert_eq!(err["error"]["code"], "usage", "{args:?}");
        let text = err.to_string();
        assert!(
            text.contains("--profile") && text.contains("home") && text.contains("work"),
            "{args:?}: {text}"
        );
        // Text mode says the same on stderr.
        let out = tt()
            .env("XDG_CONFIG_HOME", &cfg)
            .args(*args)
            .assert()
            .code(2);
        let stderr = String::from_utf8_lossy(&out.get_output().stderr);
        assert!(stderr.contains("home, work"), "{args:?}: {stderr}");
    }
    // No vault was opened for any of them.
    assert!(!cfg.join("tiktok").join("vault").exists());
}

#[test]
fn with_no_profiles_the_error_names_add_and_adopt() {
    let out = tt().args(["posts", "list", "--json"]).assert().code(2);
    let err = error_of(&out);
    let remedy = err["error"]["remedy"].as_str().unwrap();
    for command in ["tiktok profiles add <NAME>", "tiktok profiles adopt <NAME>"] {
        assert!(remedy.contains(command), "{err}");
    }
}

#[test]
fn an_unknown_or_malformed_profile_exits_2() {
    for name in ["studio", "Work", "a/b", ""] {
        let out = tt()
            .env("XDG_CONFIG_HOME", seeded(&["work"]))
            .args(["--profile", name, "account", "--json"])
            .assert()
            .code(2);
        assert_eq!(error_of(&out)["error"]["code"], "usage", "{name:?}");
    }
}

#[test]
fn the_environment_picks_no_profile() {
    tt().env("XDG_CONFIG_HOME", seeded(&["work"]))
        .env("TIKTOK_PROFILE", "work")
        .args(["account", "--json"])
        .assert()
        .code(2);
}

#[test]
fn profile_free_commands_run_without_it() {
    let cfg = seeded(&["work"]);
    for args in [
        vec!["info"],
        vec!["registration", "--json"],
        vec!["completions", "bash"],
        vec!["config", "path"],
        vec!["config", "show", "--json"],
        vec!["config", "set", "port", "53700"],
        vec!["config", "unset", "port"],
        vec!["auth", "set-client", "--client-key", "awexamplekey0001"],
        vec!["profiles", "list", "--json"],
        vec!["--version"],
        vec!["--help"],
        vec!["self-update", "--help"],
    ] {
        tt().env("XDG_CONFIG_HOME", &cfg)
            .args(&args)
            .assert()
            .success();
    }
}

#[test]
fn profiles_add_list_rename_remove_through_the_binary() {
    let cfg = tmp();
    let run = |args: &[&str]| {
        tt().env("XDG_CONFIG_HOME", &cfg)
            .args(args)
            .arg("--json")
            .assert()
    };
    let list = |out: assert_cmd::assert::Assert| -> Vec<String> {
        let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
        assert_eq!(v["schema"], "profile-list/v1");
        v["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(list(run(&["profiles", "list"]).success()).is_empty());
    let out = run(&["profiles", "add", "work"]).success();
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["schema"], "profile-change/v1");
    assert_eq!(v["action"], "added");
    run(&["profiles", "add", "home"]).success();
    run(&["profiles", "add", "work"]).code(2);
    run(&["profiles", "add", "Bad Name"]).code(2);
    assert_eq!(list(run(&["profiles", "list"]).success()), ["home", "work"]);
    run(&["profiles", "rename", "work", "studio"]).success();
    assert_eq!(
        list(run(&["profiles", "list"]).success()),
        ["home", "studio"]
    );
    // Remove asks first; with --json and no terminal it cannot.
    run(&["profiles", "remove", "home"]).code(6);
    run(&["profiles", "remove", "home", "--force"]).success();
    assert_eq!(list(run(&["profiles", "list"]).success()), ["studio"]);
    // The renamed profile is the one a command now runs as.
    let out = run(&["--profile", "studio", "auth", "status"]).success();
    let v: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["profile"], "studio");
    run(&["--profile", "work", "auth", "status"]).code(2);
}

#[test]
fn adopt_with_nothing_from_before_profiles_is_exit_2() {
    tt().args(["profiles", "adopt", "home", "--json"])
        .assert()
        .code(2);
}
