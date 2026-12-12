//! `tiktok posts create|status|list|get`.

use std::path::Path;
use std::time::{Duration, Instant};

use pk_cli_core::transport::{HttpRequest, Transport};
use pk_cli_core::{block_on, confirm, output, CliError, Paged, Reason};
use pk_cli_social::{platform, status};
use serde_json::{json, Map, Value};

use super::{one_line, Ctx};
use crate::cli::{CreateArgs, ListArgs, PostsCmd, StatusCmdArgs};
use crate::client::{self, Session};
use crate::history::{self, Record};
use crate::media::{self, ChunkPlan, Video};
use crate::{now, tiktok, BIN};

pub const PLATFORM: &str = platform::TIKTOK;

/// The video fields `posts list` and `posts get` ask for.
pub const VIDEO_FIELDS: &str = "id,create_time,title,video_description,duration,cover_image_url,share_url,embed_link,like_count,comment_count,share_count,view_count";

/// How long one upload request may take: a 64 MB chunk on a slow line.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(600);

/// TikTok allows 30 status reads a minute; one every five seconds stays
/// well under it.
const POLL_EVERY: Duration = Duration::from_secs(5);

pub fn run(ctx: &Ctx, cmd: &PostsCmd) -> Result<(), CliError> {
    match cmd {
        PostsCmd::Create(a) => create(ctx, a),
        PostsCmd::Status(a) => status(ctx, a),
        PostsCmd::List(a) => list(ctx, a),
        PostsCmd::Get { id } => get(ctx, id),
    }
}

/// What `posts create` will send, settled before anything is read from the
/// Keychain or sent.
#[derive(Debug, Clone)]
pub struct Plan {
    pub draft: bool,
    pub caption: Option<String>,
    pub privacy: Option<&'static str>,
    pub allow_comment: bool,
    pub allow_duet: bool,
    pub allow_stitch: bool,
    pub cover_ms: Option<u32>,
    pub your_brand: bool,
    pub branded_content: bool,
    pub ai_generated: bool,
}

impl Plan {
    pub fn from_args(a: &CreateArgs) -> Result<Plan, CliError> {
        if a.publish_at.is_some() {
            return Err(CliError::Usage(format!(
                "TikTok's API has no scheduling: run `{}` at the time the post should go up (a \
                 calendar runner or launchd does the waiting)",
                crate::cmd("posts create")
            )));
        }
        let caption = match (&a.caption, &a.caption_file) {
            (Some(c), _) => Some(c.clone()),
            (None, Some(p)) => Some(std::fs::read_to_string(p).map_err(|e| {
                CliError::Usage(format!("reading the caption from {}: {e}", p.display()))
            })?),
            (None, None) => None,
        }
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty());
        if let Some(c) = &caption {
            let units = c.encode_utf16().count();
            if units > tiktok::MAX_CAPTION_UTF16 {
                return Err(CliError::Usage(format!(
                    "the caption is {units} characters; TikTok takes {} at most",
                    tiktok::MAX_CAPTION_UTF16
                )));
            }
        }
        let privacy =
            match &a.privacy {
                Some(p) => Some(tiktok::privacy_level(p)?),
                None if a.draft => None,
                None => return Err(CliError::Usage(
                    "choose who sees it with --privacy (everyone, friends, followers or only-me), \
                     or send it as a --draft"
                        .into(),
                )),
            };
        if a.branded_content && privacy == Some("SELF_ONLY") {
            return Err(CliError::Usage(
                "branded content visibility cannot be set to private: choose everyone, friends \
                 or followers"
                    .into(),
            ));
        }
        Ok(Plan {
            draft: a.draft,
            caption,
            privacy,
            allow_comment: a.allow_comment,
            allow_duet: a.allow_duet,
            allow_stitch: a.allow_stitch,
            cover_ms: a.cover_ms,
            your_brand: a.your_brand,
            branded_content: a.branded_content,
            ai_generated: a.ai_generated,
        })
    }

    pub fn mode(&self) -> &'static str {
        if self.draft {
            "draft"
        } else {
            "direct"
        }
    }

    /// The init request's body.
    pub fn init_body(&self, video: &Video) -> Value {
        let chunks = ChunkPlan::for_size(video.size);
        let source = json!({
            "source": "FILE_UPLOAD",
            "video_size": video.size,
            "chunk_size": chunks.chunk_size,
            "total_chunk_count": chunks.total_chunk_count,
        });
        if self.draft {
            return json!({ "source_info": source });
        }
        let mut post = Map::new();
        post.insert("privacy_level".into(), json!(self.privacy));
        if let Some(c) = &self.caption {
            post.insert("title".into(), json!(c));
        }
        post.insert("disable_duet".into(), json!(!self.allow_duet));
        post.insert("disable_stitch".into(), json!(!self.allow_stitch));
        post.insert("disable_comment".into(), json!(!self.allow_comment));
        if let Some(ms) = self.cover_ms {
            post.insert("video_cover_timestamp_ms".into(), json!(ms));
        }
        // Marked required in TikTok's table, though its examples leave them
        // out: always sent.
        post.insert("brand_content_toggle".into(), json!(self.branded_content));
        post.insert("brand_organic_toggle".into(), json!(self.your_brand));
        if self.ai_generated {
            post.insert("is_aigc".into(), json!(true));
        }
        json!({ "post_info": Value::Object(post), "source_info": source })
    }
}

/// What creator_info says about posting now, checked against the plan:
/// TikTok's guidelines have a client stop when the account cannot post,
/// offer only the privacy levels the account has, keep switched-off
/// interactions off, and hold a video to the account's longest.
pub fn check_creator(info: &Value, plan: &Plan, video: &Video) -> Result<(), CliError> {
    let options: Vec<&str> = info["privacy_level_options"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if let Some(p) = plan.privacy {
        if !options.is_empty() && !options.contains(&p) {
            let offered: Vec<&str> = options.iter().map(|o| tiktok::privacy_short(o)).collect();
            return Err(CliError::Usage(format!(
                "the account does not offer {} now; it offers {}",
                tiktok::privacy_short(p),
                offered.join(", ")
            )));
        }
    }
    let off = |field: &str| info[field].as_bool() == Some(true);
    for (asked, field, what) in [
        (plan.allow_comment, "comment_disabled", "comments"),
        (plan.allow_duet, "duet_disabled", "duets"),
        (plan.allow_stitch, "stitch_disabled", "stitches"),
    ] {
        if asked && off(field) {
            return Err(CliError::Usage(format!(
                "the account has {what} switched off in its TikTok privacy settings; drop \
                 --allow-{} or switch them on in the app",
                &what[..what.len() - 1]
            )));
        }
    }
    if let (Some(max), Some(secs)) = (
        info["max_video_post_duration_sec"].as_f64(),
        video.duration_secs,
    ) {
        if secs > max {
            return Err(CliError::Usage(format!(
                "the video is {secs:.1} s; this account may post {max:.0} s at most"
            )));
        }
    }
    Ok(())
}

fn create(ctx: &Ctx, a: &CreateArgs) -> Result<(), CliError> {
    // Everything that needs no Keychain and no network comes first.
    let plan = Plan::from_args(a)?;
    let video = media::inspect(&a.video)?;
    if !a.dry_run {
        confirm::require_confirmable(a.force, ctx.common.interactive(), "posting to TikTok")?;
    }
    let sha = history::file_sha256(&a.video)?;
    let history = ctx.history()?;
    let (_, cfg) = ctx.account()?;
    if !a.again {
        if let Some(prev) = history.by_hash(&sha)? {
            return Err(CliError::Usage(format!(
                "{} was sent before ({}, {}, publish id {}); pass --again to send it again",
                a.video.display(),
                prev.created_at,
                prev.status,
                prev.publish_id
            )));
        }
        if let Some(old) = ctx.unadopted_history(&cfg)? {
            if let Some(prev) = old.by_hash(&sha)? {
                return Err(CliError::Usage(format!(
                    "{} was sent before ({}, {}, publish id {}) by the account tiktok used \
                     before profiles, which no profile has adopted and may be this one",
                    a.video.display(),
                    prev.created_at,
                    prev.status,
                    prev.publish_id
                ))
                .with_remedy(format!(
                    "`{BIN} profiles adopt <NAME>` names that account; pass --again to send the \
                     video from this one"
                )));
            }
        }
    }
    let parts = ctx.parts()?;
    let session = ctx.session(&parts)?;
    let scope = if plan.draft {
        "video.upload"
    } else {
        "video.publish"
    };
    session.require_scope(scope, "this kind of post")?;

    // Direct Post shows the account it posts as and checks the plan against
    // what the account allows now. A draft has nothing to check: the app
    // asks for its settings.
    let creator = if plan.draft {
        None
    } else {
        let info = session.post_json(tiktok::CREATOR_INFO_PATH, &[], None)?;
        check_creator(&info, &plan, &video)?;
        Some(info)
    };
    let nickname = creator
        .as_ref()
        .and_then(|c| c["creator_nickname"].as_str().map(str::to_string))
        .or(cfg.display_name.clone())
        .unwrap_or_else(|| "the signed-in account".into());
    let username = creator
        .as_ref()
        .and_then(|c| c["creator_username"].as_str().map(str::to_string))
        .or(cfg.username.clone());

    let body = plan.init_body(&video);
    let file_name = a
        .video
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut dto = json!({
        "platform": PLATFORM,
        // `dry_run` exactly when the status says so; a real post is
        // processing until TikTok reports otherwise.
        "status": if a.dry_run { status::DRY_RUN } else { status::PROCESSING },
        "dry_run": a.dry_run,
        "caption": plan.caption,
        "video": file_name,
        "mode": plan.mode(),
        "privacy": plan.privacy,
        "creator_nickname": nickname,
        "username": username,
        "bytes": video.size,
        "duration_secs": video.duration_secs,
        "declaration": tiktok::declaration(plan.branded_content),
    });
    if let Some(label) = tiktok::commercial_label(plan.your_brand, plan.branded_content) {
        dto["label"] = json!(label);
    }
    drop_nulls(&mut dto);
    if a.dry_run {
        dto["request"] = body;
        output::emit(ctx.json(), "post-create", dto, |v| render_plan(v, true));
        return Ok(());
    }

    let prompt = prompt_text(&dto, &plan);
    if a.force {
        // The declaration is part of posting, asked or not.
        ctx.note(tiktok::declaration(plan.branded_content));
    }
    confirm::confirm(a.force, &prompt)?;

    let path = if plan.draft {
        tiktok::DRAFT_PATH
    } else {
        tiktok::DIRECT_POST_PATH
    };
    let init = session.post_json(path, &[], Some(&body))?;
    let publish_id = init["publish_id"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| CliError::Upstream("TikTok's answer carried no publish_id".into()))?
        .to_string();
    let upload_url = init["upload_url"]
        .as_str()
        .filter(|u| !u.is_empty())
        .ok_or_else(|| CliError::Upstream("TikTok's answer carried no upload_url".into()))?
        .to_string();
    let mut record = Record {
        publish_id: publish_id.clone(),
        mode: plan.mode().into(),
        video: file_name,
        sha256: sha,
        caption: plan.caption.clone(),
        privacy: plan.privacy.map(str::to_string),
        created_at: pk_cli_core::dates::fmt_rfc3339(now() as i64),
        status: "uploading".into(),
        ..Record::default()
    };
    // The video goes only after this: stopped here, TikTok has no post.
    ctx.record_post(ctx.profile()?, &cfg, &record, a.again)
        .inspect_err(|_| eprintln!("note: nothing was sent to TikTok"))?;
    dto["publish_id"] = json!(publish_id);

    upload(
        session.transport(),
        &upload_url,
        &a.video,
        &video,
        |done, total| {
            if total > 1 {
                ctx.note(format!("uploaded chunk {done} of {total}"));
            }
        },
    )?;

    let wait = if a.no_wait {
        Duration::ZERO
    } else {
        Duration::from_secs(a.wait_secs)
    };
    let fetched = poll(&session, &publish_id, wait, |_| {});
    let outcome = fetched.and_then(|d| outcome(&d, &record, username.as_deref()));
    match outcome {
        Ok(o) => {
            o.apply(&mut dto);
            record.status = o.status.to_string();
            record.post_id = o.id.clone();
            record.url = o.url.clone();
            ctx.update_post(&record);
            output::emit(ctx.json(), "post-create", dto, |v| render_plan(v, false));
            Ok(())
        }
        Err(e) => {
            record.status = "failed".into();
            ctx.update_post(&record);
            Err(e)
        }
    }
}

fn prompt_text(dto: &Value, plan: &Plan) -> String {
    let mut lines = Vec::new();
    let creator = dto["creator_nickname"].as_str().unwrap_or("-");
    if plan.draft {
        lines.push(format!(
            "Send {} to the TikTok inbox of {creator} as a draft, to post from the app?",
            dto["video"].as_str().unwrap_or("the video")
        ));
    } else {
        lines.push(format!(
            "Post {} to TikTok as {creator}, visible to {}; comments {}, duets {}, stitches {}?",
            dto["video"].as_str().unwrap_or("the video"),
            tiktok::privacy_short(plan.privacy.unwrap_or("-")),
            on_off(plan.allow_comment),
            on_off(plan.allow_duet),
            on_off(plan.allow_stitch),
        ));
        if let Some(c) = &plan.caption {
            lines.push(format!("Caption: {}", one_line(c, 200)));
        }
    }
    if let Some(l) = dto["label"].as_str() {
        lines.push(l.to_string());
    }
    lines.push(tiktok::declaration(plan.branded_content));
    lines.join("\n")
}

fn on_off(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

fn render_plan(v: &Value, dry: bool) {
    let video = v["video"].as_str().unwrap_or("-");
    let creator = v["creator_nickname"].as_str().unwrap_or("-");
    if dry {
        if v["mode"] == "draft" {
            println!("would send {video} to the TikTok inbox of {creator} as a draft");
        } else {
            println!(
                "would post {video} as {creator}, visible to {}",
                tiktok::privacy_short(v["privacy"].as_str().unwrap_or("-"))
            );
        }
        println!("{}", v["declaration"].as_str().unwrap_or(""));
        return;
    }
    let publish_id = v["publish_id"].as_str().unwrap_or("-");
    match v["status"].as_str().unwrap_or("") {
        "published" => println!(
            "posted: {} (post {})",
            v["url"].as_str().unwrap_or("-"),
            v["id"].as_str().unwrap_or("-")
        ),
        "draft" => {
            println!(
                "sent to the TikTok inbox of {creator}: open the notification in the app to post it \
                 (publish id {publish_id})"
            );
            if let Some(c) = v["caption"].as_str() {
                println!("caption to paste: {c}");
            }
        }
        "private" => println!(
            "posted as only-me (publish id {publish_id}); TikTok gives a private post no id or \
             address"
        ),
        _ => println!(
            "TikTok is still processing it (publish id {publish_id}); `{}` reads it later",
            crate::cmd(&format!("posts status {publish_id}"))
        ),
    }
}

/// Send the file to `upload_url` in TikTok's chunks, in order. Each chunk
/// but the last answers 206, the last 201.
pub fn upload<T: Transport>(
    transport: &T,
    upload_url: &str,
    path: &Path,
    video: &Video,
    mut progress: impl FnMut(u64, u64),
) -> Result<(), CliError> {
    pk_cli_core::transport::require_secure_url(upload_url).map_err(|_| {
        CliError::Upstream("TikTok's upload address is not https; nothing was sent".into())
    })?;
    let plan = ChunkPlan::for_size(video.size);
    let ranges = plan.ranges(video.size);
    let total = ranges.len() as u64;
    for (i, (first, last)) in ranges.into_iter().enumerate() {
        let bytes = media::read_range(path, first, last)?;
        let len = bytes.len();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let req = HttpRequest::new("PUT", upload_url)
                .header("Content-Type", video.content_type)
                .header("Content-Length", len.to_string())
                .header(
                    "Content-Range",
                    format!("bytes {first}-{last}/{}", video.size),
                )
                .user_agent(BIN, env!("CARGO_PKG_VERSION"))
                .bytes(bytes.clone())
                .timeout(UPLOAD_TIMEOUT);
            let resp = block_on(transport.send(req))?;
            match resp.status {
                200 | 201 | 206 => break,
                500..=599 if attempt < 3 => {
                    std::thread::sleep(Duration::from_secs(2 << attempt));
                }
                403 => {
                    return Err(CliError::Upstream(
                        "TikTok's upload address expired (it lasts an hour); nothing was posted"
                            .into(),
                    )
                    .with_remedy(format!("`{}` again", crate::cmd("posts create"))))
                }
                status => {
                    return Err(CliError::Upstream(format!(
                        "TikTok refused chunk {} of {total} with {status}",
                        i + 1
                    ))
                    .because(Reason::BadRequest))
                }
            }
        }
        progress(i as u64 + 1, total);
    }
    Ok(())
}

/// Read the status until TikTok is done with it or `wait` runs out.
/// `PROCESSING_*` and a completed post still waiting for moderation keep it
/// going.
pub fn poll<T: Transport>(
    session: &Session<'_, T>,
    publish_id: &str,
    wait: Duration,
    mut on_read: impl FnMut(&Value),
) -> Result<Value, CliError> {
    let start = Instant::now();
    loop {
        let d = session.post_json(
            tiktok::STATUS_PATH,
            &[],
            Some(&json!({ "publish_id": publish_id })),
        )?;
        on_read(&d);
        let status = d["status"].as_str().unwrap_or("");
        let settled = match status {
            "FAILED" | "SEND_TO_USER_INBOX" => true,
            "PUBLISH_COMPLETE" => !post_ids(&d).is_empty(),
            _ => false,
        };
        if settled || start.elapsed() + POLL_EVERY > wait {
            return Ok(d);
        }
        (session.sleep)(POLL_EVERY);
    }
}

/// The ids in `publicaly_available_post_id` (TikTok's spelling), as
/// strings: they pass 2^53.
pub fn post_ids(d: &Value) -> Vec<String> {
    d["publicaly_available_post_id"]
        .as_array()
        .or_else(|| d["publicly_available_post_id"].as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| match v {
                    Value::Number(n) => Some(n.to_string()),
                    Value::String(s) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// social/v1 omits what is not known rather than sending `null`: a draft
/// has no privacy, a video whose length could not be read no duration.
fn drop_nulls(dto: &mut Value) {
    if let Some(m) = dto.as_object_mut() {
        m.retain(|_, v| !v.is_null());
    }
}

/// What a status read means for `post-create/v1`.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub status: &'static str,
    pub id: Option<String>,
    pub url: Option<String>,
    pub tiktok_status: String,
    pub note: Option<String>,
}

impl Outcome {
    fn apply(&self, dto: &mut Value) {
        dto["status"] = json!(self.status);
        if let Some(id) = &self.id {
            dto["id"] = json!(id);
        }
        if let Some(u) = &self.url {
            dto["url"] = json!(u);
        }
        dto["tiktok_status"] = json!(self.tiktok_status);
        if let Some(n) = &self.note {
            dto["note"] = json!(n);
        }
    }
}

/// Map TikTok's status onto the shared `status` values. `FAILED` is an
/// error naming TikTok's `fail_reason`.
pub fn outcome(d: &Value, record: &Record, username: Option<&str>) -> Result<Outcome, CliError> {
    let tiktok_status = d["status"].as_str().unwrap_or("").to_string();
    let ids = post_ids(d);
    let mk = |status, id: Option<String>, note: Option<&str>| {
        let url = id.as_deref().and_then(|i| tiktok::post_url(username, i));
        Outcome {
            status,
            id,
            url,
            tiktok_status: tiktok_status.clone(),
            note: note.map(str::to_string),
        }
    };
    Ok(match tiktok_status.as_str() {
        "FAILED" => {
            let reason = client::printable(d["fail_reason"].as_str().unwrap_or("unknown"), 80);
            let retry = matches!(reason.as_str(), "internal" | "video_pull_failed");
            let e = CliError::Upstream(format!(
                "TikTok could not post publish id {} ({reason})",
                record.publish_id
            ));
            return Err(if retry {
                e.with_remedy("TikTok calls this retryable: send it again with --again")
            } else {
                e.because(client::POSTING_REFUSED)
            });
        }
        "SEND_TO_USER_INBOX" => mk(
            status::DRAFT,
            None,
            Some("open the TikTok app's inbox notification to finish the post"),
        ),
        "PUBLISH_COMPLETE" if !ids.is_empty() => {
            mk(status::PUBLISHED, ids.into_iter().next(), None)
        }
        "PUBLISH_COMPLETE" if record.privacy.as_deref() == Some("SELF_ONLY") => mk(
            status::PRIVATE,
            None,
            Some("posted as only-me; TikTok gives a private post no id or address"),
        ),
        "PUBLISH_COMPLETE" => mk(
            status::PROCESSING,
            None,
            Some("posted; TikTok gives the id once moderation passes, usually within a minute"),
        ),
        _ => mk(status::PROCESSING, None, None),
    })
}

fn status(ctx: &Ctx, a: &StatusCmdArgs) -> Result<(), CliError> {
    let history = ctx.history()?;
    let record = match (&a.publish_id, &a.video) {
        (Some(id), _) => {
            check_publish_id(id)?;
            history.by_publish_id(id)?.unwrap_or(Record {
                publish_id: id.clone(),
                ..Record::default()
            })
        }
        (None, Some(path)) => {
            let sha = history::file_sha256(path)?;
            history.by_hash(&sha)?.ok_or_else(|| {
                CliError::NotFound(format!(
                    "{} was never sent from this machine",
                    path.display()
                ))
            })?
        }
        (None, None) => unreachable!("clap requires one"),
    };
    let (_, cfg) = ctx.account()?;
    let parts = ctx.parts()?;
    let session = ctx.session(&parts)?;
    let wait = if a.wait {
        Duration::from_secs(a.wait_secs)
    } else {
        Duration::ZERO
    };
    let d = poll(&session, &record.publish_id, wait, |_| {})?;
    let o = outcome(&d, &record, cfg.username.as_deref());
    let mut dto = json!({
        "platform": PLATFORM,
        "publish_id": record.publish_id,
        "dry_run": false,
    });
    if !record.video.is_empty() {
        dto["video"] = json!(record.video);
        dto["mode"] = json!(record.mode);
        dto["caption"] = json!(record.caption);
        dto["privacy"] = json!(record.privacy);
    }
    if let Some(b) = d["uploaded_bytes"].as_u64() {
        dto["uploaded_bytes"] = json!(b);
    }
    drop_nulls(&mut dto);
    match o {
        Ok(o) => {
            o.apply(&mut dto);
            if !record.video.is_empty() {
                let mut r = record.clone();
                r.status = o.status.into();
                r.post_id = o.id.clone().or(r.post_id);
                r.url = o.url.clone().or(r.url);
                ctx.update_post(&r);
            }
            output::emit(ctx.json(), "post-create", dto, |v| {
                println!(
                    "{}  {}{}",
                    v["publish_id"].as_str().unwrap_or("-"),
                    v["status"].as_str().unwrap_or("-"),
                    v["url"]
                        .as_str()
                        .map(|u| format!("  {u}"))
                        .unwrap_or_default()
                );
                if let Some(n) = v["note"].as_str() {
                    println!("{n}");
                }
            });
            Ok(())
        }
        Err(e) => {
            if !record.video.is_empty() {
                let mut r = record.clone();
                r.status = "failed".into();
                ctx.update_post(&r);
            }
            Err(e)
        }
    }
}

/// A publish id as TikTok issues them (`v_pub_file~v2-1.123`,
/// `v_inbox_file~v2.123`): at most 64 characters, no spaces or slashes.
pub fn check_publish_id(id: &str) -> Result<(), CliError> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_~.-".contains(c));
    if ok {
        Ok(())
    } else {
        Err(CliError::Usage(format!(
            "`{}` is not a TikTok publish id (`{}` answers one)",
            one_line(id, 70),
            crate::cmd("posts create")
        )))
    }
}

/// A Display API video as a `post-list/v1` item.
pub fn post_item(v: &Value, username: Option<&str>) -> Value {
    let id = match &v["id"] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    let mut item = Map::new();
    item.insert("platform".into(), json!(PLATFORM));
    item.insert("id".into(), json!(id));
    let url = v["share_url"]
        .as_str()
        .map(strip_tracking)
        .or_else(|| tiktok::post_url(username, &id));
    if let Some(u) = url {
        item.insert("url".into(), json!(u));
    }
    if let Some(t) = v["create_time"].as_i64() {
        item.insert(
            "published_at".into(),
            json!(pk_cli_core::dates::fmt_rfc3339(t)),
        );
    }
    let caption = v["video_description"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| v["title"].as_str().filter(|s| !s.is_empty()));
    if let Some(c) = caption {
        item.insert("caption".into(), json!(c));
    }
    if let Some(t) = v["title"].as_str().filter(|s| !s.is_empty()) {
        item.insert("title".into(), json!(t));
    }
    item.insert("kind".into(), json!("video"));
    // The Display API answers public posts only.
    item.insert("visibility".into(), json!("public"));
    // social/v1: the five counts are always there, null when not reported
    // (TikTok reports no saves).
    for (field, name) in [
        ("view_count", "views"),
        ("like_count", "likes"),
        ("comment_count", "comments"),
        ("share_count", "shares"),
        ("", "saves"),
    ] {
        item.insert(name.into(), json!(v.get(field).and_then(Value::as_u64)));
    }
    if let Some(d) = v["duration"].as_u64() {
        item.insert("duration_secs".into(), json!(d));
    }
    if let Some(c) = v["cover_image_url"].as_str() {
        item.insert("cover_url".into(), json!(c));
    }
    Value::Object(item)
}

/// A share address without TikTok's tracking parameters.
fn strip_tracking(url: &str) -> String {
    url.split('?').next().unwrap_or(url).to_string()
}

/// The warning every TikTok post list carries: the Display API lists
/// public posts only.
pub const PUBLIC_ONLY: &str = "public-only";

fn list(ctx: &Ctx, a: &ListArgs) -> Result<(), CliError> {
    a.range.validate()?;
    let limit = a.range.limit.unwrap_or(20) as usize;
    if limit == 0 {
        return Err(CliError::Usage("--limit must be at least 1".into()));
    }
    let mut cursor = match &a.cursor {
        Some(c) => Some(
            c.parse::<i64>()
                .map_err(|_| CliError::Usage("--cursor takes the number a list answered".into()))?,
        ),
        None => None,
    };
    let (_, cfg) = ctx.account()?;
    let parts = ctx.parts()?;
    let session = ctx.session(&parts)?;
    session.require_scope("video.list", "listing posts")?;
    let mut items = Vec::new();
    let mut next;
    'pages: loop {
        let mut body = json!({ "max_count": 20 });
        if let Some(c) = cursor {
            body["cursor"] = json!(c);
        }
        let d = session.post_json(
            tiktok::VIDEO_LIST_PATH,
            &[("fields", VIDEO_FIELDS.to_string())],
            Some(&body),
        )?;
        let videos = d["videos"].as_array().cloned().unwrap_or_default();
        let more = d["has_more"].as_bool() == Some(true);
        cursor = d["cursor"].as_i64();
        next = if more { cursor } else { None };
        for v in &videos {
            match in_range(v, &a.range) {
                Range::Newer => continue,
                // Newest first: past --since, nothing older belongs.
                Range::Older => {
                    next = None;
                    break 'pages;
                }
                Range::In => items.push(post_item(v, cfg.username.as_deref())),
            }
            if items.len() == limit {
                break 'pages;
            }
        }
        if !more || videos.is_empty() {
            break;
        }
    }
    let mut page = Paged::new("post", items);
    page.next_cursor = next.map(|c| c.to_string());
    page.warn(
        PUBLIC_ONLY,
        "TikTok's API lists public posts only: private posts and drafts are not here",
    );
    if ctx.json() {
        page.emit(true);
        return Ok(());
    }
    let rows: Vec<Value> = page
        .items
        .iter()
        .map(|i| {
            json!({
                "id": i["id"],
                "published": i["published_at"].as_str().map(|t| t.get(..10).unwrap_or(t)),
                "views": i["views"],
                "likes": i["likes"],
                "comments": i["comments"],
                "shares": i["shares"],
                "caption": one_line(i["caption"].as_str().unwrap_or(""), 40),
            })
        })
        .collect();
    output::table(&rows);
    if let Some(c) = &page.next_cursor {
        ctx.note(format!(
            "more: `{}`",
            crate::cmd(&format!("posts list --cursor {c}"))
        ));
    }
    ctx.note("(public posts only: TikTok's API does not list private posts or drafts)");
    Ok(())
}

enum Range {
    Newer,
    In,
    Older,
}

/// Where a video's UTC publish date falls against `--since` and `--until`.
fn in_range(v: &Value, range: &pk_cli_core::RangeArgs) -> Range {
    let Some(t) = v["create_time"].as_i64() else {
        return Range::In;
    };
    let day = pk_cli_core::dates::fmt_iso(pk_cli_core::dates::civil_from_unix(t));
    if range.until.as_deref().is_some_and(|u| day.as_str() > u) {
        Range::Newer
    } else if range.since.as_deref().is_some_and(|s| day.as_str() < s) {
        Range::Older
    } else {
        Range::In
    }
}

fn get(ctx: &Ctx, id: &str) -> Result<(), CliError> {
    tiktok::check_video_id(id)?;
    let (_, cfg) = ctx.account()?;
    let parts = ctx.parts()?;
    let session = ctx.session(&parts)?;
    session.require_scope("video.list", "reading a post")?;
    let d = session.post_json(
        tiktok::VIDEO_QUERY_PATH,
        &[("fields", VIDEO_FIELDS.to_string())],
        Some(&json!({ "filters": { "video_ids": [id] } })),
    )?;
    let v = d["videos"]
        .as_array()
        .and_then(|a| a.first())
        .cloned()
        .ok_or_else(|| {
            CliError::NotFound(format!(
                "no public post {id} on this account (TikTok's API reads public posts only)"
            ))
        })?;
    output::emit_one(ctx.json(), "post", post_item(&v, cfg.username.as_deref()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let text = std::fs::read_to_string(format!(
            "{}/tests/fixtures/tiktok/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn plan(draft: bool, privacy: Option<&'static str>) -> Plan {
        Plan {
            draft,
            caption: Some("Aurora over the fjord #pixelart".into()),
            privacy,
            allow_comment: true,
            allow_duet: false,
            allow_stitch: false,
            cover_ms: Some(1000),
            your_brand: false,
            branded_content: false,
            ai_generated: false,
        }
    }

    fn video(size: u64, secs: Option<f64>) -> Video {
        Video {
            size,
            content_type: "video/mp4",
            duration_secs: secs,
        }
    }

    #[test]
    fn a_direct_post_sends_every_setting_and_a_draft_only_the_file() {
        let direct = plan(false, Some("PUBLIC_TO_EVERYONE")).init_body(&video(4_000_000, None));
        let p = &direct["post_info"];
        assert_eq!(p["privacy_level"], "PUBLIC_TO_EVERYONE");
        assert_eq!(p["title"], "Aurora over the fjord #pixelart");
        assert_eq!(p["disable_comment"], false);
        assert_eq!(p["disable_duet"], true);
        assert_eq!(p["disable_stitch"], true);
        assert_eq!(p["brand_content_toggle"], false);
        assert_eq!(p["brand_organic_toggle"], false);
        assert_eq!(p["video_cover_timestamp_ms"], 1000);
        assert!(p.get("is_aigc").is_none());
        assert_eq!(direct["source_info"]["source"], "FILE_UPLOAD");
        assert_eq!(direct["source_info"]["total_chunk_count"], 1);
        let draft = plan(true, None).init_body(&video(4_000_000, None));
        assert!(draft.get("post_info").is_none());
        assert_eq!(draft["source_info"]["video_size"], 4_000_000);
    }

    #[test]
    fn creator_info_limits_the_plan() {
        let info = fixture("creator-info.json")["data"].clone();
        let ok = plan(false, Some("PUBLIC_TO_EVERYONE"));
        assert!(check_creator(&info, &ok, &video(1, Some(15.0))).is_ok());
        let e = check_creator(
            &info,
            &plan(false, Some("FOLLOWER_OF_CREATOR")),
            &video(1, None),
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.message().contains("offers everyone"), "{}", e.message());
        let long = check_creator(&info, &ok, &video(1, Some(900.0))).unwrap_err();
        assert!(long.message().contains("at most"), "{}", long.message());
        let mut stitch = ok.clone();
        stitch.allow_stitch = true;
        let e = check_creator(&info, &stitch, &video(1, None)).unwrap_err();
        assert!(e.message().contains("stitches"), "{}", e.message());
    }

    #[test]
    fn status_maps_onto_the_shared_values() {
        let rec = Record {
            publish_id: "v_pub_file~v2-1.000001".into(),
            privacy: Some("PUBLIC_TO_EVERYONE".into()),
            ..Record::default()
        };
        let done = fixture("status-complete.json")["data"].clone();
        let o = outcome(&done, &rec, Some("pixel.example")).unwrap();
        assert_eq!(o.status, "published");
        assert_eq!(o.id.as_deref(), Some("7000000000000000001"));
        assert_eq!(
            o.url.as_deref(),
            Some("https://www.tiktok.com/@pixel.example/video/7000000000000000001")
        );
        let inbox = fixture("status-inbox.json")["data"].clone();
        assert_eq!(outcome(&inbox, &rec, None).unwrap().status, "draft");
        let failed = fixture("status-failed.json")["data"].clone();
        let e = outcome(&failed, &rec, None).unwrap_err();
        assert_eq!(e.exit_code(), 5);
        assert!(
            e.message().contains("frame_rate_check_failed"),
            "{}",
            e.message()
        );
        let private = json!({"status": "PUBLISH_COMPLETE", "publicaly_available_post_id": []});
        let mut only_me = rec.clone();
        only_me.privacy = Some("SELF_ONLY".into());
        assert_eq!(outcome(&private, &only_me, None).unwrap().status, "private");
        assert_eq!(outcome(&private, &rec, None).unwrap().status, "processing");
    }

    #[test]
    fn list_items_follow_the_shared_shape() {
        let list = fixture("video-list.json");
        let v = &list["data"]["videos"][0];
        let item = post_item(v, Some("pixel.example"));
        assert_eq!(item["platform"], "tiktok");
        assert_eq!(item["id"], "7000000000000000001");
        assert_eq!(item["kind"], "video");
        assert_eq!(item["views"], 1200);
        assert!(item["saves"].is_null());
        assert!(item.as_object().unwrap().contains_key("saves"));
        assert_eq!(item["visibility"], "public");
        assert!(item["url"]
            .as_str()
            .unwrap()
            .starts_with("https://www.tiktok.com/@"));
        assert!(!item["url"].as_str().unwrap().contains('?'));
        assert!(item["published_at"].as_str().unwrap().ends_with('Z'));
    }

    #[test]
    fn publish_ids_are_checked_before_use() {
        assert!(check_publish_id("v_pub_file~v2-1.000000001").is_ok());
        assert!(check_publish_id("v_inbox_file~v2.000000001").is_ok());
        for bad in ["", "a b", "../x", &"x".repeat(65)] {
            assert_eq!(check_publish_id(bad).unwrap_err().exit_code(), 2);
        }
    }
}
