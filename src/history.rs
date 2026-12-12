//! What this machine has sent to TikTok: one record per `posts create`, in
//! a file per profile beside the config (owner-only): `history-<storage
//! name>.json`, or `history.json` for the profile that adopted the sign-in from before
//! profiles, which keeps the history that version wrote. It keeps the same video
//! from going up twice by accident, lets `posts status` name a post by its
//! file, and remembers the publish id TikTok answers before a post has an
//! id of its own.

use std::io::Read;
use std::path::{Path, PathBuf};

use pk_cli_config::profile::StoredProfile;
use pk_cli_core::private_file::{self, Replace};
use pk_cli_core::{CliError, StorageName};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub publish_id: String,
    /// `direct` or `draft`.
    pub mode: String,
    /// The file's name, without its folder.
    pub video: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy: Option<String>,
    /// RFC 3339.
    pub created_at: String,
    /// The last `post-create/v1` status seen.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

pub struct History {
    path: PathBuf,
}

const PREFIX: &str = "history-";
const SUFFIX: &str = ".json";

fn dir_of(config: &Path) -> &Path {
    config.parent().unwrap_or(Path::new("."))
}

impl History {
    /// `profile`'s history beside `config` (`~/.config/tiktok/config.json`):
    /// under its storage name, or the one 0.1 kept for the profile that adopted
    /// the sign-in from before profiles.
    pub fn of(config: &Path, profile: &StoredProfile) -> History {
        match profile.legacy_credential() {
            Some(_) => History::before_profiles(config),
            None => History::under(config, profile.storage()),
        }
    }

    /// The history kept under `storage`, whether or not a profile has it.
    pub fn under(config: &Path, storage: &StorageName) -> History {
        History {
            path: dir_of(config).join(format!("{PREFIX}{storage}{SUFFIX}")),
        }
    }

    /// The history 0.1 kept, `history.json`: the adopted profile's.
    pub fn before_profiles(config: &Path) -> History {
        History {
            path: dir_of(config).join("history.json"),
        }
    }

    /// Every storage name a history beside `config` is kept under.
    pub fn storage_names(config: &Path) -> Result<Vec<StorageName>, CliError> {
        let dir = dir_of(config);
        let failed = |e: std::io::Error| CliError::Other(format!("listing {}: {e}", dir.display()));
        let files = match std::fs::read_dir(dir) {
            Ok(files) => files,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(failed(e)),
        };
        let mut names = Vec::new();
        for file in files {
            let file = file.map_err(failed)?.file_name();
            let storage = file
                .to_str()
                .and_then(|f| f.strip_prefix(PREFIX)?.strip_suffix(SUFFIX))
                .and_then(|s| StorageName::parse(s).ok());
            names.extend(storage);
        }
        Ok(names)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Remove this history, for `profiles remove`. Whether there was one.
    pub fn remove(&self) -> Result<bool, CliError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(CliError::Other(format!(
                "removing {}: {e}",
                self.path.display()
            ))),
        }
    }

    pub fn records(&self) -> Result<Vec<Record>, CliError> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).map_err(|_| {
                CliError::Other(format!(
                    "{} does not read as tiktok's post history; move it aside to start a new one",
                    self.path.display()
                ))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(CliError::Other(format!(
                "reading {}: {e}",
                self.path.display()
            ))),
        }
    }

    /// Add `record`, or replace the one with its publish id.
    pub fn put(&self, record: &Record) -> Result<(), CliError> {
        let mut all = self.records()?;
        match all.iter_mut().find(|r| r.publish_id == record.publish_id) {
            Some(r) => *r = record.clone(),
            None => all.push(record.clone()),
        }
        let text = serde_json::to_string_pretty(&all)
            .map_err(|e| CliError::Other(format!("serializing the post history: {e}")))?;
        let io =
            |e: std::io::Error| CliError::Other(format!("writing {}: {e}", self.path.display()));
        if let Some(dir) = self.path.parent() {
            private_file::create_dir_all(dir).map_err(io)?;
        }
        private_file::write(&self.path, text.as_bytes(), Replace::Always).map_err(io)
    }

    /// The record sent with this file's contents, newest first.
    pub fn by_hash(&self, sha256: &str) -> Result<Option<Record>, CliError> {
        Ok(self
            .records()?
            .into_iter()
            .rev()
            .find(|r| r.sha256 == sha256))
    }

    pub fn by_publish_id(&self, publish_id: &str) -> Result<Option<Record>, CliError> {
        Ok(self
            .records()?
            .into_iter()
            .find(|r| r.publish_id == publish_id))
    }
}

/// The SHA-256 of a file, in lowercase hex, read in 1 MiB pieces.
pub fn file_sha256(path: &Path) -> Result<String, CliError> {
    let io = |e: std::io::Error| CliError::Other(format!("reading {}: {e}", path.display()));
    let mut f = std::fs::File::open(path).map_err(io)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(io)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pk_cli_config::profile::{ProfileName, Profiles};

    fn name(s: &str) -> ProfileName {
        ProfileName::parse(s).unwrap()
    }

    #[test]
    fn records_are_added_replaced_and_found() {
        let dir = std::env::temp_dir().join(format!("tiktok-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = dir.join("config.json");
        assert!(History::storage_names(&config).unwrap().is_empty());
        let mut profiles = Profiles::new();
        let (work, home) = (name("work"), name("home"));
        profiles.add(work.clone());
        profiles.adopt_legacy(home.clone(), "session").unwrap();
        let work = profiles.stored(&work).unwrap();
        let h = History::of(&config, &work);
        let file = format!("history-{}.json", work.storage());
        assert_eq!(h.path(), dir.join(file));
        let adopted = History::of(&config, &profiles.stored(&home).unwrap());
        assert_eq!(adopted.path(), dir.join("history.json"));
        assert!(h.records().unwrap().is_empty());
        let mut r = Record {
            publish_id: "v_inbox_file~v2.1".into(),
            mode: "draft".into(),
            video: "aurora.mp4".into(),
            sha256: "00ff".into(),
            created_at: "2026-12-10T15:00:00Z".into(),
            status: "processing".into(),
            ..Record::default()
        };
        h.put(&r).unwrap();
        r.status = "draft".into();
        h.put(&r).unwrap();
        assert_eq!(h.records().unwrap().len(), 1);
        // The adopted one, and a file that is no history, are not listed.
        adopted.put(&r).unwrap();
        std::fs::write(dir.join("history-.json"), "[]").unwrap();
        let listed = History::storage_names(&config).unwrap();
        assert_eq!(listed, [work.storage().clone()]);
        assert_eq!(h.by_hash("00ff").unwrap().unwrap().status, "draft");
        assert!(h.by_publish_id("v_inbox_file~v2.1").unwrap().is_some());
        assert!(h.by_hash("abcd").unwrap().is_none());
        let file = dir.join("clip.mp4");
        std::fs::write(&file, b"abc").unwrap();
        assert_eq!(
            file_sha256(&file).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
