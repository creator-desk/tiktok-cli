# tiktok-cli (`tiktok`)

Post prepared videos to TikTok accounts and keep up with the comments on
them, from the command line. Each account is a profile, and every command
that acts on one names it with `--profile <NAME>`. It posts through TikTok's Content Posting API,
lists posts and their counts through the Display API, and reads and answers
comments through TikTok's Social MCP server. Every command takes `--json`;
every write takes `--dry-run`, and asks first unless `--force`. Conforms to
piekstra-cli spec v1 (cli-common's `DESIGN.md`) and its `social/v1` profile.

Unofficial; not affiliated with or endorsed by TikTok or ByteDance.

## Install

```sh
make install                      # cargo install --locked, then signs the binary
tiktok --profile <NAME> auth key  # the first call after an install; answer its dialog with Always Allow
```

## Profiles

Every command that acts on an account or its credentials needs
`--profile <NAME>`: `auth login|status|logout|key`, `account`, `accounts list`, `posts *`,
`comments *`, `social *` and `api`. There is no default profile, no
environment variable that picks one, and a lone profile is never picked.
Without the flag a command exits 2 before reading anything, listing the
profiles there are. `--help`, `--version`, `info`, `registration`, `config`,
`auth set-client`, `profiles`, `self-update` and `completions` need none:
`config` and `auth set-client` set the TikTok app, which every profile
shares.

```sh
tiktok profiles add work            # one profile per TikTok account
tiktok profiles list
tiktok profiles rename work studio  # its sign-ins and history stay its own
tiktok profiles remove studio       # asks first; --force
tiktok profiles adopt home          # names the sign-in from before profiles
tiktok profiles leftovers           # what no profile has; --remove <STORAGE_NAME>
```

One TikTok app (`config` and `auth set-client`) serves every profile. Each
profile has its own two sign-ins, kept in the vault as
`<storage name>/session` and `<storage name>/social-session`, its own account
settings under `profiles.<profile>` in the config, and its own post history,
`history-<storage name>.json`. The storage name is drawn when the profile is
added (`storage_name` in the config) and stays through a rename, so a new
profile never finds what an earlier one of its name left.

**Upgrading from 0.1.** The sign-in 0.1 stored is not lost: `tiktok profiles
adopt <NAME>` makes it profile `<NAME>`. That profile keeps reading the
vault entries, settings and `history.json` 0.1 wrote, where they are, so the
Keychain asks for nothing new. Adoption reads no keychain item. Until a
profile adopts it, `profiles add` names `profiles adopt`, and `posts create`
refuses a video 0.1 already sent unless `--again` is given. The first
time 0.2 writes the config it keeps 0.1's as `config.json.pre-profiles`;
CHANGELOG.md's "Rolling back to 0.1" says how to go back without losing the
profiles' settings, and how to get the profiles back afterwards.

## Owner checklist

TikTok accounts and developer apps are created by their owner; tiktok
creates neither. In order:

1. **The TikTok account.** Create it in the TikTok app. Posting as a draft
   (step 8) works with a public account. Posting directly works only while
   the account is set to private (see "What TikTok allows").
2. **A developer account** at https://developers.tiktok.com, signed in as
   the owner.
3. **The app.** `tiktok registration` prints these steps with the right
   values. Manage apps, Connect an app, owner yourself. Then fill in its name,
   icon, category and description, and choose the platform **Desktop**.
   Its links are the website https://piekstra.github.io/tiktok-cli/, the
   privacy policy https://piekstra.github.io/tiktok-cli/privacy.html and the
   terms https://piekstra.github.io/tiktok-cli/terms.html.
   Add the products **Login Kit**, **Content Posting API** (switch **Direct
   Post** on) and **TikTok API** (the Display API).
4. **Redirect URI** under Login Kit, Desktop: `http://127.0.0.1:53690/callback`.
   `http://127.0.0.1:*/callback` matches any port.
5. **Scopes:** `user.info.basic`, `user.info.profile`, `user.info.stats`,
   `video.list`, `video.upload`, and `video.publish` if Direct Post is on.
   An app without Direct Post leaves `video.publish` out; then run
   `tiktok config set scopes user.info.basic,user.info.profile,user.info.stats,video.list,video.upload`
   once, because tiktok asks for all six by default.
   Add a profile for the account: `tiktok profiles add <NAME>`.
6. **Sandbox.** Switch the app to Sandbox, Create Sandbox, Apply changes,
   and add the TikTok account from step 1 under **Target users**. A sandbox
   needs no app review and serves up to 10 accounts the owner manages.
7. **Credentials into tiktok.** Copy the client key and client secret from
   the sandbox's Credentials:
   `tiktok auth set-client --client-key <KEY> --stdin`, with the secret on
   standard input; one app serves every profile, so this takes no
   `--profile`. Then
   `tiktok --profile <NAME> auth login` (TikTok's consent page opens; sign in
   as the account from step 1 and allow every scope), and
   `tiktok --profile <NAME> auth key`.
8. **A first post, as a draft:**
   `tiktok --profile <NAME> posts create first.mp4 --caption-file first.txt --draft`. Open the
   notification in the TikTok app, paste the caption tiktok printed, choose
   who sees it, and post. TikTok does not document whether a draft from a
   sandbox app can be posted publicly. This step answers that: note what the
   app allowed.
9. **Comments.** `tiktok --profile <NAME> auth login --comments` signs in to TikTok's Social
   MCP server. No developer app is involved; tiktok registers itself there as
   a client the first time. If the answer lists `missing_tools`, TikTok
   offers this account no comment tools. Switch the account to a Business
   account in the TikTok app, or link it to a free TikTok for Business
   account, then sign in again.
10. **Only for a production app** (not needed for anything above): demo
    videos, then app review and the separate Content Posting API audit.
    TikTok's audit rules list "a utility tool to help upload contents to the
    account(s) you or your team manages" as not acceptable, so this tool is
    not expected to pass it. TikTok publishes no audit duration; one vendor
    write-up (August 2026) says weeks.

## What TikTok allows

| | Unaudited app (sandbox) | Audited app |
|---|---|---|
| Direct post (`--privacy`) | `only-me` only, and the account must be private when posting | everyone, friends, followers, only-me |
| Draft (`--draft`) | to the app's inbox, posted by the owner in the TikTok app | same |
| Posting accounts per 24 hours | 5 | set by the audit |
| Direct posts per account per day | about 15, shared with all apps | same |
| Pending drafts per account | 5 per 24 hours | same |

A post made as only-me gets no id or address from TikTok, and the Display
API lists public posts only. To make an only-me post public, set the account
public and then each post to Everyone in the TikTok app.

**The practical route is `--draft`**. tiktok uploads the video to the TikTok
app's inbox. The owner taps the notification, pastes the caption and posts.
A draft carries no caption, audience or settings: TikTok's app asks for
them.

## Scheduling

TikTok's API has no scheduling. `posts create --publish-at` is exit 2 for
that reason. Whatever keeps the calendar (cron, launchd, a runner) runs
`tiktok --profile <NAME> posts create … --force --json` at the time the post
should go up; with `--draft`, that is when the owner gets the notification.
`tiktok --profile <NAME> posts status <PUBLISH_ID>` (or `--video <FILE>`) reads the outcome
later. A file already sent is refused unless `--again`, so a scheduler that
retries does not post twice.

## Use

```sh
tiktok --profile work posts create clip.mp4 --caption-file caption.txt --draft
tiktok --profile work posts create clip.mp4 --caption "Aurora #pixelart" --privacy only-me --allow-comment
tiktok --profile work posts create clip.mp4 --caption "…" --privacy everyone --dry-run   # shows the request
tiktok --profile work posts status v_inbox_file~v2.123 --wait
tiktok --profile work posts list --limit 10 --since 2027-01-01
tiktok --profile work posts get 7000000000000000001
tiktok --profile work comments unanswered
tiktok --profile work comments list 7000000000000000001
tiktok --profile work comments reply 7000000000000000001 7100000000000000003 "Snow is next week."
tiktok --profile work account
```

| Command | What it does |
|---|---|
| `auth login [--comments]\|status\|logout\|key` | A profile's two sign-ins, the Keychain |
| `auth set-client` | The TikTok app's client key and secret, shared by every profile; no `--profile` |
| `setup-check` | Saved setup steps and the next action (setup-check/v1) |
| `registration` | The developer-portal steps, redirect URI and scopes (registration/v1) |
| `account`, `accounts list` | The signed-in account, its counts, what it may post now (account/v1, account-list/v1) |
| `posts create <VIDEO>` | Post directly (`--privacy`) or as a draft (`--draft`), with the chunked upload and the status poll (post-create/v1) |
| `posts status` | A post's outcome by publish id or by file (post-create/v1) |
| `posts list`, `posts get` | Public posts with views, likes, comments and shares (post-list/v1, post/v1) |
| `comments list <POST_ID>` | A post's comments, each with its replies (comment-list/v1) |
| `comments unanswered` | Comments on the newest posts that wait for an answer (comment-unanswered/v1) |
| `comments reply` | Reply to a comment on one of the account's posts (comment-reply/v1) |
| `social tools`, `social call` | The Social MCP server's tools, and a call to one that reads |
| `api` | One request to open.tiktokapis.com as the signed-in account |
| `profiles list\|add\|rename\|remove\|adopt\|leftovers` | The profiles, one per account (profile-list/v1, profile-change/v1, profile-leftovers/v1, profile-leftover-removed/v1); no `--profile` |
| `config`, `info`, `self-update`, `completions` | The family's standard commands; no `--profile` |

Before posting directly, tiktok reads `creator_info`. It shows the account
it posts as, offers only the privacy levels the account has, keeps switched-off
interactions off, and checks the video's length. It then states TikTok's
music declaration, which TikTok's guidelines require. Interactions are off
unless `--allow-comment`, `--allow-duet` or `--allow-stitch` is given.
`--your-brand` and `--branded-content` set TikTok's commercial content
disclosure.

## Comments are other people's words

`comments list` and `comments unanswered` print what others wrote, as data.
tiktok never acts on it. A reply is written by whoever runs `comments reply`.
tiktok replies only on the account's own posts. It reads the thread first,
so a comment not found on one of the account's posts is exit 4. It does not
send the same reply twice. It follows, likes and comments on nothing else.

## Output and exit codes

One JSON document per run with `--json`, tagged `schema: "<name>/v1"`. Exit
codes: 0 ok, 1 another failure, 2 usage, 3 sign-in, 4 not found, 5 TikTok
refused or failed, or another run held the config's lock for 10 seconds, 6
confirmation needed (a write without `--force` and no terminal).

When the Keychain does not give the vault's key, the whole command fails,
`auth status --check` and `comments unanswered` included, and no sign-in is
lost, so none is needed:

| `error.reason` | Exit | When | What to do |
|---|---|---|---|
| `key_not_read` | 1 (3 from `auth key`, and from `profiles leftovers` with `--no-dialog` or when `--wait` runs out) | the dialog was denied, or macOS could not show one: a locked Keychain, or a session with no login window, such as SSH | run the command in the Mac's logged-in session with the Keychain unlocked, and choose Always Allow |
| `keychain_unreachable` | 5 | the process is left over from a login session that ended, or its `HOME` is not the user's | run the command from a terminal opened in the current login session. Trying again from the same process does not help |

While the dialog is open, a command waits for an answer, also in a scheduled
run that nobody sees: tiktok sets no limit. To find out before such a run, use
`tiktok --profile <NAME> auth key --no-dialog`, which raises no dialog, or
`--wait <SECONDS>`, which limits the wait. Both are exit 3 when the key was not
given.

## License

Copyright (C) 2026 Caleb Piekstra. Licensed under the GNU Affero General
Public License, version 3 only (AGPL-3.0-only); see LICENSE.

## Check setup

Run `tiktok --profile <NAME> setup-check --json` for a read-only
`setup-check/v1` report. Each step has an id, a done flag (null means unknown), an optional flag and an action. The first unfinished required step supplies `next_id` and `next`. Saved sign-in evidence
does not prove current access. No provider request is made.
