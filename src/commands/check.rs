//! Local setup evidence only. Never refresh a sign-in or contact a provider.
use super::Ctx;
use pk_cli_core::{output, CliError};
use serde::Serialize;

pub fn run(ctx: &Ctx) -> Result<(), CliError> {
    let cfg = ctx.config()?;
    let (_, account) = ctx.account()?;
    let mut report = build(cfg.client_key.is_some(), &account);
    let requested = cfg.scopes()?;
    for step in &mut report.steps {
        if crate::tiktok::SCOPES.iter().any(|s| s.name == step.id)
            && !crate::tiktok::granted(&requested, step.id)
        {
            step.optional = true;
        }
    }
    emit(ctx, report)
}

fn build(client: bool, account: &crate::config::Account) -> Report {
    let mut steps = vec![
        Step::new(
            "client",
            Some(client),
            "Configure the app with auth set-client",
        ),
        Step::new("tester", None, "Check the sandbox target user if required"),
        Step::new("account", Some(account.open_id.is_some()), "Run auth login"),
    ];
    for scope in crate::tiktok::SCOPES {
        steps.push(Step::new(
            scope.name,
            account
                .granted_scopes
                .as_ref()
                .map(|s| crate::tiktok::granted(s, scope.name)),
            "Grant this scope with auth login",
        ));
    }
    steps.push(Step::new(
        "comments",
        account.social_scopes.as_ref().map(|s| !s.trim().is_empty()),
        "For comments run auth login --comments",
    ));
    Report { steps }
}

#[derive(Serialize)]
struct Step {
    id: &'static str,
    done: Option<bool>,
    action: &'static str,
    optional: bool,
}

impl Step {
    fn new(id: &'static str, done: Option<bool>, action: &'static str) -> Self {
        Self {
            id,
            done,
            action,
            optional: matches!(id, "tester" | "comments" | "video.publish"),
        }
    }
}

struct Report {
    steps: Vec<Step>,
}

impl Report {
    fn next(&self) -> Option<&Step> {
        self.steps
            .iter()
            .find(|s| !s.optional && s.done != Some(true))
    }
    fn document(&self) -> serde_json::Value {
        let next = self.next();
        serde_json::json!({"platform":"tiktok","steps":self.steps,"next":next.map(|s|s.action),"next_id":next.map(|s|s.id)})
    }
}

fn emit(ctx: &Ctx, report: Report) -> Result<(), CliError> {
    output::emit(ctx.json(), "setup-check", report.document(), |_| {
        for step in &report.steps {
            let state = match step.done {
                Some(true) => "done",
                Some(false) => "missing",
                None => "unknown",
            };
            let note = if step.optional { " (optional)" } else { "" };
            println!("{state}  {}{note}", step.id);
            if step.optional && step.done != Some(true) {
                println!("  {}", step.action);
            }
        }
        if let Some(next) = report.next() {
            println!("Next ({}): {}", next.id, next.action);
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn next_skips_optional_steps() {
        let mut manual = Step::new("manual", None, "check invitation");
        manual.optional = true;
        let mut report = Report {
            steps: vec![manual, Step::new("login", Some(false), "sign in")],
        };
        assert_eq!(report.document()["next_id"], "login");
        report.steps[1].done = Some(true);
        assert!(report.document()["next"].is_null());
    }
    #[test]
    fn scope_evidence() {
        let mut account = crate::config::Account::default();
        assert_eq!(build(true, &account).document()["next_id"], "account");
        account.open_id = Some("sample".into());
        let state = |a: &crate::config::Account, id: &str| {
            build(true, a)
                .steps
                .iter()
                .find(|s| s.id == id)
                .unwrap()
                .done
        };
        assert_eq!(state(&account, "tester"), None);
        assert_eq!(state(&account, "video.list"), None);
        account.granted_scopes = Some("user.info.basic, user.info.profile".into());
        assert_eq!(state(&account, "user.info.profile"), Some(true));
        assert_eq!(state(&account, "video.list"), Some(false));
        account.granted_scopes = Some(crate::tiktok::default_scopes());
        account.social_scopes = Some("comment.list".into());
        assert_eq!(state(&account, "comments"), Some(true));
        assert!(build(true, &account).next().is_none());
    }
}
