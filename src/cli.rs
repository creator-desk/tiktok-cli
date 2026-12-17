//! The command tree.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;
use pk_cli_config::profile::command::ProfilesCommand;
use pk_cli_config::profile::ProfileArg;
use pk_cli_core::CommonArgs;
use pk_cli_selfupdate::SelfUpdateArgs;

/// TikTok accounts through TikTok's official APIs: sign in, post videos
/// (directly or as drafts), list the posts with their counts, and read and
/// answer the comments on them. Each account is a profile, named with
/// `--profile <NAME>` on every command that acts on one. Unofficial; not
/// affiliated with or endorsed by TikTok.
#[derive(Parser, Debug)]
#[command(name = "tiktok", version, long_version = pk_cli_core::version!(), about, long_about = None)]
pub struct Cli {
    #[command(flatten)]
    pub common: CommonArgs,

    /// `--profile <NAME>`: the account a command acts on. Required by every
    /// command that touches an account or its credentials; there is no
    /// default.
    #[command(flatten)]
    pub profile: ProfileArg,

    /// Config file location (default ~/.config/tiktok/config.json).
    #[arg(long, global = true, value_name = "PATH", env = "TIKTOK_CONFIG")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Check saved setup steps and show the next action without contacting the provider.
    SetupCheck,
    /// Sign in to TikTok, store the app's credentials, and the stored
    /// sign-in.
    #[command(subcommand)]
    Auth(AuthCmd),
    /// What to set up at developers.tiktok.com for tiktok: the platform,
    /// the redirect URI and the scopes (registration/v1). Reads no secret and
    /// makes no request.
    Registration,
    /// The signed-in account: its name, counts, and what it may post now
    /// (account/v1).
    Account,
    /// The accounts tiktok acts as: the signed-in one (account-list/v1).
    #[command(subcommand)]
    Accounts(AccountsCmd),
    /// TikTok's Social MCP server, read-only: the tools it offers this
    /// account, and a call to one that reads.
    #[command(subcommand)]
    Social(SocialCmd),
    /// Post videos and read the posts back.
    #[command(subcommand)]
    Posts(PostsCmd),
    /// Read and answer the comments on the account's posts.
    #[command(subcommand)]
    Comments(CommentsCmd),
    /// One request to TikTok's API as the signed-in account:
    /// `tiktok --profile <NAME> api GET /v2/user/info/ --query fields=open_id`. Anything but
    /// GET needs --force.
    Api(ApiCmd),
    /// Non-secret settings: the app's client key, the sign-in's port and
    /// scopes. The app is shared by every profile; needs no --profile.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// The profiles on this machine, one per TikTok account: list, add,
    /// rename, remove, adopt the sign-in from before profiles, and list or
    /// remove what no profile has (leftovers). Needs no --profile.
    #[command(subcommand)]
    Profiles(ProfilesCommand),
    /// Update to the latest release from GitHub.
    SelfUpdate(SelfUpdateArgs),
    /// Print a shell completion script.
    Completions { shell: Shell },
    /// Machine-readable capability discovery (cli-info/v1).
    Info,
}

#[derive(Subcommand, Debug)]
pub enum SocialCmd {
    /// The tools TikTok's Social MCP server offers the comments sign-in,
    /// with what each asks for (social-tools/v1).
    Tools,
    /// Call one tool that reads (a name ending in `_get`) with JSON
    /// arguments, and print its answer. Writes go through the commands
    /// made for them.
    Call {
        /// The tool, as `tiktok --profile <NAME> social tools` names it.
        tool: String,
        /// The arguments as a JSON object.
        #[arg(long, value_name = "JSON")]
        data: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum AccountsCmd {
    /// The signed-in account, as a one-item list (account-list/v1).
    #[command(visible_alias = "ls")]
    List,
}

#[derive(Subcommand, Debug)]
pub enum AuthCmd {
    /// Sign in to TikTok and allow tiktok its scopes (TikTok's consent page,
    /// PKCE, a redirect to this machine). --comments signs in to TikTok's
    /// Social MCP server instead, for reading and answering comments.
    Login(LoginArgs),
    /// The sign-in and whether it still works (auth-status/v1). Reads the
    /// Keychain only with --check.
    Status(StatusArgs),
    /// Remove the profile's stored sign-in; --revoke also revokes it at
    /// TikTok; --forget also removes the profile's settings, and once no
    /// other sign-in is left in the vault (another profile's, an unadopted
    /// one from before profiles, one no profile names), the client secret
    /// and the vault's key.
    Logout(LogoutArgs),
    /// Store the app's credentials: its client key in the config, and its
    /// client secret, read from standard input, in the Keychain vault. One
    /// app serves every profile, so this needs no --profile.
    SetClient(SetClientArgs),
    /// Read the vault's key from the Keychain past every cache and say
    /// whether macOS had to ask (auth-key/v1). The first command to run after
    /// an install; answer its dialog with Always Allow.
    Key(pk_cli_auth::key::KeyArgs),
}

#[derive(Args, Debug)]
pub struct LoginArgs {
    /// Print the sign-in address instead of opening the browser.
    #[arg(long)]
    pub no_browser: bool,
    /// How long to wait for the sign-in to finish, in minutes.
    #[arg(long, value_name = "MIN", default_value_t = 10)]
    pub timeout: u64,
    /// The scopes to ask for, comma-separated (default: the `scopes` config
    /// key, else every scope tiktok uses; `tiktok registration` lists them).
    #[arg(long, value_name = "LIST", conflicts_with = "comments")]
    pub scopes: Option<String>,
    /// Sign in for comments: to TikTok's Social MCP server, which needs no
    /// developer app (tiktok registers itself as a client the first time).
    #[arg(long)]
    pub comments: bool,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Also renew the access token if due and read the account: one request
    /// to TikTok, which reads the Keychain.
    #[arg(long)]
    pub check: bool,
}

#[derive(Args, Debug)]
pub struct LogoutArgs {
    /// Also ask TikTok to revoke the sign-in.
    #[arg(long)]
    pub revoke: bool,
    /// Sign out of comments only, keeping the posting sign-in.
    #[arg(long, conflicts_with = "forget")]
    pub comments: bool,
    /// Also remove the profile's settings, and once no other sign-in
    /// is left in the vault (another profile's, an unadopted one from before
    /// profiles, one no profile names), the client secret and the vault's
    /// key.
    #[arg(long)]
    pub forget: bool,
}

#[derive(Args, Debug)]
pub struct SetClientArgs {
    /// The app's client key, from its Credentials section at
    /// developers.tiktok.com.
    #[arg(long, value_name = "KEY")]
    pub client_key: Option<String>,
    /// Read the app's client secret from standard input.
    #[arg(long)]
    pub stdin: bool,
}

#[derive(Subcommand, Debug)]
pub enum PostsCmd {
    /// Send a video to TikTok (post-create/v1). As a draft (--draft), it
    /// lands in the TikTok app's inbox and is posted from there, with its
    /// caption; otherwise it is posted directly with --privacy. TikTok has no
    /// scheduling: run this at the time it should go up. Asks first unless
    /// --force.
    Create(Box<CreateArgs>),
    /// Where a sent video is now (post-create/v1): TikTok's status for a
    /// publish id, or for the last file sent (--video).
    Status(StatusCmdArgs),
    /// The account's public posts, newest first, with their counts
    /// (post-list/v1).
    #[command(visible_alias = "ls")]
    List(ListArgs),
    /// One public post with its counts (post/v1).
    Get {
        /// The post's id (`tiktok --profile <NAME> posts list`).
        id: String,
    },
}

#[derive(Args, Debug)]
pub struct CreateArgs {
    /// The video: MP4 (H.264), MOV or WebM.
    pub video: PathBuf,
    /// The caption, hashtags and @mentions included (2200 characters at
    /// most).
    #[arg(long, value_name = "TEXT", conflicts_with = "caption_file")]
    pub caption: Option<String>,
    /// Read the caption from a file.
    #[arg(long, value_name = "PATH")]
    pub caption_file: Option<PathBuf>,
    /// Send it as a draft to the TikTok app's inbox instead of posting it.
    /// A draft carries no caption or settings: they are chosen in the app,
    /// and the caption is printed to paste there.
    #[arg(long, conflicts_with_all = ["privacy", "allow_comment", "allow_duet", "allow_stitch", "cover_ms", "your_brand", "branded_content", "ai_generated"])]
    pub draft: bool,
    /// Who sees a direct post: everyone, friends, followers or only-me (or
    /// TikTok's names). One the account offers now (`tiktok --profile <NAME> account`); no
    /// default, as TikTok's guidelines require.
    #[arg(long, value_name = "LEVEL", required_unless_present = "draft")]
    pub privacy: Option<String>,
    /// Let people comment. Off unless given, as TikTok's guidelines require.
    #[arg(long)]
    pub allow_comment: bool,
    /// Let people duet it. Off unless given.
    #[arg(long)]
    pub allow_duet: bool,
    /// Let people stitch it. Off unless given.
    #[arg(long)]
    pub allow_stitch: bool,
    /// The frame to use as the cover, in milliseconds from the start.
    #[arg(long, value_name = "MS")]
    pub cover_ms: Option<u32>,
    /// It promotes your own brand or business: labeled "Promotional
    /// content".
    #[arg(long)]
    pub your_brand: bool,
    /// It promotes another brand (a paid partnership): labeled "Paid
    /// partnership". Not with only-me.
    #[arg(long)]
    pub branded_content: bool,
    /// Label it as AI-generated.
    #[arg(long)]
    pub ai_generated: bool,
    /// Not supported: TikTok's API has no scheduling. Exit 2; run
    /// `tiktok --profile <NAME> posts create` at the time instead.
    #[arg(long, value_name = "RFC3339")]
    pub publish_at: Option<String>,
    /// Send a file that was sent before (the history in the config folder
    /// keeps the same video from going up twice by accident).
    #[arg(long)]
    pub again: bool,
    /// Return once the upload is done, without waiting for TikTok to process
    /// it (`tiktok --profile <NAME> posts status` reads it later).
    #[arg(long)]
    pub no_wait: bool,
    /// How long to wait for TikTok to process the video, in seconds.
    #[arg(long, value_name = "SECS", default_value_t = 120)]
    pub wait_secs: u64,
    /// Show what would be sent, without sending it.
    #[arg(long)]
    pub dry_run: bool,
    /// Send without asking.
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct StatusCmdArgs {
    /// The publish id `tiktok --profile <NAME> posts create` answered.
    #[arg(required_unless_present = "video", conflicts_with = "video")]
    pub publish_id: Option<String>,
    /// The video file sent, instead of its publish id.
    #[arg(long, value_name = "PATH")]
    pub video: Option<PathBuf>,
    /// Wait until TikTok has finished with it.
    #[arg(long)]
    pub wait: bool,
    /// How long to wait, in seconds.
    #[arg(long, value_name = "SECS", default_value_t = 120)]
    pub wait_secs: u64,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// `--limit` (default 20), `--since` and `--until` (ISO dates, UTC).
    #[command(flatten)]
    pub range: pk_cli_core::RangeArgs,
    /// Continue after a list that answered a `next_cursor`.
    #[arg(long, value_name = "CURSOR")]
    pub cursor: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum CommentsCmd {
    /// A post's comments, with the replies under each (comment-list/v1).
    List {
        /// The post's id (`tiktok --profile <NAME> posts list`).
        post_id: String,
    },
    /// Comments on the account's posts waiting for an answer: by someone
    /// else, with no reply of the account's after them
    /// (comment-unanswered/v1). Each line gives the post and comment ids
    /// `tiktok --profile <NAME> comments reply` takes, then who wrote it and what.
    Unanswered(UnansweredArgs),
    /// Reply to a comment on one of the account's posts, as the account:
    /// `tiktok --profile <NAME> comments reply <POST_ID> <COMMENT_ID> <TEXT>`, or `<COMMENT_ID>
    /// <TEXT> --post <POST_ID>` (comment-reply/v1). Asks first unless
    /// --force.
    Reply(ReplyArgs),
}

#[derive(Args, Debug)]
pub struct UnansweredArgs {
    /// How many of the newest posts to check.
    #[arg(long, value_name = "N", default_value_t = 20)]
    pub posts: u32,
}

#[derive(Args, Debug)]
pub struct ReplyArgs {
    /// `<POST_ID> <COMMENT_ID> <TEXT>`, or `<COMMENT_ID> <TEXT>` with
    /// --post.
    #[arg(num_args = 2..=3, required = true, value_name = "ARGS")]
    pub args: Vec<String>,
    /// The post the comment is on, when only the comment and the text are
    /// given.
    #[arg(long, value_name = "POST_ID")]
    pub post: Option<String>,
    /// Show what would be sent, without sending it.
    #[arg(long)]
    pub dry_run: bool,
    /// Reply without asking.
    #[arg(long)]
    pub force: bool,
}

impl ReplyArgs {
    /// The post, the comment and the text, from either form.
    pub fn parts(&self) -> Result<(String, String, String), pk_cli_core::CliError> {
        use pk_cli_core::CliError;
        match (self.args.as_slice(), &self.post) {
            ([post, comment, text], None) => Ok((post.clone(), comment.clone(), text.clone())),
            ([post, comment, text], Some(p)) if p == post => {
                Ok((post.clone(), comment.clone(), text.clone()))
            }
            ([_, _, _], Some(_)) => Err(CliError::Usage(
                "--post names another post than the first argument".into(),
            )),
            ([comment, text], Some(p)) => Ok((p.clone(), comment.clone(), text.clone())),
            ([_, _], None) => Err(CliError::Usage(format!(
                "give the post too: `{}`, or --post <POST_ID>",
                crate::cmd("comments reply <POST_ID> <COMMENT_ID> <TEXT>")
            ))),
            _ => Err(CliError::Usage(format!(
                "`{}`",
                crate::cmd("comments reply <POST_ID> <COMMENT_ID> <TEXT>")
            ))),
        }
    }
}

#[derive(Args, Debug)]
pub struct ApiCmd {
    #[command(flatten)]
    pub api: pk_cli_http::ApiArgs,
    /// A query parameter, `name=value`; repeat for more (TikTok's reads
    /// name their `fields` this way).
    #[arg(long = "query", value_name = "NAME=VALUE")]
    pub query: Vec<String>,
    /// Send a request other than GET without asking.
    #[arg(long)]
    pub force: bool,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Print the resolved config file path.
    Path,
    /// Show the effective configuration.
    Show,
    /// Set a config key: client_key, port or scopes.
    Set { key: String, value: String },
    /// Remove a config key.
    Unset { key: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spans between backticks that name an account command without
    /// `--profile`.
    fn unnamed(text: &str) -> Vec<String> {
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        flat.split('`')
            .skip(1)
            .step_by(2)
            .filter(|span| {
                let rest = span.strip_prefix("tiktok ").unwrap_or(span);
                let mut words = rest.split(' ');
                let (first, second) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                match first {
                    "auth" => second != "set-client",
                    "posts" | "comments" | "social" | "accounts" => !second.is_empty(),
                    "account" | "api" => true,
                    _ => false,
                }
            })
            .filter(|span| !span.contains("--profile"))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn every_account_command_the_help_names_carries_a_profile() {
        use clap::CommandFactory;
        fn walk(cmd: &mut clap::Command, found: &mut Vec<String>) {
            found.extend(unnamed(&cmd.render_long_help().to_string()));
            for sub in cmd.get_subcommands_mut() {
                walk(sub, found);
            }
        }
        let mut found = Vec::new();
        walk(&mut Cli::command(), &mut found);
        for s in crate::tiktok::SCOPES {
            found.extend(unnamed(s.for_what));
        }
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(unnamed("see `posts list` or `tiktok auth login`").len(), 2);
    }

    fn reply(args: &[&str], post: Option<&str>) -> ReplyArgs {
        ReplyArgs {
            args: args.iter().map(|s| s.to_string()).collect(),
            post: post.map(str::to_string),
            dry_run: false,
            force: false,
        }
    }

    #[test]
    fn reply_takes_either_form() {
        let want = ("7".to_string(), "71".to_string(), "thanks".to_string());
        assert_eq!(reply(&["7", "71", "thanks"], None).parts().unwrap(), want);
        assert_eq!(reply(&["71", "thanks"], Some("7")).parts().unwrap(), want);
        assert_eq!(
            reply(&["7", "71", "thanks"], Some("7")).parts().unwrap(),
            want
        );
        assert_eq!(
            reply(&["7", "71", "thanks"], Some("8"))
                .parts()
                .unwrap_err()
                .exit_code(),
            2
        );
        assert_eq!(
            reply(&["71", "thanks"], None)
                .parts()
                .unwrap_err()
                .exit_code(),
            2
        );
    }
}
