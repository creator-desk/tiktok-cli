# Security

## What tiktok keeps

| What | Where |
|---|---|
| The app's client key, the loopback port, the scopes (shared by every profile) | `~/.config/tiktok/config.json` (owner-only) |
| Per profile: the account's open id, username and display name, the scopes TikTok granted, the Social MCP client id and its redirect | `profiles.<profile>` in the same file |
| Per profile: the posting history (publish id, file name, SHA-256, caption, status) | `~/.config/tiktok/history-<storage name>.json` (owner-only) |
| The app's client secret (shared) | the vault entry `client-secret` |
| A profile's posting sign-in (access and refresh token) | the vault entry `<storage name>/session` |
| A profile's comments sign-in | the vault entry `<storage name>/social-session` |
| The config as 0.1 last wrote it, copied before 0.2 first changes it | `~/.config/tiktok/config.json.pre-profiles` (owner-only) |
| The sign-in from before profiles, once adopted (`profiles adopt <NAME>`) | where 0.1 kept it: the entries `session` and `social-session`, the top-level account keys, `history.json` |
| The vault's key | the Keychain, service `piekstra.tiktok`, account `vault-key` |

The vault is encrypted owner-only files under `~/.config/tiktok/vault/`
(cli-common's `pk_cli_auth::vault`). Nothing secret goes on argv, into the
environment or into a log; the client secret is read from standard input.
TikTok's guidelines forbid shipping a client secret in open-source code, so
none is in this repository: each install uses its owner's app.

## Renewal

The posting access token lasts two hours and the comments token a day. Both
are renewed under the family's refresh lock
(`~/.config/tiktok/token-refresh.lock`), so two tiktok processes never
renew at once. TikTok rotates the posting refresh token on every renewal,
and the new one is stored before the old one is used again.

Config writes take a lock of their own, `~/.config/tiktok/config.json.lock`,
an empty owner-only file, so two runs never undo each other's change.

## Uploads

An upload address is a credential for an hour. tiktok sends the video to it
as TikTok gave it, sends no token with it, and never logs it.

## Revoking

`tiktok --profile <NAME> auth logout --revoke` revokes that profile's
sign-ins at TikTok and removes them; `--comments` limits that to the
comments sign-in. `--forget` also removes the profile's settings, and once
no other sign-in is left in the vault (another profile's, the 0.1 sign-in no
profile has adopted yet, or one no profile names), the client secret and the vault's key.
A sign-in TikTok does not confirm as revoked is still removed here: the
command exits 1 (`not_revoked`) and names it, and you remove the app's access
in TikTok's settings. If the keychain does not give the vault's key, nothing
is revoked or removed.
`tiktok profiles remove <NAME>` removes a profile's sign-ins, settings and
history. For the profile that adopted the 0.1 sign-in, both also take the
account's details out of `config.json.pre-profiles`, which keeps the app's
settings. Without an adoption that copy keeps the details until you delete
it.

Every command that reads a sign-in needs `--profile <NAME>` and checks it
before the vault or the network is touched: there is no default profile and
no environment variable that picks one. A sign-in can also be
removed in the TikTok app under Settings, Security, Manage app permissions.

## Reporting

Report a vulnerability privately through GitHub's "Report a vulnerability"
on this repository.
