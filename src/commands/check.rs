//! Local setup evidence only. Never refresh a sign-in or contact a provider.
use super::Ctx;
use pk_cli_core::{output, CliError};
use serde_json::{json, Value};

pub fn run(ctx: &Ctx) -> Result<(), CliError> {
    let cfg = ctx.config()?;
    let (_, account) = ctx.account()?;
    let mut steps = vec![
        (
            "client",
            Some(cfg.client_key.is_some()),
            "Configure the app with auth set-client",
        ),
        (
            "tester",
            account.open_id.as_ref().map(|_| true),
            "Check the sandbox target user if required",
        ),
        ("account", Some(account.open_id.is_some()), "Run auth login"),
    ];
    for scope in [
        "user.info.basic",
        "user.info.profile",
        "user.info.stats",
        "video.list",
        "video.upload",
        "video.publish",
    ] {
        steps.push((
            scope,
            account
                .granted_scopes
                .as_ref()
                .map(|s| s.split(',').any(|v| v.trim() == scope)),
            if scope == "video.publish" {
                "Optional for direct posting. Request video.publish at login"
            } else {
                "Grant this scope with auth login"
            },
        ));
    }
    steps.push((
        "comments",
        Some(account.social_scopes.is_some()),
        "For comments run auth login --comments",
    ));
    let doc = document(&steps);
    output::emit(ctx.json(), "setup-check", doc, |v| {
        for step in v["steps"].as_array().into_iter().flatten() {
            let state = match step["done"].as_bool() {
                Some(true) => "done",
                Some(false) => "missing",
                None => "unknown",
            };
            println!("{state}  {}", step["id"].as_str().unwrap_or_default());
        }
        if let Some(next) = v["next"].as_str() {
            println!("Next: {next}");
        }
    });
    Ok(())
}

fn document(steps: &[(&str, Option<bool>, &str)]) -> Value {
    let steps: Vec<_> = steps
        .iter()
        .map(|(id, done, action)| json!({"id":id,"done":done,"action":action}))
        .collect();
    let next = steps
        .iter()
        .find(|step| step["done"] != true)
        .map(|step| &step["action"]);
    json!({"schema":"setup-check/v1","platform":"tiktok","steps":steps,"next":next})
}

#[test]
fn first_unverified_step_is_next() {
    let doc = document(&[
        ("app", Some(true), "configure"),
        ("tester", None, "check invitation"),
        ("login", Some(false), "sign in"),
    ]);
    assert_eq!(doc["next"], "check invitation");
    assert!(doc["steps"][1]["done"].is_null());
    assert!(document(&[("app", Some(true), "configure")])["next"].is_null());
}
