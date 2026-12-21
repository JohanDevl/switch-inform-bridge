//! MAC address type.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Mac([u8; 6]);

impl Mac {
    pub const fn from_octets(o: [u8; 6]) -> Self {
        Self(o)
    }
    pub const fn octets(&self) -> [u8; 6] {
        self.0
    }
    /// Lower-case hex without separators (UniFi `serial` style).
    pub fn compact(&self) -> String {
        hex::encode(self.0)
    }
    /// True when the locally-administered bit is set (02:xx:...).
    pub fn is_locally_administered(&self) -> bool {
        self.0[0] & 0x02 != 0
    }
    /// True for group addresses (multicast bit set), broadcast included:
    /// never the address of a single device.
    pub fn is_multicast(&self) -> bool {
        self.0[0] & 0x01 != 0
    }
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let o = self.0;
        write!(
            f,
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            o[0], o[1], o[2], o[3], o[4], o[5]
        )
    }
}

impl fmt::Debug for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid MAC address")]
pub struct MacParseError;

impl FromStr for Mac {
    type Err = MacParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hexs: String = s
            .chars()
            .filter(|c| !matches!(c, ':' | '-' | '.'))
            .collect();
        if hexs.len() != 12 {
            return Err(MacParseError);
        }
        let v = hex::decode(hexs).map_err(|_| MacParseError)?;
        let mut o = [0u8; 6];
        o.copy_from_slice(&v);
        Ok(Self(o))
    }
}

impl Serialize for Mac {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Mac {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_formats() {
        let m: Mac = "02:00:00:AA:bb:01".parse().unwrap();
        assert_eq!(m.to_string(), "02:00:00:aa:bb:01");
        assert_eq!("0200-00aa-bb01".parse::<Mac>().unwrap(), m);
        assert_eq!(m.compact(), "020000aabb01");
        assert!(m.is_locally_administered());
        assert!(!m.is_multicast());
        assert!("ff:ff:ff:ff:ff:ff".parse::<Mac>().unwrap().is_multicast());
        assert!("01:00:5e:00:00:01".parse::<Mac>().unwrap().is_multicast());
        assert!("33:33:00:00:00:01".parse::<Mac>().unwrap().is_multicast());
        assert!("02:00:00".parse::<Mac>().is_err());
        assert!("zz:00:00:00:00:00".parse::<Mac>().is_err());
    }
}
