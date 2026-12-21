//! Secret wrappers whose `Debug`/`Display` never reveal the value.

use std::fmt;

use md5::{Digest, Md5};
use zeroize::Zeroize;

/// A secret string (switch password, session token). Zeroed on drop, redacted in logs.
#[derive(Clone, Default)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: String) -> Self {
        Self(s)
    }
    /// Explicit access; grep for `expose` to audit every use.
    pub fn expose(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

/// AES-128 inform key (`authkey`). Redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthKey([u8; 16]);

impl AuthKey {
    /// Factory key used before adoption: MD5("ubnt").
    pub fn default_key() -> Self {
        let d = Md5::digest(b"ubnt");
        let mut k = [0u8; 16];
        k.copy_from_slice(&d);
        Self(k)
    }
    pub fn from_hex(s: &str) -> Option<Self> {
        let v = hex::decode(s.trim()).ok()?;
        let arr: [u8; 16] = v.try_into().ok()?;
        Some(Self(arr))
    }
    pub fn bytes(&self) -> &[u8; 16] {
        &self.0
    }
    /// Hex form, only for persisting to the 0600 state file.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
    pub fn is_default(&self) -> bool {
        *self == Self::default_key()
    }
}

impl Drop for AuthKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for AuthKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_default() {
            f.write_str("AuthKey(<factory default>)")
        } else {
            f.write_str("AuthKey(<redacted>)")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_secrets() {
        let s = SecretString::new("hunter2".into());
        assert!(!format!("{s:?}").contains("hunter2"));
        let k = AuthKey::from_hex("00112233445566778899aabbccddeeff").unwrap();
        let dbg = format!("{k:?}");
        assert!(!dbg.contains("0011"));
        assert!(dbg.contains("redacted"));
        assert!(AuthKey::from_hex("0011").is_none());
    }
}
