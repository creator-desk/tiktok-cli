//! `tiktok profiles list|add|rename|remove|adopt|leftovers`: cli-common's command,
//! with what tiktok keeps per profile.
//!
//! Per profile, tiktok keeps two vault entries (`<storage name>/session` and
//! `<storage name>/social-session`), its account settings under
//! `profiles.<profile>` in the config, and its post history
//! (`history-<storage name>.json`). The storage name never changes, so a
//! rename moves nothing. The profile that adopted the sign-in from before
//! profiles keeps what that version wrote where it wrote it: the bare
//! `session` and `social-session` entries, the top-level account settings and
//! `history.json`.

use std::cell::RefCell;

use pk_cli_auth::profile::{remove_vault_leftover, vault_leftovers};
use pk_cli_auth::refresh_lock::RefreshLock;
use pk_cli_config::profile::command::{Change, DropEntry, ProfileHost};
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{DefaultHelp, Profiles, StoredProfile};
use pk_cli_config::ConfigStore;
use pk_cli_core::CliError;

use crate::config::{Account, Config};
use crate::history::History;
use crate::store::{remedied, Entries, Store, SESSION, SOCIAL_SESSION};
use crate::BIN;

/// The `profiles` command's view of tiktok.
///
/// `remove_data` can be run again after a failure partway: each step treats
/// "already gone" as done, and the profile is listed until the last one. It runs
/// outside the config's lock, since the lock on the sign-ins can be waited for.
pub struct Host<'a> {
    config: &'a ConfigStore,
    store: &'a Store,
    /// The renewal lock, held while a profile's sign-ins go, so a renewal in
    /// another run never stores one behind it.
    lock: &'a RefreshLock,
    /// The profile whose post history goes when its config entry does.
    removing: RefCell<Option<StoredProfile>>,
}

impl<'a> Host<'a> {
    pub fn new(config: &'a ConfigStore, store: &'a Store, lock: &'a RefreshLock) -> Self {
        Host {
            config,
            store,
            lock,
            removing: RefCell::new(None),
        }
    }

    /// Under the config's lock, with the change made to `now` and not yet
    /// written: a removed profile's history goes in that same step, where
    /// `posts create` writes it too ([`crate::commands::Ctx`]), so a post
    /// running meanwhile leaves no record behind. Already gone is done.
    fn settle_history(&self, now: &Profiles) -> Result<(), CliError> {
        if let Some(gone) = &*self.removing.borrow() {
            if now.holder(gone).is_err() {
                History::of(&self.config.path()?, gone).remove()?;
            }
        }
        Ok(())
    }
}

impl ProfileHost for Host<'_> {
    type Help = DefaultHelp;

    fn bin(&self) -> &str {
        BIN
    }

    fn load(&self) -> Result<Profiles, CliError> {
        Ok(self.config.load::<Config>()?.profiles)
    }

    fn save(&self, profiles: &Profiles) -> Result<(), CliError> {
        self.update(&mut |now| {
            *now = profiles.clone();
            Ok(())
        })
    }

    fn update(&self, change: Change<'_>) -> Result<(), CliError> {
        crate::config::update_profiles(self.config, &mut |now| {
            change(now)?;
            self.settle_history(now)
        })
    }

    /// By name, so it needs no vault key: a lost one must not keep a profile
    /// from being removed.
    fn remove_data(&self, gone: &StoredProfile, drop_entry: DropEntry<'_>) -> Result<(), CliError> {
        *self.removing.borrow_mut() = Some(gone.clone());
        let vault = self.store.vault();
        let delete = || {
            vault.remove_entries(gone.storage(), &[SESSION, SOCIAL_SESSION])?;
            if gone.legacy_credential().is_none() {
                return Ok(());
            }
            // The sign-in from before profiles: its bare entries, and the
            // top-level settings while this profile still owns them.
            let bare = Entries::before_profiles();
            vault.delete(&bare.session)?;
            vault.delete(&bare.social)?;
            crate::config::update(self.config, |cfg| {
                if let Ok(name) = cfg.profiles.holder(gone) {
                    if cfg.profiles.legacy_credential(&name).is_some() {
                        cfg.legacy = Account::default();
                    }
                }
                Ok(())
            })?;
            crate::config::scrub_pre_profiles(&self.config.path()?)
        };
        self.lock.forget_then(delete, drop_entry)
    }

    /// The vault's entries and the post histories.
    fn leftovers(&self, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
        vault_leftovers(self.store.vault(), args, &[], found)?;
        for storage in History::storage_names(&self.config.path()?)? {
            found.file(storage);
        }
        Ok(())
    }

    fn remove_leftover(&self, left: &Leftover) -> Result<(), CliError> {
        let vault = self.store.vault();
        self.lock.forget(|| remove_vault_leftover(vault, left))?;
        if left.files > 0 {
            History::under(&self.config.path()?, &left.storage_name).remove()?;
        }
        Ok(())
    }

    fn leftovers_failure(&self, e: CliError) -> CliError {
        remedied(e, self.store.vault().dir())
    }

    /// The vault entry `session`: where tiktok kept its sign-in before it
    /// had profiles (with `social-session` beside it for comments), when
    /// either is there, or when only 0.1's post history is (it was signed
    /// out): the profile that adopts it keeps that history, and its next
    /// `auth login` stores the sign-in in the entry. `Vault::contains` looks
    /// for the entry's file and decrypts nothing, so this never reads the
    /// keychain and never raises a dialog.
    fn legacy_credential(&self) -> Result<Option<String>, CliError> {
        let history = History::before_profiles(&self.config.path()?);
        let kept = self.store.has_legacy_sign_in()? || history.path().exists();
        Ok(kept.then(|| SESSION.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pk_cli_auth::vault::{MemoryKeys, Vault};
    use pk_cli_config::profile::command::{run, ProfilesCommand};
    use pk_cli_config::profile::ProfileName;
    use pk_cli_core::CommonArgs;
    use pk_cli_secrets::Secret;

    struct Fixture {
        dir: std::path::PathBuf,
        config: ConfigStore,
        store: Store,
        lock: RefreshLock,
    }

    /// A config in `dir`, its lock there too and never in the real home.
    fn config_in(dir: &std::path::Path) -> ConfigStore {
        ConfigStore::new(BIN)
            .with_override(Some(dir.join("config.json")))
            .with_lock_dir(dir)
    }

    fn fixture(name: &str) -> Fixture {
        let dir =
            std::env::temp_dir().join(format!("tiktok-profiles-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = config_in(&dir);
        let store = Store::with_vault(Vault::new(MemoryKeys::new(), dir.join("vault")));
        let lock = RefreshLock::at(dir.join("token-refresh.lock"));
        Fixture {
            dir,
            config,
            store,
            lock,
        }
    }

    impl Fixture {
        fn host(&self) -> Host<'_> {
            Host::new(&self.config, &self.store, &self.lock)
        }
        fn run(&self, cmd: ProfilesCommand) -> Result<(), CliError> {
            let common = CommonArgs {
                json: true,
                quiet: true,
                ..CommonArgs::default()
            };
            run(&cmd, &self.host(), &common)
        }
        fn names(&self) -> Vec<String> {
            self.host()
                .load()
                .unwrap()
                .names()
                .map(|n| n.to_string())
                .collect()
        }
        fn put(&self, entry: &str) {
            self.store
                .vault()
                .put(entry, &Secret::new("{\"synthetic\":true}"))
                .unwrap();
        }
        fn add(&self, profile: &str) -> StoredProfile {
            self.run(ProfilesCommand::Add {
                name: profile.into(),
            })
            .unwrap();
            let stored = self.host().load().unwrap().stored(&name(profile)).unwrap();
            self.put(&stored.storage().entry(SESSION));
            self.put(&stored.storage().entry(SOCIAL_SESSION));
            std::fs::write(self.history(&stored).path(), "[]").unwrap();
            stored
        }
        fn history(&self, of: &StoredProfile) -> History {
            History::of(&self.config.path().unwrap(), of)
        }
        fn remove(&self, name: &str) -> Result<(), CliError> {
            self.run(ProfilesCommand::Remove {
                name: name.into(),
                force: true,
            })
        }
        /// How much of `of` is kept: its two entries and its history.
        fn kept(&self, of: &StoredProfile) -> usize {
            let entries = Entries::of(of).unwrap();
            self.store.sign_ins_at(&entries).unwrap()
                + usize::from(self.history(of).path().exists())
        }
        fn has(&self, entry: &str) -> bool {
            self.store.vault().contains(entry).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn name(s: &str) -> ProfileName {
        ProfileName::parse(s).unwrap()
    }

    /// A rename is one config write: the entries and the history stay where they
    /// are, and a new profile of the old name finds none of them.
    #[test]
    fn a_rename_moves_nothing_and_the_old_name_starts_empty() {
        let f = fixture("rename");
        let work = f.add("work");
        f.run(ProfilesCommand::Rename {
            from: "work".into(),
            to: "home".into(),
        })
        .unwrap();
        let home = f.host().load().unwrap().stored(&name("home")).unwrap();
        assert_eq!(home.storage(), work.storage());
        assert_eq!(f.kept(&home), 3);
        f.run(ProfilesCommand::Add {
            name: "work".into(),
        })
        .unwrap();
        let again = f.host().load().unwrap().stored(&name("work")).unwrap();
        assert_eq!(f.kept(&again), 0);
    }

    /// A profile this build's predecessor made is stored under its name.
    #[test]
    fn a_profile_from_before_storage_names_keeps_its_place() {
        let f = fixture("by-name");
        std::fs::write(
            f.dir.join("config.json"),
            r#"{"config_version":2,"profiles":{"work":{}}}"#,
        )
        .unwrap();
        f.put("work/session");
        std::fs::write(f.dir.join("history-work.json"), "[]").unwrap();
        let work = f.host().load().unwrap().stored(&name("work")).unwrap();
        assert_eq!(f.kept(&work), 2);
        f.run(ProfilesCommand::Rename {
            from: "work".into(),
            to: "home".into(),
        })
        .unwrap();
        let home = f.host().load().unwrap().stored(&name("home")).unwrap();
        assert_eq!(f.kept(&home), 2);
        f.remove("home").unwrap();
        assert_eq!(f.kept(&home), 0);
    }

    #[test]
    fn a_removal_deletes_that_profiles_alone_and_finishes_when_run_again() {
        let f = fixture("remove");
        let (work, home) = (f.add("work"), f.add("home"));
        // A first run deleted an entry and stopped.
        let entry = work.storage().entry(SESSION);
        f.store.vault().delete(&entry).unwrap();
        f.remove("work").unwrap();
        assert_eq!(f.names(), ["home"]);
        assert_eq!((f.kept(&work), f.kept(&home)), (0, 3));
    }

    /// With the lock another run's, the profile stays listed with its history,
    /// and the same command finishes. A lost key is no obstacle.
    #[test]
    fn a_removal_without_the_lock_keeps_the_profile_listed() {
        let mut f = fixture("remove-lock");
        let work = f.add("work");
        let keys = std::sync::Arc::new(MemoryKeys::new());
        f.store = Store::with_vault(Vault::new(keys.clone(), f.dir.join("vault")));
        f.lock = f
            .lock
            .clone()
            .wait_at_most(std::time::Duration::from_millis(50));
        let holder = RefreshLock::at(f.lock.path());
        let e = holder.hold(|| Ok(f.remove("work"))).unwrap().unwrap_err();
        assert_eq!(e.exit_code(), 5);
        assert_eq!(f.names(), ["work"]);
        assert_eq!(f.kept(&work), 1);
        f.remove("work").unwrap();
        assert!(f.names().is_empty());
        assert_eq!((f.kept(&work), keys.reads()), (0, 0));
    }

    /// What an earlier profile left is listed once, with its history, and goes
    /// without touching a profile's, the client secret or 0.1's.
    #[test]
    fn leftovers_are_the_entries_and_the_history_no_profile_has() {
        let f = fixture("leftovers");
        let (work, gone) = (f.add("work"), f.add("gone"));
        f.put(crate::store::CLIENT_SECRET);
        f.put(SESSION);
        std::fs::write(f.dir.join("history.json"), "[]").unwrap();
        crate::config::update(&f.config, |cfg| {
            cfg.profiles.remove(&name("gone"));
            Ok(())
        })
        .unwrap();
        let listed = || {
            let host = f.host();
            let mut found = Leftovers::new(BIN, &host.load().unwrap()).unwrap();
            let args = LeftoversArgs::default();
            host.leftovers(&args, &mut found).unwrap();
            found.list().leftovers
        };
        let left = listed();
        assert_eq!(left.len(), 1);
        assert_eq!(&left[0].storage_name, gone.storage());
        assert_eq!((left[0].entries, left[0].files), (2, 1));
        f.host().remove_leftover(&left[0]).unwrap();
        assert!(listed().is_empty());
        assert_eq!((f.kept(&gone), f.kept(&work)), (0, 3));
        assert!(f.has(SESSION) && f.has(crate::store::CLIENT_SECRET));
        assert!(f.dir.join("history.json").exists());
    }

    /// `profiles add` in several runs and a setting written at the same
    /// moment all land, and the 0.1 config is copied whole.
    #[test]
    fn concurrent_config_writes_all_land() {
        const ADDERS: usize = 6;
        let f = fixture("concurrent");
        let old = r#"{"client_key":"awexamplekey0001","username":"example.creator"}"#;
        std::fs::write(f.dir.join("config.json"), old).unwrap();
        let barrier = std::sync::Barrier::new(ADDERS + 1);
        std::thread::scope(|scope| {
            let (f, barrier) = (&f, &barrier);
            for i in 0..ADDERS {
                scope.spawn(move || {
                    barrier.wait();
                    f.run(ProfilesCommand::Add {
                        name: format!("p{i}"),
                    })
                    .unwrap();
                });
            }
            scope.spawn(move || {
                barrier.wait();
                crate::config::update(&config_in(&f.dir), |cfg| cfg.set("port", "53700")).unwrap();
            });
        });
        assert_eq!(f.names().len(), ADDERS);
        let cfg: Config = f.config.load().unwrap();
        assert_eq!(cfg.port, Some(53700));
        assert_eq!(cfg.legacy.username.as_deref(), Some("example.creator"));
        let backup = f.dir.join("config.json.pre-profiles");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), old);
    }

    #[test]
    fn adopt_names_the_bare_entries_and_reads_no_key() {
        let keys = std::sync::Arc::new(MemoryKeys::new());
        let f = fixture("adopt");
        let store = Store::with_vault(Vault::new(keys.clone(), f.dir.join("vault2")));
        store
            .vault()
            .put(SESSION, &Secret::new("{\"synthetic\":true}"))
            .unwrap();
        let reads = keys.reads();
        let host = Host::new(&f.config, &store, &f.lock);
        assert_eq!(host.legacy_credential().unwrap().as_deref(), Some(SESSION));
        assert_eq!(keys.reads(), reads, "looking for it read the keychain");

        // The pre-profiles account settings sit at the top level.
        std::fs::write(
            f.dir.join("config.json"),
            r#"{"client_key":"awexamplekey0001","open_id":"_000001","username":"example.creator"}"#,
        )
        .unwrap();
        let common = CommonArgs {
            json: true,
            quiet: true,
            ..CommonArgs::default()
        };
        run(
            &ProfilesCommand::Adopt {
                name: "home".into(),
            },
            &host,
            &common,
        )
        .unwrap();
        let cfg: Config = f.config.load().unwrap();
        let home = name("home");
        assert_eq!(cfg.profiles.legacy_credential(&home), Some(SESSION));
        let e = Entries::of(&cfg.profiles.stored(&home).unwrap()).unwrap();
        assert_eq!(
            (e.session.as_str(), e.social.as_str()),
            (SESSION, SOCIAL_SESSION)
        );
        assert_eq!(
            cfg.account(&home).unwrap().username.as_deref(),
            Some("example.creator")
        );
        assert_eq!(cfg.client_key.as_deref(), Some("awexamplekey0001"));

        // A rename leaves the entries where they are.
        run(
            &ProfilesCommand::Rename {
                from: "home".into(),
                to: "studio".into(),
            },
            &host,
            &common,
        )
        .unwrap();
        assert!(store.vault().contains(SESSION).unwrap());
        let cfg: Config = f.config.load().unwrap();
        assert_eq!(
            cfg.account(&name("studio")).unwrap().open_id.as_deref(),
            Some("_000001")
        );

        // Remove deletes them and the top-level settings, and keeps the app.
        run(
            &ProfilesCommand::Remove {
                name: "studio".into(),
                force: true,
            },
            &host,
            &common,
        )
        .unwrap();
        assert!(!store.vault().contains(SESSION).unwrap());
        let cfg: Config = f.config.load().unwrap();
        assert!(cfg.profiles.is_empty());
        assert_eq!(cfg.legacy, Account::default());
        assert_eq!(cfg.client_key.as_deref(), Some("awexamplekey0001"));
    }

    #[test]
    fn adopt_takes_a_history_left_without_a_sign_in() {
        let f = fixture("adopt-history");
        std::fs::write(f.dir.join("history.json"), "[]").unwrap();
        f.run(ProfilesCommand::Adopt {
            name: "home".into(),
        })
        .unwrap();
        let cfg: Config = f.config.load().unwrap();
        assert!(cfg.profiles.legacy_credential(&name("home")).is_some());
    }

    #[test]
    fn removing_the_adopted_profile_scrubs_the_rollback_copy() {
        let f = fixture("remove-scrub");
        f.put(SESSION);
        let copy = f.dir.join("config.json.pre-profiles");
        std::fs::write(
            f.dir.join("config.json"),
            r#"{"client_key":"awexamplekey0001","port":53700,"open_id":"_000001","username":"example.creator","social_client_id":"client-1"}"#,
        )
        .unwrap();
        f.run(ProfilesCommand::Adopt {
            name: "home".into(),
        })
        .unwrap();
        assert!(std::fs::read_to_string(&copy)
            .unwrap()
            .contains("example.creator"));
        // Another profile's removal leaves the copy alone.
        f.run(ProfilesCommand::Add {
            name: "work".into(),
        })
        .unwrap();
        let remove = |name: &str| {
            f.run(ProfilesCommand::Remove {
                name: name.into(),
                force: true,
            })
            .unwrap()
        };
        remove("work");
        assert!(std::fs::read_to_string(&copy)
            .unwrap()
            .contains("example.creator"));
        remove("home");
        let left: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&copy).unwrap()).unwrap();
        assert_eq!(
            left,
            serde_json::json!({"client_key": "awexamplekey0001", "port": 53700})
        );
    }

    #[test]
    fn adopt_with_no_earlier_sign_in_is_a_usage_error() {
        let f = fixture("adopt-none");
        let err = f
            .run(ProfilesCommand::Adopt {
                name: "home".into(),
            })
            .unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(f.names().is_empty());
    }
}
