# Changelog

## Unreleased

- `auth key --help` and the README's `key_not_read` row say what to run and what to answer, without "at the screen".
- Release: every shipped binary (each target's, the x86_64 macOS slice included) and what each
  tarball holds are searched for the tests' variable names before anything is published; a match
  stops the release.
- The repository is now `creator-desk/tiktok-cli`: `self-update` reads its releases there, and
  `Cargo.toml` and the pages in `docs/` link there.
- The tests' key store, a file, and their test hosts (`TIKTOK_KEYCHAIN_SERVICE`,
  `TIKTOK_TEST_ROOT`) are in a build with the cargo feature `test-keys` alone.
  A release build has neither, so no variable can move its vault or its hosts.
  `make smoke` checks a plain build for them.

## 0.2.0

### Changed (breaking for callers)

- **`--profile <NAME>` is required** on every command that acts on an
  account or its credentials: `auth login|status|logout|key`,
  `account`, `accounts list`, `posts create|status|list|get`,
  `comments list|unanswered|reply`, `social tools|call` and `api`. Without
  it the command exits 2 before reading the vault or reaching TikTok, and
  lists the profiles there are (or names `tiktok profiles add <NAME>` and
  `tiktok profiles adopt <NAME>` when there are none). There is no default profile, no environment variable,
  and a lone profile is never picked. Callers, scheduled jobs included, must
  pass it: `tiktok --profile <NAME> posts create …`.
- Still without `--profile`: `--help`, `--version`, `info`, `registration`,
  `config path|show|set|unset` and `auth set-client` (the app's settings
  and client secret, which every profile shares), `profiles …`,
  `self-update` and `completions`.
- `auth logout --revoke` revokes each sign-in while it is still stored, then
  removes it. One that TikTok does not confirm is removed all the same: exit 1
  (it was 0), reason `not_revoked`, and `not_revoked` in the answer names it
  (a later step's error names it too, when one fails). A
  request that failed used to keep the sign-in. If the keychain does not give
  the key, nothing is revoked or removed.
- `auth login` and `auth set-client --stdin` check that the result can be
  stored before they open the browser or read the secret.
- `error.reason` of a keychain dialog that was denied or could not be shown is
  `key_not_read`. `credential_unreadable` means a damaged sign-in alone.
  `auth status --check` then fails with it, and calls no sign-in lapsed.
  `keychain_unreachable` (exit 5) is a process left over from a login session
  that ended, or one whose `HOME` is not the user's.
- A command that was started for one TikTok account stops (exit 3,
  `account_mismatch`) once its profile is signed in to another: when it renews
  a token, and `posts create` also before it uploads (nothing was sent).
- `auth logout --forget` removes that profile's sign-ins and settings. It
  clears the vault (the client secret and the key) only when no other
  sign-in is left in it: a profile's (`vault_kept_for`), the 0.1 one while
  no profile has adopted it (`unadopted_sign_in_kept`), or one no profile
  names (`unclaimed_entries_kept`), which `profiles leftovers` lists.
  The check and the clear run under the refresh lock, with the config read
  inside it.
- `auth status`, `auth login` and `auth logout` answer with `profile`.
- Messages that name a command include the profile, e.g.
  `tiktok --profile work auth login --comments`.

### Added

- The first time 0.2 writes a config 0.1 wrote, it keeps a copy as
  `~/.config/tiktok/config.json.pre-profiles`. See "Rolling back". After a
  rollback, the next upgrade replaces it with what 0.1 left then.
  0.2 marks every config it writes with `config_version`; a config with none
  is 0.1's. `auth logout --forget` and `profiles remove` of the adopted
  profile take the account's details out of the copy.
- `tiktok profiles list|add|rename|remove|adopt|leftovers` (cli-common's
  `ProfilesCommand`; `profile-list/v1`, `profile-change/v1`,
  `profile-leftovers/v1`, `profile-leftover-removed/v1`).
- Each profile keeps its own sign-ins (vault entries `<storage name>/session`
  and `<storage name>/social-session`), account settings
  (`profiles.<profile>` in the config) and post history
  (`history-<storage name>.json`). One TikTok app (client key and secret)
  serves every profile. The storage name is drawn when the profile is added
  and never changes: a rename is one config write, and a new profile never
  finds what an earlier one of its name left. `profiles leftovers` lists that,
  and `--remove <STORAGE_NAME>` deletes it.
- `profiles remove` can be run again after a failure partway.
- A development build of 0.2 from before this one keeps its profiles where
  they are, and refuses the config once this one added or renamed a profile.

### Upgrading from 0.1

The sign-in 0.1 stored stays where it is. Name it once, at the keyboard:

```sh
tiktok profiles adopt <NAME>
tiktok --profile <NAME> auth key
tiktok --profile <NAME> auth status --check
```

`adopt` looks for the bare `session` and `social-session` vault entries by
file and reads no keychain item. The adopted profile keeps reading those
entries, the account keys at the top of the config and `history.json`; its
first sign-in or logout moves the account keys under `profiles.<NAME>`.

While 0.1 left a sign-in or a post history that no profile has adopted:

- `profiles add` says so on stderr and names `profiles adopt`.
- `posts create` checks 0.1's `history.json` too, and refuses a video it
  holds unless `--again` is given, so signing in again instead of adopting
  does not post it twice. It skips the check when 0.1's account is known to
  be a different one.
- `profiles adopt` takes a history alone, when 0.1 was signed out.

### Rolling back to 0.1

0.1 does not know `profiles`. It loads a 0.2 config, ignores that section,
and drops it on its next write: the settings of every profile, those added
since the upgrade included. So save the current file first.

1. Install 0.1. Until the next step is done, run nothing with it.
2. Save the 0.2 config, then restore 0.1's:

   ```sh
   test ! -e ~/.config/tiktok/config.json.profiles &&
     cp ~/.config/tiktok/config.json ~/.config/tiktok/config.json.profiles &&
     cp ~/.config/tiktok/config.json.pre-profiles ~/.config/tiktok/config.json
   ```

   It stops without changing anything when `config.json.profiles` is there
   already, so running it twice is safe. If that file is from an earlier
   rollback, move it away first. With no `config.json.pre-profiles`, 0.2
   started the config itself: the last `cp` says the file is missing, the
   saved copy is made, and `config.json` stays as it is for 0.1 to use.

   Changes made under 0.2 with `config set`, `config unset` or `auth
   set-client` are not in the restored file; make them again. The client
   secret is in the vault, so the one `auth set-client` stored last stays: if
   you changed the TikTok app, run `tiktok auth set-client` with a client key
   and secret that belong together.
3. The profile that adopted the 0.1 sign-in used the bare `session`,
   `social-session` and `history.json` in place, so 0.1 finds them. Run
   `tiktok auth login` (and `auth login --comments`) before any other command
   if that profile was removed or forgot its sign-in, if there is none, or if
   it was signed in again under 0.2, above all to another TikTok account.

   The sign-in is in the vault, but the account's name, its permissions and
   the comments client are in the config just restored. After a sign-in under
   0.2 they can belong to another account: 0.1 would name the old one while
   it posts and replies as the new one. `auth status --check` does not catch
   this. It proves that the sign-in works and prints the name in the config.
4. The sign-ins and post histories of profiles added under 0.2 stay in the
   vault and in `history-<storage name>.json`, unseen by 0.1. Do not run `tiktok
   auth logout --forget` under 0.1: it removes every sign-in.

`config.json.profiles` names your accounts, and no tiktok command removes
it. Delete it if you are not going back to 0.2.

#### Getting the profiles back

After installing 0.2 again, before any other `tiktok` command:

```sh
test -e ~/.config/tiktok/config.json.profiles &&
  { grep -q '"config_version"' ~/.config/tiktok/config.json ||
    cp ~/.config/tiktok/config.json ~/.config/tiktok/config.json.pre-profiles; } &&
  mv ~/.config/tiktok/config.json.profiles ~/.config/tiktok/config.json
```

It stops without changing anything when there is no `config.json.profiles`,
so running it twice is safe. The `cp` keeps 0.1's latest settings for another
rollback; it is skipped while `config.json` is still 0.2's file
(`config_version` is in it), when 0.1 wrote nothing. The `mv` brings back
every profile, with the adopted one still marked as such: do not run
`profiles adopt` again. Each profile finds its own sign-ins and post history,
and the adopted one has what 0.1 posted meanwhile. Two things need a hand, in
this order:

1. Changes made under 0.1 with `config set`, `config unset` or `auth
   set-client` are not in the file; make them again. The client secret stays
   the one stored last, here too.
2. If 0.1 signed in, to the same account or another, run `tiktok --profile
   <NAME> auth login` (and `auth login --comments`, if 0.1 did) for the
   adopted profile before any other command with it. 0.1 replaced the sign-in
   that profile uses, while the file just brought back still has the account
   from before: 0.2 would name one account and post as the other, and `auth
   status --check` does not compare them. With no adopted profile, run
   `tiktok profiles adopt <NAME>` first.

### Other

- `auth set-client` stores the client secret under the token renewal's lock,
  so a `logout --forget` in another run does not delete it.
- cli-common v0.56.0, up from v0.46.0.
- Every config write is a locked read-modify-write (cli-common's
  `ConfigStore::update`), so two runs writing at once both land. The lock is
  the empty file `~/.config/tiktok/config.json.lock`. A run that cannot get
  it within 10 seconds exits 5 with the config unchanged. 0.1 takes no lock:
  the protection starts once every copy of tiktok in use is 0.2.
- `auth login` and `auth logout` exit 1, naming what to run, when another run
  removed the profile while they worked. A rename meanwhile is no obstacle.
- `auth login` keeps a new sign-in and its account's details together: when
  the details cannot be written, the sign-in stored before is put back. It
  is refused when the TikTok app was changed while it ran.
- `posts create` stops before the upload when its profile was removed or
  signed in to another account meanwhile, or when another run has just sent the
  same video. A post history goes with its profile in the same locked step.
- A post TikTok already took no longer fails when its history record cannot
  be updated: it warns.
- `profiles remove` holds the token renewal's lock while the sign-ins go.
