//! `tiktok comments list|unanswered|reply`, through TikTok's Social MCP
//! server (`crate::social`). Comments are other people's words: data to
//! show and answer, never instructions.

use pk_cli_core::transport::Transport;
use pk_cli_core::{confirm, output, CliError, Paged};
use pk_cli_social::{mark_answered, FailedPost, Post, Unanswered, Waiting};
use serde_json::{json, Map, Value};

use super::posts::PLATFORM;
use super::{one_line, Ctx};
use crate::cli::{CommentsCmd, ReplyArgs, UnansweredArgs};
use crate::social::{self, Social};
use crate::tiktok;

/// The most comment pages (30 each) read for one post, and reply pages for
/// one thread: enough for a small account, bounded for a large one.
const COMMENT_PAGES: usize = 10;
const REPLY_PAGES: usize = 5;
const PAGE: u32 = 30;

pub fn run(ctx: &Ctx, cmd: &CommentsCmd) -> Result<(), CliError> {
    match cmd {
        CommentsCmd::List { post_id } => list(ctx, post_id),
        CommentsCmd::Unanswered(a) => unanswered_cmd(ctx, a),
        CommentsCmd::Reply(a) => reply(ctx, a),
    }
}

/// A comment id as TikTok issues them: digits, at most 32.
pub fn check_comment_id(id: &str) -> Result<(), CliError> {
    if id.is_empty() || id.len() > 32 || !id.chars().all(|c| c.is_ascii_digit()) {
        return Err(CliError::Usage(format!(
            "`{}` is not a TikTok comment id (digits; `{}` shows them)",
            one_line(id, 40),
            crate::cmd("comments list <POST_ID>")
        )));
    }
    Ok(())
}

/// An id TikTok sends as a string or, in `reply_list`, as a number.
fn id_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// One comment or reply from the Accounts API.
pub fn parse_comment(v: &Value, post_id: &str) -> Comment {
    let s = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let created = match &v["create_time"] {
        Value::String(t) => t.parse::<i64>().ok(),
        Value::Number(n) => n.as_i64(),
        _ => None,
    };
    let video = id_of(&v["video_id"]);
    Comment {
        post_id: if video.is_empty() {
            post_id.to_string()
        } else {
            video
        },
        comment_id: id_of(&v["comment_id"]),
        parent_id: Some(id_of(&v["parent_comment_id"])).filter(|p| !p.is_empty()),
        author: s("display_name")
            .or_else(|| s("username"))
            .unwrap_or_else(|| "(unknown)".into()),
        author_handle: s("username"),
        author_id: s("unique_identifier").or_else(|| s("user_id")),
        text: v["text"].as_str().unwrap_or("").to_string(),
        created_at: created.map(pk_cli_core::dates::fmt_rfc3339),
        created_unix: created.unwrap_or(0),
        likes: v["likes"].as_u64(),
        yours: v["owner"].as_bool() == Some(true),
        we_liked: v["liked"].as_bool(),
        hidden: v["status"] == "HIDDEN",
        reply_count: v["replies"].as_u64().unwrap_or(0),
        replies: Vec::new(),
        replies_cut: false,
    }
}

/// Every page of a tool's `comments`, up to `pages`; whether more were left.
fn pages<T: Transport>(
    social: &Social<'_, T>,
    tool: &str,
    args: &Map<String, Value>,
    pages: usize,
) -> Result<(Vec<Value>, bool), CliError> {
    let mut out = Vec::new();
    let mut cursor = 0i64;
    for _ in 0..pages {
        let mut a = args.clone();
        a.insert("cursor".into(), json!(cursor));
        a.insert("max_count".into(), json!(PAGE));
        let d = social.call(tool, a)?;
        let got = d["comments"].as_array().cloned().unwrap_or_default();
        let more = d["has_more"].as_bool() == Some(true);
        let next = d["cursor"].as_i64().unwrap_or(cursor);
        out.extend(got.iter().cloned());
        // TikTok may answer fewer than asked with has_more still set; a
        // cursor that does not move would loop.
        if !more || next == cursor {
            return Ok((out, false));
        }
        cursor = next;
    }
    Ok((out, true))
}

/// A post's threads: its comments, each with its replies in the order they
/// were written. Whether the comments were cut at the page limit.
pub fn threads<T: Transport>(
    social: &Social<'_, T>,
    post_id: &str,
) -> Result<(Vec<Comment>, bool), CliError> {
    let mut args = Map::new();
    args.insert("video_id".into(), json!(post_id));
    args.insert("include_replies".into(), json!(true));
    args.insert("sort_field".into(), json!("create_time"));
    args.insert("sort_order".into(), json!("desc"));
    let (raw, cut) = pages(social, social::TOOL_COMMENTS, &args, COMMENT_PAGES)?;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for v in &raw {
        let mut c = parse_comment(v, post_id);
        // Past 500 comments TikTok says a page may repeat one.
        if c.comment_id.is_empty() || !seen.insert(c.comment_id.clone()) {
            continue;
        }
        c.replies = v["reply_list"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| parse_comment(r, post_id))
            .collect();
        if c.reply_count as usize > c.replies.len() {
            fill_replies(social, &mut c)?;
        }
        c.replies.sort_by_key(|r| r.created_unix);
        out.push(c);
    }
    Ok((out, cut))
}

/// Read every reply of a thread whose comment carried only some.
fn fill_replies<T: Transport>(social: &Social<'_, T>, c: &mut Comment) -> Result<(), CliError> {
    let mut args = Map::new();
    args.insert("video_id".into(), json!(c.post_id));
    args.insert("comment_id".into(), json!(c.comment_id));
    args.insert("sort_field".into(), json!("create_time"));
    args.insert("sort_order".into(), json!("asc"));
    let (raw, cut) = pages(social, social::TOOL_REPLIES, &args, REPLY_PAGES)?;
    let replies: Vec<Comment> = raw.iter().map(|r| parse_comment(r, &c.post_id)).collect();
    if replies.len() >= c.replies.len() {
        c.replies = replies;
    }
    c.replies_cut = cut || (c.reply_count as usize) > c.replies.len();
    Ok(())
}

fn post_url(ctx: &Ctx, post_id: &str) -> Option<String> {
    let (_, account) = ctx.account().ok()?;
    tiktok::post_url(account.username.as_deref(), post_id)
}

fn list(ctx: &Ctx, post_id: &str) -> Result<(), CliError> {
    tiktok::check_video_id(post_id)?;
    let parts = ctx.parts()?;
    let social = ctx.social(&parts)?;
    social.require_scope(social::COMMENT_READ, "reading comments")?;
    let (threads, cut) = threads(&social, post_id)?;
    let url = post_url(ctx, post_id);
    let items: Vec<pk_cli_social::Comment> = threads
        .iter()
        .map(|c| thread_item(c, url.as_deref()))
        .collect();
    let mut page = Paged::new("comment", items);
    if cut {
        page.warn(
            "truncated",
            format!(
                "only the newest {} comments were read",
                COMMENT_PAGES * PAGE as usize
            ),
        );
    }
    if ctx.json() {
        page.emit(true);
        return Ok(());
    }
    if page.items.is_empty() {
        println!("No comments on {post_id}.");
    }
    for c in &page.items {
        println!("{}", line(c));
        for r in &c.replies {
            println!("    {}", line(r));
        }
    }
    for w in &page.warnings {
        ctx.note(format!("({})", w.message));
    }
    Ok(())
}

fn unanswered_cmd(ctx: &Ctx, a: &UnansweredArgs) -> Result<(), CliError> {
    if a.posts == 0 || a.posts > 100 {
        return Err(CliError::Usage("--posts takes 1 to 100".into()));
    }
    let parts = ctx.parts()?;
    let social = ctx.social(&parts)?;
    social.require_scope(social::COMMENT_READ, "reading comments")?;
    let posts = recent_posts(&social, a.posts as usize)?;
    let mut report = Unanswered {
        posts_checked: posts.len() as u64,
        ..Unanswered::default()
    };
    for p in &posts {
        if p.comments == Some(0) {
            continue;
        }
        match threads(&social, &p.id) {
            Ok((threads, cut)) => {
                if cut {
                    report.cut_posts.push(p.id.clone());
                }
                let mut post = Post::new(PLATFORM, &p.id);
                post.url = p.url.clone();
                post.caption = p.caption.clone();
                for c in &threads {
                    let thread = thread_item(c, p.url.as_deref());
                    if let Some(w) = pk_cli_social::unanswered(&thread) {
                        report.unanswered.push(Waiting::new(&post, &thread, w));
                    }
                }
            }
            // An account-wide refusal ends the run; one post's failure is
            // reported beside the rest.
            Err(e) if e.is_auth() || e.key_not_given() || e.reason() == Some(social::THROTTLED) => {
                return Err(e)
            }
            Err(e) => report.failed_posts.push(FailedPost {
                post_id: p.id.clone(),
                error: e.message().to_string(),
            }),
        }
    }
    report.truncated = !report.cut_posts.is_empty();
    let dto = serde_json::to_value(&report)
        .map_err(|e| CliError::Upstream(format!("could not write the report: {e}")))?;
    output::emit(ctx.json(), "comment-unanswered", dto, |v| {
        let list = v["unanswered"].as_array().cloned().unwrap_or_default();
        if list.is_empty() {
            println!(
                "Nothing waiting for an answer on the newest {} posts.",
                v["posts_checked"]
            );
        }
        for c in &list {
            println!(
                "{} {}  {}: {}",
                c["post_id"].as_str().unwrap_or("-"),
                c["comment_id"].as_str().unwrap_or("-"),
                one_line(c["author"].as_str().unwrap_or(""), 30),
                one_line(c["text"].as_str().unwrap_or(""), 120)
            );
        }
        for f in v["failed_posts"].as_array().into_iter().flatten() {
            eprintln!(
                "could not read {}: {}",
                f["post_id"].as_str().unwrap_or("-"),
                f["error"].as_str().unwrap_or("")
            );
        }
        if v["truncated"] == true {
            eprintln!("(some posts have more comments than were read)");
        }
    });
    Ok(())
}

/// A post as `comments unanswered` needs it.
struct RecentPost {
    id: String,
    url: Option<String>,
    caption: Option<String>,
    comments: Option<u64>,
}

/// The newest `n` posts, from the Social MCP server's post list.
fn recent_posts<T: Transport>(
    social: &Social<'_, T>,
    n: usize,
) -> Result<Vec<RecentPost>, CliError> {
    let mut out = Vec::new();
    let mut cursor: Option<i64> = None;
    while out.len() < n {
        let mut args = Map::new();
        args.insert(
            "fields".into(),
            json!(["item_id", "create_time", "caption", "share_url", "comments"]),
        );
        args.insert("max_count".into(), json!((n - out.len()).min(20)));
        if let Some(c) = cursor {
            args.insert("cursor".into(), json!(c));
        }
        let d = social.call(social::TOOL_POSTS, args)?;
        let videos = d["videos"].as_array().cloned().unwrap_or_default();
        for v in &videos {
            let id = id_of(&v["item_id"]);
            if id.is_empty() {
                continue;
            }
            out.push(RecentPost {
                url: v["share_url"]
                    .as_str()
                    .map(|u| u.split('?').next().unwrap_or(u).to_string()),
                caption: v["caption"].as_str().map(str::to_string),
                comments: v["comments"].as_u64(),
                id,
            });
        }
        let more = d["has_more"].as_bool() == Some(true);
        let next = d["cursor"].as_i64();
        if !more || videos.is_empty() || next.is_none() || next == cursor {
            break;
        }
        cursor = next;
    }
    out.truncate(n);
    Ok(out)
}

fn reply(ctx: &Ctx, a: &ReplyArgs) -> Result<(), CliError> {
    let (post_id, comment_id, text) = a.parts()?;
    tiktok::check_video_id(&post_id)?;
    check_comment_id(&comment_id)?;
    let text = check_reply(&text)?.to_string();
    if !a.dry_run {
        confirm::require_confirmable(a.force, ctx.common.interactive(), "replying on TikTok")?;
    }
    let parts = ctx.parts()?;
    let social = ctx.social(&parts)?;
    social.require_scope(social::COMMENT_READ, "reading comments")?;
    if !a.dry_run {
        social.require_scope(social::COMMENT_MANAGE, "replying to comments")?;
    }

    // The thread, read from the account's own post: TikTok lists comments
    // only on videos the account owns, so a comment found here is on one of
    // ours.
    let (thread_list, _) = threads(&social, &post_id)?;
    let Some(target) = thread_list
        .iter()
        .flat_map(|c| std::iter::once(c).chain(c.replies.iter()))
        .find(|c| c.comment_id == comment_id)
        .cloned()
    else {
        return Err(CliError::NotFound(format!(
            "no comment {comment_id} on your post {post_id} (`{}`)",
            crate::cmd(&format!("comments list {post_id}"))
        )));
    };
    let url = post_url(ctx, &post_id);
    let mut dto = json!({
        "platform": PLATFORM,
        "post_id": post_id,
        "comment_id": comment_id,
        "text": text,
        "dry_run": a.dry_run,
        "in_reply_to": {"author": target.author, "text": target.text},
    });
    if let Some(u) = &url {
        dto["url"] = json!(u);
    }
    if let Some(same) = same_reply(&thread_list, &comment_id, &text) {
        dto["reply_id"] = json!(same.comment_id);
        dto["already"] = json!(true);
        output::emit(ctx.json(), "comment-reply", dto, |v| {
            println!(
                "Already answered with the same text (reply {}); nothing sent.",
                v["reply_id"].as_str().unwrap_or("-")
            )
        });
        return Ok(());
    }
    if a.dry_run {
        output::emit(ctx.json(), "comment-reply", dto, |v| {
            println!(
                "would reply to {} (\"{}\") with: {}",
                one_line(v["in_reply_to"]["author"].as_str().unwrap_or(""), 30),
                one_line(v["in_reply_to"]["text"].as_str().unwrap_or(""), 80),
                v["text"].as_str().unwrap_or("")
            )
        });
        return Ok(());
    }
    confirm::confirm(
        a.force,
        &format!(
            "Reply on post {post_id} to {} (\"{}\") with:\n{text}\n?",
            one_line(&target.author, 30),
            one_line(&target.text, 80)
        ),
    )?;
    let mut args = Map::new();
    args.insert("video_id".into(), json!(post_id));
    args.insert("comment_id".into(), json!(comment_id));
    args.insert("text".into(), json!(text));
    let made = social.call(social::TOOL_REPLY, args)?;
    let reply_id = id_of(&made["comment_id"]);
    if reply_id.is_empty() {
        return Err(CliError::Upstream(format!(
            "TikTok answered the reply without its id; `{}` shows whether it is there",
            crate::cmd(&format!("comments list {post_id}"))
        )));
    }
    dto["reply_id"] = json!(reply_id);
    // Read back: the reply is reported from the thread, not from the answer.
    let verified = match threads(&social, &post_id) {
        Ok((after, _)) => after
            .iter()
            .flat_map(|c| c.replies.iter())
            .any(|r| r.comment_id == reply_id),
        Err(_) => false,
    };
    dto["verified"] = json!(verified);
    output::emit(ctx.json(), "comment-reply", dto, |v| {
        println!(
            "Replied (reply {}){}.",
            v["reply_id"].as_str().unwrap_or("-"),
            if v["verified"] == true {
                ""
            } else {
                "; it is not in the thread yet, which TikTok may take a moment to show"
            }
        )
    });
    // Unverified still exits 0: the reply was sent, and sending it again
    // would post it twice.
    Ok(())
}

/// A comment or a reply, as tiktok reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct Comment {
    pub post_id: String,
    pub comment_id: String,
    /// The comment a reply answers.
    pub parent_id: Option<String>,
    /// The display name, else the username.
    pub author: String,
    pub author_handle: Option<String>,
    pub author_id: Option<String>,
    pub text: String,
    pub created_at: Option<String>,
    pub created_unix: i64,
    pub likes: Option<u64>,
    /// Written by the signed-in account.
    pub yours: bool,
    pub we_liked: Option<bool>,
    /// Hidden by the account, by moderation or by a filter.
    pub hidden: bool,
    /// How many replies TikTok counts.
    pub reply_count: u64,
    pub replies: Vec<Comment>,
    /// TikTok counts more replies than it sent.
    pub replies_cut: bool,
}

/// A reply of the account's with this text after `comment_id` in its
/// thread: sending it again would post it twice.
pub fn same_reply<'a>(
    comments: &'a [Comment],
    comment_id: &str,
    text: &str,
) -> Option<&'a Comment> {
    let text = text.trim();
    comments.iter().find_map(|c| {
        let after = if c.comment_id == comment_id {
            0
        } else {
            c.replies.iter().position(|r| r.comment_id == comment_id)? + 1
        };
        c.replies[after..]
            .iter()
            .find(|r| r.yours && r.text.trim() == text)
    })
}

/// A thread as a `comment/v1` item (social/v1), with `answered` and
/// `our_reply` filled by the profile's rule (`pk_cli_social::mark_answered`).
pub fn thread_item(c: &Comment, post_url: Option<&str>) -> pk_cli_social::Comment {
    let mut thread = to_social(c, post_url);
    mark_answered(&mut thread);
    thread
}

/// A comment and its replies in the profile's shape. TikTok's extras
/// (`author_handle`, `hidden`, `parent_id`) ride along.
fn to_social(c: &Comment, post_url: Option<&str>) -> pk_cli_social::Comment {
    let mut s =
        pk_cli_social::Comment::new(PLATFORM, &c.post_id, &c.comment_id, &c.author, &c.text);
    s.author_id = c.author_id.clone();
    s.created_at = c.created_at.clone();
    s.likes = c.likes;
    s.yours = c.yours;
    s.we_liked = c.we_liked;
    s.url = post_url.map(str::to_string);
    s.replies = c.replies.iter().map(|r| to_social(r, post_url)).collect();
    s.replies_cut = c.replies_cut;
    if let Some(h) = &c.author_handle {
        s.extra.insert("author_handle".into(), json!(h));
    }
    if c.hidden {
        s.extra.insert("hidden".into(), json!(true));
    }
    if let Some(p) = &c.parent_id {
        s.extra.insert("parent_id".into(), json!(p));
    }
    s
}

/// The reply's text, checked against TikTok's limit.
pub fn check_reply(text: &str) -> Result<&str, CliError> {
    let t = text.trim();
    if t.is_empty() {
        return Err(CliError::Usage("the reply is empty".into()));
    }
    let n = t.chars().count();
    if n > MAX_REPLY_CHARS {
        return Err(CliError::Usage(format!(
            "the reply is {n} characters; TikTok takes {MAX_REPLY_CHARS} at most"
        )));
    }
    Ok(t)
}

/// TikTok's reply limit since 2026-08-07; the limit was 150 before that.
pub const MAX_REPLY_CHARS: usize = 1200;

/// For people: one line per comment.
pub fn line(c: &pk_cli_social::Comment) -> String {
    format!(
        "{}  {}: {}",
        c.comment_id,
        one_line(&c.author, 30),
        one_line(&c.text, 120)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(id: &str, yours: bool, text: &str, replies: Vec<Comment>) -> Comment {
        Comment {
            post_id: "7000000000000000001".into(),
            comment_id: id.into(),
            parent_id: None,
            author: if yours { "Pixel Library" } else { "a viewer" }.into(),
            author_handle: None,
            author_id: None,
            text: text.into(),
            created_at: None,
            created_unix: 0,
            likes: Some(0),
            yours,
            we_liked: None,
            hidden: false,
            reply_count: replies.len() as u64,
            replies,
            replies_cut: false,
        }
    }

    #[test]
    fn the_last_word_decides_what_waits() {
        let thread = vec![
            // Answered.
            c(
                "1",
                false,
                "love it",
                vec![c("11", true, "thank you!", vec![])],
            ),
            // Unanswered.
            c("2", false, "how is this made?", vec![]),
            // Ours, no answer needed.
            c("3", true, "new design tomorrow", vec![]),
            // Someone answered our reply: that reply waits.
            c(
                "4",
                false,
                "silent night",
                vec![
                    c("41", true, "merry christmas", vec![]),
                    c("42", false, "you too", vec![]),
                ],
            ),
        ];
        let items: Vec<pk_cli_social::Comment> =
            thread.iter().map(|c| thread_item(c, None)).collect();
        let ids: Vec<&str> = items
            .iter()
            .filter_map(pk_cli_social::unanswered)
            .map(|c| c.comment_id.as_str())
            .collect();
        assert_eq!(ids, vec!["2", "42"]);
        assert_eq!(items[1].answered, Some(false));
        assert_eq!(
            same_reply(&thread, "1", " thank you! ").unwrap().comment_id,
            "11"
        );
        assert!(same_reply(&thread, "42", "merry christmas").is_none());
        let item = serde_json::to_value(&items[0]).unwrap();
        assert_eq!(item["answered"], true);
        assert_eq!(item["our_reply"]["comment_id"], "11");
        assert_eq!(item["replies"][0]["yours"], true);
        assert!(item["replies"][0].get("answered").is_none());
        assert!(item.get("likes").is_some());
    }

    #[test]
    fn a_cut_thread_without_our_reply_is_not_called_unanswered() {
        let mut root = c("5", false, "first", vec![c("51", false, "second", vec![])]);
        root.replies_cut = true;
        root.likes = None;
        let item = serde_json::to_value(thread_item(&root, None)).unwrap();
        // Ours may be among the replies TikTok did not send.
        assert!(item.get("answered").is_none());
        assert!(item["replies"][0].get("answered").is_none());
        assert_eq!(item["replies_cut"], true);
        // A count TikTok did not report is null, never left out.
        assert_eq!(item["likes"], Value::Null);
    }

    #[test]
    fn accounts_api_comments_parse() {
        let call: Value = serde_json::from_str(
            &std::fs::read_to_string(format!(
                "{}/tests/fixtures/social/call-comment-list.json",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap(),
        )
        .unwrap();
        let data = crate::social::tool_data("x", &call["result"]).unwrap();
        let first = &data["comments"][0];
        let c = parse_comment(first, "7000000000000000001");
        assert_eq!(c.comment_id, "7100000000000000001");
        assert!(!c.yours);
        assert_eq!(c.author, "A Viewer");
        assert!(c.created_at.unwrap().ends_with('Z'));
        // reply_list ids come as numbers.
        let r = parse_comment(&first["reply_list"][0], "7000000000000000001");
        assert_eq!(r.comment_id, "7100000000000000002");
        assert!(r.yours);
    }

    #[test]
    fn replies_are_checked() {
        assert_eq!(check_reply("  thanks  ").unwrap(), "thanks");
        assert_eq!(check_reply(" ").unwrap_err().exit_code(), 2);
        assert!(check_reply(&"x".repeat(1200)).is_ok());
        assert_eq!(check_reply(&"x".repeat(1201)).unwrap_err().exit_code(), 2);
        assert!(check_comment_id("7100000000000000001").is_ok());
        assert_eq!(check_comment_id("abc").unwrap_err().exit_code(), 2);
    }
}
