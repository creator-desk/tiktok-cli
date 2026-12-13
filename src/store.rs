//! Where secrets are kept: the one seam that knows.
//!
//! tiktok keeps two secrets, both in its vault (`pk_cli_auth::vault`,
//! cli-common DESIGN.md §2.5): encrypted owner-only files under
//! `~/.config/tiktok/vault/`, all under one key, the keychain item
//! `vault-key` in `piekstra.tiktok`.
//!
//! - [`CLIENT_SECRET`]: the OAuth client's secret (`auth set-client`),
//!   shared by every profile: one TikTok app signs in each account.
//! - [`SESSION`] and [`SOCIAL_SESSION`]: a profile's two sign-ins, each a
//!   `pk_cli_auth::oauth::TokenSet` as JSON, under `<storage name>/session`
//!   and `<storage name>/social-session` ([`Entries::of`]). The storage name
//!   is drawn when the profile is added and stays through a rename. The
//!   profile that adopted the sign-in from before profiles keeps the bare
//!   `session` and `social-session` entries that version wrote.
//!
//! A run with nothing stored reads no keychain item at all.
//!
//! [`KEYCHAIN_SERVICE_ENV`] is for the tests and the smoke run, in a build with the
//! feature `test-keys` alone; a plain build has none of it. While it is set, the vault is under `$XDG_CONFIG_HOME/tiktok/vault`, which must then be
//! set, and its key is a file beside it ([`TestFileKeys`]), not a keychain
//! item. No test reads or writes the keychain.

#[cfg(any(test, feature = "test-keys"))]
use std::path::PathBuf;
use std::sync::Arc;

use pk_cli_auth::oauth::TokenSet;
use pk_cli_auth::profile::Slot;
#[cfg(any(test, feature = "test-keys"))]
use pk_cli_auth::vault::KeyStore;
use pk_cli_auth::vault::{self, Held, Vault};
use pk_cli_config::profile::StoredProfile;
use pk_cli_core::{CliError, Reason};
use pk_cli_secrets::Secret;

use crate::BIN;

/// Names the keychain service holding the vault's key instead of
/// `piekstra.tiktok`, and moves the vault under `$XDG_CONFIG_HOME`. For the
/// tests and the smoke run only.
pub const KEYCHAIN_SERVICE_ENV: &str = "TIKTOK_KEYCHAIN_SERVICE";

/// The vault entry holding the OAuth client's secret.
pub const CLIENT_SECRET: &str = "client-secret";
/// The extension cli-common's vault gives an entry's file.
const ENTRY_EXTENSION: &str = "pkv";

/// The vault entry holding the sign-in.
pub const SESSION: &str = "session";

/// The comments sign-in (TikTok's Social MCP server), a `TokenSet` as JSON.
pub const SOCIAL_SESSION: &str = "social-session";

/// Where one profile's two sign-ins are kept in the vault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entries {
    /// The posting sign-in (Login Kit).
    pub session: String,
    /// The comments sign-in (TikTok's Social MCP server).
    pub social: String,
}

impl Entries {
    /// `profile`'s entries, under its storage name, or for the profile that
    /// adopted the sign-in from before profiles, the bare entries that version
    /// wrote.
    pub fn of(profile: &StoredProfile) -> Result<Entries, CliError> {
        Ok(Entries {
            session: entry(profile, SESSION)?,
            social: entry(profile, SOCIAL_SESSION)?,
        })
    }

    /// The bare entries 0.1 wrote.
    pub fn before_profiles() -> Entries {
        Entries {
            session: SESSION.into(),
            social: SOCIAL_SESSION.into(),
        }
    }
}

/// `profile`'s vault entry `entry`, by [`Slot::for_profile`]. tiktok kept its
/// sign-in in the vault before profiles too, so the adopted profile's slot is
/// that bare entry rather than a keychain item of its own.
fn entry(profile: &StoredProfile, entry: &str) -> Result<String, CliError> {
    match Slot::for_profile(profile, entry) {
        Slot::Vault(e) => Ok(e.own()?.to_string()),
        Slot::Keychain(_) => Ok(entry.to_string()),
    }
}

/// tiktok's vault, and with [`Store::for_profile`] the entries of the
/// profile a command acts on.
#[derive(Clone)]
pub struct Store {
    vault: Arc<Vault>,
    entries: Option<Entries>,
}

impl Store {
    /// The store every command uses: the vault of `piekstra.tiktok`, or with
    /// [`KEYCHAIN_SERVICE_ENV`] a test's.
    pub fn open() -> Result<Store, CliError> {
        #[cfg(feature = "test-keys")]
        if hermetic() {
            return Ok(Store {
                vault: Arc::new(test_vault(&test_vault_dir()?)),
                entries: None,
            });
        }
        let vault = Vault::for_binary(BIN)?;
        Ok(Store {
            vault: Arc::new(vault),
            entries: None,
        })
    }

    /// A store over `vault`: the unit tests' in-memory one.
    pub fn with_vault(vault: Vault) -> Store {
        Store {
            vault: Arc::new(vault),
            entries: None,
        }
    }

    /// This store, its sign-ins those of the profile at `entries`.
    pub fn for_profile(mut self, entries: Entries) -> Store {
        self.entries = Some(entries);
        self
    }

    /// The profile's entries. Every command that reads a sign-in has
    /// checked `--profile` first, so a store without them is a bug.
    fn entries(&self) -> Result<&Entries, CliError> {
        self.entries
            .as_ref()
            .ok_or_else(|| CliError::Other("internal: a sign-in was read without a profile".into()))
    }

    pub fn vault(&self) -> &Vault {
        &self.vault
    }

    fn remedied(&self, e: CliError) -> CliError {
        remedied(e, self.vault.dir())
    }

    pub fn client_secret(&self) -> Result<Option<Secret>, CliError> {
        self.vault.get(CLIENT_SECRET).map_err(|e| self.remedied(e))
    }

    pub fn set_client_secret(&self, secret: &Secret) -> Result<(), CliError> {
        self.vault
            .put(CLIENT_SECRET, secret)
            .map_err(|e| self.remedied(e))
    }

    /// The stored sign-in, `None` when there is none. A present entry that
    /// does not read is an error, never `None`: treating it as absent would
    /// read as an unexplained logout.
    pub fn session(&self) -> Result<Option<TokenSet>, CliError> {
        self.held_session()?.into_result()
    }

    /// The stored sign-in, for a command that replaces or removes it: one that
    /// is lost is no error there, and a key that was not given is.
    pub fn held_session(&self) -> Result<Held<TokenSet>, CliError> {
        self.tokens(&self.entries()?.session, "")
    }

    pub fn set_session(&self, tokens: &TokenSet) -> Result<(), CliError> {
        self.set_tokens(&self.entries()?.session, tokens)
    }

    /// Whether a sign-in is stored, read without the key.
    pub fn has_session(&self) -> Result<bool, CliError> {
        self.vault.contains(&self.entries()?.session)
    }

    pub fn social_session(&self) -> Result<Option<TokenSet>, CliError> {
        self.held_social_session()?.into_result()
    }

    /// [`held_session`](Self::held_session) for comments.
    pub fn held_social_session(&self) -> Result<Held<TokenSet>, CliError> {
        self.tokens(&self.entries()?.social, " --comments")
    }

    pub fn set_social_session(&self, tokens: &TokenSet) -> Result<(), CliError> {
        self.set_tokens(&self.entries()?.social, tokens)
    }

    pub fn has_social_session(&self) -> Result<bool, CliError> {
        self.vault.contains(&self.entries()?.social)
    }

    pub fn delete_social_session(&self) -> Result<bool, CliError> {
        self.vault.delete(&self.entries()?.social)
    }

    fn tokens(&self, entry: &str, login_flag: &str) -> Result<Held<TokenSet>, CliError> {
        let held = self.vault.held_json(entry).map_err(|e| self.remedied(e))?;
        Ok(held.map_lost(|e| match e.remedy() {
            Some(vault::REMEDY_DELETE_ENTRY) => {
                CliError::Auth("the stored sign-in does not read".into())
                    .because(Reason::CredentialUnreadable)
                    .with_remedy(format!(
                        "`{}`; the new sign-in replaces it",
                        crate::cmd(&format!("auth login{login_flag}"))
                    ))
            }
            _ => self.remedied(e),
        }))
    }

    /// Whether a sign-in could be stored, asked before one starts or a secret
    /// is read: it reads the vault's key where there is one.
    pub fn before_signin(&self) -> Result<(), CliError> {
        self.vault.before_signin().map_err(|e| self.remedied(e))
    }

    fn set_tokens(&self, entry: &str, tokens: &TokenSet) -> Result<(), CliError> {
        let text = serde_json::to_string(tokens)
            .map_err(|_| CliError::Other("the sign-in did not serialize".into()))?;
        self.vault
            .put(entry, &Secret::new(text))
            .map_err(|e| self.remedied(e))
    }

    pub fn has_client_secret(&self) -> Result<bool, CliError> {
        self.vault.contains(CLIENT_SECRET)
    }

    /// Remove the sign-in; whether there was one. Reads no keychain item.
    pub fn delete_session(&self) -> Result<bool, CliError> {
        self.vault.delete(&self.entries()?.session)
    }

    /// Whether the sign-in from before profiles is still in the vault (the
    /// bare `session` or `social-session` entry). Reads no keychain item:
    /// `Vault::contains` looks for the entry's file and decrypts nothing, so
    /// it can never raise a dialog.
    pub fn has_legacy_sign_in(&self) -> Result<bool, CliError> {
        Ok(self.sign_ins_at(&Entries::before_profiles())? > 0)
    }

    /// How many of a profile's two sign-ins are stored. Reads no keychain
    /// item.
    pub fn sign_ins_at(&self, e: &Entries) -> Result<usize, CliError> {
        Ok(usize::from(self.vault.contains(&e.session)?)
            + usize::from(self.vault.contains(&e.social)?))
    }

    /// How many entries the vault holds, by cli-common's own rule (the files
    /// with its entry extension): the key is not read, so one that no
    /// profile names, or that no longer decrypts, counts too. The vault has
    /// no such count yet; a test holds this one to what it writes.
    pub fn entry_count(&self) -> Result<usize, CliError> {
        let dir = self.vault.dir();
        let failed = |e: std::io::Error| CliError::Other(format!("listing {}: {e}", dir.display()));
        let files = match std::fs::read_dir(dir) {
            Ok(files) => files,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(failed(e)),
        };
        let mut count = 0;
        for file in files {
            let path = file.map_err(failed)?.path();
            count += usize::from(path.extension().is_some_and(|x| x == ENTRY_EXTENSION));
        }
        Ok(count)
    }

    /// Remove the app's client secret; whether there was one. Reads no
    /// keychain item.
    pub fn delete_client_secret(&self) -> Result<bool, CliError> {
        self.vault.delete(CLIENT_SECRET)
    }
}

/// The vault's errors with tiktok's own commands as their remedies.
/// `vault` is the vault's directory: with its key lost no command lists or
/// removes an entry that no profile has.
pub fn remedied(e: CliError, vault: &std::path::Path) -> CliError {
    match e.remedy() {
        Some(vault::REMEDY_DELETE_ENTRY) => e
            .with_remedy(format!(
                "`{}`, then sign in again",
                crate::cmd("auth logout")
            ))
            .because(Reason::CredentialUnreadable),
        Some(vault::REMEDY_CLEAR) => e.with_remedy(format!(
            "`{}` for each profile removes its sign-ins; the last one also removes the client \
             secret and the key; then set the client and sign in again. If the key is still lost \
             then, delete the files in {}, which removes every sign-in kept there",
            crate::cmd("auth logout --forget"),
            vault.display()
        )),
        _ => e,
    }
}

/// The test vault at `dir` (`$XDG_CONFIG_HOME/tiktok/vault`), its key a
/// file beside it: what a hermetic run opens. Public so the black-box tests
/// can lay out what an earlier version left; never the owner's vault.
#[cfg(any(test, feature = "test-keys"))]
pub fn test_vault(dir: &std::path::Path) -> Vault {
    Vault::new(
        TestFileKeys {
            dir: dir.with_file_name("test-keys"),
        },
        dir,
    )
}

/// The vault's key as an owner-only file, for the tests and the smoke run
/// alone ([`KEYCHAIN_SERVICE_ENV`]): each `tiktok` a test runs is a new
/// process on a freshly built binary, which a keychain item would make ask
/// for approval.
#[cfg(any(test, feature = "test-keys"))]
struct TestFileKeys {
    dir: PathBuf,
}

#[cfg(any(test, feature = "test-keys"))]
impl TestFileKeys {
    fn path(&self, account: &str) -> PathBuf {
        self.dir.join(account.replace(['/', '\\'], "_"))
    }
}

#[cfg(any(test, feature = "test-keys"))]
impl KeyStore for TestFileKeys {
    fn get(&self, account: &str) -> Result<Option<Secret>, CliError> {
        match std::fs::read_to_string(self.path(account)) {
            Ok(v) => Ok(Some(Secret::new(v))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(CliError::Keychain(format!("reading the test key: {e}"))),
        }
    }

    fn set(&self, account: &str, value: &Secret) -> Result<(), CliError> {
        let io = |e: std::io::Error| CliError::Keychain(format!("writing the test key: {e}"));
        pk_cli_core::private_file::create_dir_all(&self.dir).map_err(io)?;
        pk_cli_core::private_file::write(
            &self.path(account),
            value.expose().as_bytes(),
            pk_cli_core::private_file::Replace::Always,
        )
        .map_err(io)
    }

    fn delete(&self, account: &str) -> Result<bool, CliError> {
        match std::fs::remove_file(self.path(account)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(CliError::Keychain(format!("removing the test key: {e}"))),
        }
    }
}

/// Whether [`KEYCHAIN_SERVICE_ENV`] points the store elsewhere: a test or the
/// smoke run. A value that is not UTF-8 still counts as set, so it never
/// falls back to the real service; a blank one names no service. Never in a build
/// without the feature `test-keys`.
#[cfg(feature = "test-keys")]
pub fn hermetic() -> bool {
    std::env::var_os(KEYCHAIN_SERVICE_ENV)
        .map(|v| v.to_string_lossy().trim().to_string())
        .is_some_and(|v| !v.is_empty())
}

/// A build without the feature `test-keys` is never a test's.
#[cfg(not(feature = "test-keys"))]
pub fn hermetic() -> bool {
    false
}

/// A test's vault: under `$XDG_CONFIG_HOME/tiktok`, which must be set, so a
/// test never opens the owner's `~/.config/tiktok/vault`.
#[cfg(feature = "test-keys")]
fn test_vault_dir() -> Result<PathBuf, CliError> {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(base) => Ok(PathBuf::from(base).join(BIN).join("vault")),
        None => Err(CliError::Usage(format!(
            "{KEYCHAIN_SERVICE_ENV} is for tests and goes with XDG_CONFIG_HOME, so a test's \
             vault is never the owner's"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pk_cli_auth::vault::MemoryKeys;
    use pk_cli_config::profile::{ProfileName, Profiles};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tiktok-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn the_entry_count_is_what_the_vault_itself_holds() {
        let dir = tmp("count");
        let store = Store::with_vault(Vault::new(MemoryKeys::new(), &dir));
        assert_eq!(store.entry_count().unwrap(), 0);
        let names = [CLIENT_SECRET, SESSION, "work/session", "gone/session"];
        for (i, name) in names.iter().enumerate() {
            store.vault().put(name, &Secret::new("{}")).unwrap();
            assert_eq!(store.entry_count().unwrap(), i + 1);
        }
        // Written again, it is the same entry; the vault's lock, its key id
        // and an unfinished write are none.
        store.vault().put(SESSION, &Secret::new("[]")).unwrap();
        std::fs::write(dir.join("unfinished.tmp"), "x").unwrap();
        assert!(std::fs::read_dir(&dir).unwrap().count() > names.len());
        assert_eq!(store.entry_count().unwrap(), names.len());
        assert_eq!(store.vault().names().unwrap().len(), names.len());
        // It reaches 0 exactly when the vault calls itself empty.
        for (i, name) in names.iter().enumerate() {
            assert!(!store.vault().clear_if_empty().unwrap());
            store.vault().delete(name).unwrap();
            assert_eq!(store.entry_count().unwrap(), names.len() - i - 1);
        }
        assert!(store.vault().clear_if_empty().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_round_trips_and_a_bad_entry_is_an_error() {
        let dir = tmp("session");
        let mut profiles = Profiles::new();
        let work = ProfileName::parse("work").unwrap();
        profiles.add(work.clone());
        let work = profiles.stored(&work).unwrap();
        let entry = work.storage().entry(SESSION);
        let store = Store::with_vault(Vault::new(MemoryKeys::new(), &dir))
            .for_profile(Entries::of(&work).unwrap());
        assert!(store.session().unwrap().is_none());
        assert!(!store.has_session().unwrap());
        let t: TokenSet = serde_json::from_value(serde_json::json!({
            "access_token": "synthetic-access",
            "token_type": "Bearer",
            "refresh_token": "synthetic-refresh",
            "obtained_at": 1
        }))
        .unwrap();
        store.set_session(&t).unwrap();
        assert!(store.has_session().unwrap());
        assert_eq!(
            store.session().unwrap().unwrap().access_token,
            "synthetic-access"
        );
        assert!(store.vault().contains(&entry).unwrap());
        assert!(!store.vault().contains(SESSION).unwrap());
        store.vault().put(&entry, &Secret::new("{nope")).unwrap();
        let e = store.session().unwrap_err();
        assert_eq!(e.exit_code(), 3);
        assert!(!e.to_string().contains("nope"));
        assert!(store.delete_session().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_without_a_profile_reads_no_sign_in() {
        let dir = tmp("unscoped");
        let store = Store::with_vault(Vault::new(MemoryKeys::new(), &dir));
        assert!(store.has_session().is_err());
        assert!(store.session().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
