//! tiktok: TikTok accounts from the command line, one profile each, through
//! TikTok's official APIs. `main` parses the command tree and dispatches; the modules
//! hold the rest so the tests can reach them.

pub mod cli;
pub mod client;
pub mod commands;
pub mod config;
pub mod history;
pub mod media;
pub mod oauth;
pub mod profiles;
pub mod social;
pub mod store;
pub mod tiktok;

pub const BIN: &str = "tiktok";
pub const REPO: &str = "creator-desk/tiktok-cli";

/// The profile this run acts on, once `--profile` has been checked: only
/// for naming commands in messages. Nothing selects a profile from it.
static PROFILE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Record the checked profile, for [`cmd`].
pub fn set_profile(name: &str) {
    let _ = PROFILE.set(name.to_string());
}

/// `tiktok --profile <NAME> <rest>`, the way a message names a command
/// that acts on the account: with this run's profile, or `<NAME>` before
/// one is known.
pub fn cmd(rest: &str) -> String {
    let name = PROFILE.get().map(String::as_str).unwrap_or("<NAME>");
    format!("{BIN} --profile {name} {rest}")
}

/// Unix seconds now.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
