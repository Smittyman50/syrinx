//! API keys. Only hashes are kept. The key file is read again for every request, so a key made or
//! revoked on the command line counts at once, without a restart.
//!
//! When each key was last used is in a second file that only the server writes. With one file, the
//! server could write back a key that was being revoked at that moment.

use std::collections::HashMap;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fsutil;

const PREFIX: &str = "syr_";
/// Seconds between writes of the last-used times.
const SAVE_EVERY: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Permission {
    /// Speak, listen, and list models and voices
    Speak,
    /// Add and delete voices
    ManageVoices,
    /// Look at the dashboard
    ViewDashboard,
    /// Everything, and on the dashboard also load and unload models and make and revoke keys
    Admin,
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Permission::Speak => "speak",
            Permission::ManageVoices => "manage-voices",
            Permission::ViewDashboard => "view-dashboard",
            Permission::Admin => "admin",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Key {
    pub id: String,
    pub name: String,
    hash: String,
    pub permissions: Vec<Permission>,
    pub created: Timestamp,
}

impl Key {
    pub fn may(&self, wanted: Permission) -> bool {
        self.permissions.iter().any(|p| [wanted, Permission::Admin].contains(p))
    }
}

pub struct KeyStore {
    path: PathBuf,
    used: Mutex<Used>,
}

#[derive(Default)]
struct Used {
    times: HashMap<String, Timestamp>,
    saved: Option<Timestamp>,
}

fn hash(secret: &str) -> String {
    // The key is 256 random bits, so it can't be guessed from a plain hash as a password could.
    fsutil::hex(&Sha256::digest(secret.as_bytes()))
}

impl KeyStore {
    pub fn open(path: &Path) -> Result<KeyStore> {
        let store = KeyStore { path: path.to_owned(), used: Mutex::default() };
        store.used.lock().unwrap().times = store.last_used()?;
        store.list()?;
        Ok(store)
    }

    fn used_path(&self) -> PathBuf {
        self.path.with_extension("used.json")
    }

    fn read<T: Default + for<'a> Deserialize<'a>>(path: &Path) -> Result<T> {
        match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data).with_context(|| format!("{} is damaged", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(T::default()),
            Err(e) => Err(e).with_context(|| format!("can't read {}", path.display())),
        }
    }

    pub fn list(&self) -> Result<Vec<Key>> {
        Self::read(&self.path)
    }

    pub fn last_used(&self) -> Result<HashMap<String, Timestamp>> {
        Self::read(&self.used_path())
    }

    /// When each key was last used, up to now. Only the server knows that.
    pub fn used(&self) -> HashMap<String, Timestamp> {
        self.used.lock().unwrap().times.clone()
    }

    fn change<T>(&self, change: impl FnOnce(&mut Vec<Key>) -> Result<T>) -> Result<T> {
        if let Some(dir) = self.path.parent() {
            fsutil::create_private_dir(dir)?;
        }
        let _lock = fsutil::lock(&self.path.with_extension("lock"))?;
        let mut keys = self.list()?;
        let out = change(&mut keys)?;
        fsutil::write_atomic(&self.path, &serde_json::to_vec_pretty(&keys)?)
            .with_context(|| format!("can't write {}", self.path.display()))?;
        Ok(out)
    }

    /// Make a key. What this returns is the only time the key itself is seen.
    pub fn add(&self, name: &str, permissions: &[Permission]) -> Result<String> {
        let name = name.trim();
        ensure!(!name.is_empty(), "a key needs a name");
        ensure!(!permissions.is_empty(), "a key needs at least one permission");
        let mut random = [0u8; 32];
        getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("no random numbers: {e}"))?;
        let secret = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(random));
        self.change(|keys| {
            ensure!(!keys.iter().any(|k| k.name.eq_ignore_ascii_case(name)), "there is already a key called {name}");
            keys.push(Key {
                id: fsutil::random_hex(4),
                name: name.to_owned(),
                hash: hash(&secret),
                permissions: permissions.to_vec(),
                created: Timestamp::now(),
            });
            Ok(())
        })?;
        Ok(secret)
    }

    /// Revoke a key by its name or id.
    pub fn revoke(&self, which: &str) -> Result<Key> {
        self.change(|keys| {
            let found = keys.iter().position(|k| k.name.eq_ignore_ascii_case(which) || k.id == which);
            match found {
                Some(i) => Ok(keys.remove(i)),
                None => bail!("there is no key called {which}"),
            }
        })
    }

    /// The key this secret belongs to, if it's a valid one.
    pub fn check(&self, secret: &str) -> Result<Option<Key>> {
        let wanted = hash(secret);
        let keys = self.list()?;
        let Some(key) = keys.iter().find(|k| k.hash == wanted) else {
            return Ok(None);
        };
        let now = Timestamp::now();
        let mut used = self.used.lock().unwrap();
        used.times.insert(key.id.clone(), now);
        if used.saved.is_none_or(|t| now.as_second() - t.as_second() >= SAVE_EVERY) {
            used.saved = Some(now);
            self.save(&mut used, &keys);
        }
        Ok(Some(key.clone()))
    }

    fn save(&self, used: &mut Used, keys: &[Key]) {
        used.times.retain(|id, _| keys.iter().any(|k| &k.id == id));
        let data = serde_json::to_vec_pretty(&used.times).expect("a map of times");
        // Not worth refusing a request over.
        if let Err(e) = fsutil::write_atomic(&self.used_path(), &data) {
            tracing::warn!("can't write when keys were last used: {e}");
        }
    }

    /// Write the last-used times when the server stops.
    pub fn flush(&self) {
        let mut used = self.used.lock().unwrap();
        if let (Some(_), Ok(keys)) = (used.saved, self.list()) {
            self.save(&mut used, &keys);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn made_checked_and_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/keys.json");
        let server = KeyStore::open(&path).unwrap();
        let cli = KeyStore::open(&path).unwrap();
        assert!(server.check("").unwrap().is_none());

        let secret = cli.add("Agent HQ", &[Permission::Speak]).unwrap();
        assert!(cli.add("agent hq", &[Permission::Speak]).is_err());
        let key = server.check(&secret).unwrap().unwrap();
        assert_eq!((key.name.as_str(), &key.permissions[..]), ("Agent HQ", &[Permission::Speak][..]));
        assert!(server.check(&secret[..secret.len() - 1]).unwrap().is_none());
        assert!(cli.last_used().unwrap().contains_key(&key.id));

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains(&secret) && !on_disk.contains(&secret[PREFIX.len()..]));

        cli.revoke("AGENT HQ").unwrap();
        assert!(server.check(&secret).unwrap().is_none());
        assert!(cli.revoke("Agent HQ").is_err());
        server.flush();
        assert!(cli.last_used().unwrap().is_empty());
    }

    #[test]
    fn a_damaged_file_lets_nobody_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.json");
        let store = KeyStore::open(&path).unwrap();
        let secret = store.add("a", &[Permission::Speak]).unwrap();
        std::fs::write(&path, "[{").unwrap();
        assert!(store.check(&secret).is_err());
        assert!(store.add("b", &[Permission::Speak]).is_err());
    }
}
