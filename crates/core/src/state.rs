//! Persistent adoption state (authkey, cipher, cfgversion).
//!
//! Stored as JSON in a file created with mode 0600 and replaced atomically.
//! The authkey only ever leaves memory through this file.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::codec::Cipher;
use crate::secret::AuthKey;

#[derive(Debug, Clone)]
pub struct AdoptionState {
    pub authkey: AuthKey,
    pub cipher: Cipher,
    pub cfgversion: String,
    pub adopted: bool,
}

impl Default for AdoptionState {
    fn default() -> Self {
        Self {
            authkey: AuthKey::default_key(),
            cipher: Cipher::Cbc,
            cfgversion: String::new(),
            adopted: false,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct OnDisk {
    authkey: String,
    use_aes_gcm: bool,
    cfgversion: String,
    adopted: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("state file I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("state file {0} is corrupted")]
    Corrupt(PathBuf),
}

pub struct StateStore {
    path: PathBuf,
}

impl StateStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load the state; a missing file means "factory default, not adopted".
    pub fn load(&self) -> Result<AdoptionState, StateError> {
        let data = match fs::read(&self.path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(AdoptionState::default())
            }
            Err(source) => {
                return Err(StateError::Io {
                    path: self.path.clone(),
                    source,
                })
            }
        };
        let d: OnDisk =
            serde_json::from_slice(&data).map_err(|_| StateError::Corrupt(self.path.clone()))?;
        let authkey =
            AuthKey::from_hex(&d.authkey).ok_or_else(|| StateError::Corrupt(self.path.clone()))?;
        Ok(AdoptionState {
            authkey,
            cipher: if d.use_aes_gcm {
                Cipher::Gcm
            } else {
                Cipher::Cbc
            },
            cfgversion: d.cfgversion,
            adopted: d.adopted,
        })
    }

    /// Atomically replace the state file (temp file 0600 + rename).
    pub fn save(&self, s: &AdoptionState) -> Result<(), StateError> {
        let io = |source| StateError::Io {
            path: self.path.clone(),
            source,
        };
        let d = OnDisk {
            authkey: s.authkey.to_hex(),
            use_aes_gcm: s.cipher == Cipher::Gcm,
            cfgversion: s.cfgversion.clone(),
            adopted: s.adopted,
        };
        let json = serde_json::to_vec_pretty(&d).map_err(|e| io(std::io::Error::other(e)))?;
        if let Some(dir) = self.path.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir).map_err(io)?;
            }
        }
        let tmp = self.path.with_extension("tmp");
        {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp).map_err(io)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(fs::Permissions::from_mode(0o600))
                    .map_err(io)?;
            }
            f.write_all(&json).map_err(io)?;
            f.sync_all().map_err(io)?;
        }
        fs::rename(&tmp, &self.path).map_err(io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_factory_default() {
        let dir = tempfile::tempdir().unwrap();
        let s = StateStore::new(dir.path().join("state.json"))
            .load()
            .unwrap();
        assert!(!s.adopted);
        assert!(s.authkey.is_default());
    }

    #[test]
    fn roundtrip_with_strict_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().join("sub/state.json"));
        let st = AdoptionState {
            authkey: AuthKey::from_hex("00112233445566778899aabbccddeeff").unwrap(),
            cipher: Cipher::Gcm,
            cfgversion: "abc".into(),
            adopted: true,
        };
        store.save(&st).unwrap();
        let back = store.load().unwrap();
        assert_eq!(back.authkey, st.authkey);
        assert_eq!(back.cipher, Cipher::Gcm);
        assert_eq!(back.cfgversion, "abc");
        assert!(back.adopted);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn corrupted_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        fs::write(&p, b"{not json").unwrap();
        assert!(matches!(
            StateStore::new(&p).load(),
            Err(StateError::Corrupt(_))
        ));
    }
}
