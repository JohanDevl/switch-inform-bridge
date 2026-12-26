//! Persistent adoption state (authkey, cipher, cfgversion, and with port
//! control the port states the controller last asked for).
//!
//! Stored as JSON in a file created with mode 0600 and replaced atomically.
//! The authkey only ever leaves memory through this file.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::codec::Cipher;
use crate::mac::Mac;
use crate::secret::AuthKey;

#[derive(Debug, Clone)]
pub struct AdoptionState {
    pub authkey: AuthKey,
    pub cipher: Cipher,
    pub cfgversion: String,
    pub adopted: bool,
    /// MAC the device key was issued for. `None` for files written before
    /// this field existed, and for a factory-default state.
    pub mac: Option<Mac>,
    /// Last administrative state the controller asked for, per port (`true` =
    /// enabled). Only kept with port control. `None`: no configuration received
    /// yet, the next one is the baseline and changes nothing on the switch.
    /// Cleared by anything that starts a new adoption.
    pub port_desired: Option<BTreeMap<u16, bool>>,
}

impl Default for AdoptionState {
    fn default() -> Self {
        Self {
            authkey: AuthKey::default_key(),
            cipher: Cipher::Cbc,
            cfgversion: String::new(),
            adopted: false,
            mac: None,
            port_desired: None,
        }
    }
}

impl AdoptionState {
    /// The controller ties the device key to the MAC it adopted. A state
    /// adopted under another MAC cannot be reused: the controller would not
    /// recognise the device under the new MAC.
    pub fn issued_for_other_mac(&self, mac: Mac) -> Option<Mac> {
        self.mac.filter(|m| self.adopted && *m != mac)
    }

    /// An adopted state written before the `mac` field existed has no MAC:
    /// record the current one, so that a later change of `inform.mac` is
    /// caught. Returns true when the state changed and must be saved.
    pub fn record_missing_mac(&mut self, mac: Mac) -> bool {
        if self.adopted && self.mac.is_none() {
            self.mac = Some(mac);
            true
        } else {
            false
        }
    }
}

#[derive(Serialize, Deserialize)]
struct OnDisk {
    authkey: String,
    use_aes_gcm: bool,
    cfgversion: String,
    adopted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mac: Option<String>,
    // Ignored by versions that do not know it: a rollback needs no edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    port_desired: Option<BTreeMap<u16, bool>>,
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
            mac: match d.mac {
                Some(m) => Some(
                    m.parse()
                        .map_err(|_| StateError::Corrupt(self.path.clone()))?,
                ),
                None => None,
            },
            port_desired: d.port_desired,
        })
    }

    /// Fail unless the state file can be written: creates the directory if
    /// needed, then creates and removes a probe file next to the state file
    /// (the same operations as [`StateStore::save`]). Called at startup so that
    /// an unwritable volume stops the bridge instead of silently losing the
    /// device key after adoption.
    pub fn check_writable(&self) -> Result<(), StateError> {
        let io = |source| StateError::Io {
            path: self.path.clone(),
            source,
        };
        let dir = match self.path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        fs::create_dir_all(dir).map_err(io)?;
        let probe = self.path.with_extension("probe");
        let res = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&probe)
            .and_then(|mut f| f.write_all(b"probe"));
        let _ = fs::remove_file(&probe);
        res.map_err(|source| StateError::Io {
            path: probe.clone(),
            source,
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
            mac: s.mac.map(|m| m.to_string()),
            port_desired: s.port_desired.clone(),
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
            mac: Some("02:00:00:00:00:01".parse().unwrap()),
            port_desired: Some([(4, true), (5, false)].into()),
        };
        store.save(&st).unwrap();
        let back = store.load().unwrap();
        assert_eq!(back.port_desired, st.port_desired);
        assert_eq!(back.mac, st.mac);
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
    fn writable_directory_passes_the_startup_check_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().join("sub/state.json"));
        store.check_writable().unwrap();
        assert!(dir.path().join("sub").is_dir());
        assert_eq!(fs::read_dir(dir.path().join("sub")).unwrap().count(), 0);
    }

    #[test]
    fn unusable_state_directory_fails_the_startup_check() {
        // The "directory" is a regular file: fails for every user, root included.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-dir");
        fs::write(&file, b"x").unwrap();
        let err = StateStore::new(file.join("state.json"))
            .check_writable()
            .unwrap_err();
        assert!(matches!(err, StateError::Io { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn read_only_state_directory_fails_the_startup_check() {
        use std::os::unix::fs::PermissionsExt;
        // Same situation as a volume owned by root:root 755 seen by uid 65532.
        let dir = tempfile::tempdir().unwrap();
        let ro = dir.path().join("ro");
        fs::create_dir(&ro).unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
        // root ignores directory permissions: only meaningful as a non-root user.
        let root = fs::write(ro.join("t"), b"").is_ok();
        let res = StateStore::new(ro.join("state.json")).check_writable();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
        if !root {
            assert!(matches!(res, Err(StateError::Io { .. })));
        }
    }

    #[test]
    fn files_without_a_mac_still_load() {
        // Format written before the `mac` field existed.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        fs::write(
            &p,
            br#"{"authkey":"00112233445566778899aabbccddeeff","use_aes_gcm":false,"cfgversion":"x","adopted":true}"#,
        )
        .unwrap();
        let s = StateStore::new(&p).load().unwrap();
        assert!(s.adopted);
        assert_eq!(s.mac, None);
        assert_eq!(s.port_desired, None);
        // And without port control the file keeps its previous format.
        let store = StateStore::new(&p);
        store.save(&s).unwrap();
        assert!(!fs::read_to_string(&p).unwrap().contains("port_desired"));
        assert_eq!(
            s.issued_for_other_mac("02:00:00:00:00:09".parse().unwrap()),
            None
        );
    }

    #[test]
    fn a_key_issued_for_another_mac_is_detected() {
        let a: Mac = "02:00:00:00:00:01".parse().unwrap();
        let b: Mac = "02:00:00:00:00:02".parse().unwrap();
        let mut s = AdoptionState {
            adopted: true,
            mac: Some(a),
            ..Default::default()
        };
        assert_eq!(s.issued_for_other_mac(a), None);
        assert_eq!(s.issued_for_other_mac(b), Some(a));
        // A state that is not adopted carries no key worth keeping.
        s.adopted = false;
        assert_eq!(s.issued_for_other_mac(b), None);
    }

    #[test]
    fn a_missing_mac_is_recorded_only_for_an_adopted_state() {
        let a: Mac = "02:00:00:00:00:01".parse().unwrap();
        let b: Mac = "02:00:00:00:00:02".parse().unwrap();
        let mut legacy = AdoptionState {
            adopted: true,
            ..Default::default()
        };
        assert!(legacy.record_missing_mac(a));
        assert_eq!(legacy.mac, Some(a));
        // Already recorded: never overwritten.
        assert!(!legacy.record_missing_mac(b));
        assert_eq!(legacy.mac, Some(a));
        // Factory-default state: nothing to record.
        let mut fresh = AdoptionState::default();
        assert!(!fresh.record_missing_mac(a));
        assert_eq!(fresh.mac, None);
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
