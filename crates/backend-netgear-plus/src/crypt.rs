//! Login password hashing used by NETGEAR "Plus" EMx firmwares.
//!
//! The login page carries a random `rand` value; the browser sends
//! `md5(merge(password, rand))` where `merge` interleaves the characters of
//! both strings. Same algorithm as `py-netgear-plus` (`netgear_crypt.merge_hash`).

use md5::{Digest, Md5};

/// Interleave two strings character by character; the longer tail is appended.
pub fn merge(a: &str, b: &str) -> String {
    let mut out = String::with_capacity(a.len() + b.len());
    let (mut ia, mut ib) = (a.chars(), b.chars());
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => break,
            (x, y) => {
                if let Some(c) = x {
                    out.push(c);
                }
                if let Some(c) = y {
                    out.push(c);
                }
            }
        }
    }
    out
}

/// `md5(merge(password, rand))` as lower-case hex.
pub fn merge_hash(password: &str, rand: &str) -> String {
    hex::encode(Md5::digest(merge(password, rand).as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_interleaves() {
        assert_eq!(merge("abc", "12"), "a1b2c");
        assert_eq!(merge("a", "123"), "a123");
        assert_eq!(merge("", "xy"), "xy");
    }

    #[test]
    fn merge_hash_known_value() {
        // md5("p1a2s3s") computed independently: `printf p1a2s3s | md5sum`.
        assert_eq!(
            merge_hash("pass", "123"),
            "6ac2f6e894214fdb06d24f180258d5fd"
        );
    }
}
