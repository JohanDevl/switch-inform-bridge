//! Known inform vectors. See `tests/vectors/README.md` for their provenance.

pub struct ExternalVector {
    pub json: &'static str,
    pub mac: &'static str,
    pub zlib_hex: &'static str,
    pub packet_hex: &'static str,
}

/// Produced by `tests/vectors/gen_cbc_vector.py` (Python zlib + `openssl enc -aes-128-cbc`).
pub const CBC_OPENSSL: ExternalVector = ExternalVector {
    json: r#"{"_type":"noop","interval":10,"server_time_in_utc":"1700000000000"}"#,
    mac: "02:00:00:00:00:01",
    zlib_hex: "789cab568a2fa92c4855b252cacbcf2f50d251cacc2b492d2a4bcc51b23234d0512a06b2538be24b327353e333f3e24b4b92812a0dcd0d1040a91600f99614f4",
    packet_hex: "544e4255000000000200000000010003000102030405060708090a0b0c0d0e0f00000001000000504181768c5aa32a78fb71a4cb53608fd6ffa5d3efd055bd218b9f1aacb4fd603246cf1a42c0bb437a83533c32ea67a31496c7f3794bd2e4a1208af41372c91dd5d12e0c162c7eb8099803595eb0b7f32e",
};

/// Produced by `tests/vectors/gen_gcm_vector.mjs` (Node.js zlib + crypto
/// `aes-128-gcm`, 16-byte IV, 40-byte header as AAD), IV f0..ff.
pub const GCM_NODE: ExternalVector = ExternalVector {
    json: r#"{"_type":"setparam","cfgversion":"0123456789abcdef"}"#,
    mac: "02:00:00:00:00:02",
    zlib_hex: "789cab568a2fa92c4855b2522a4e2d29482c4acc55d2514a4e4b2f4b2d2acecccf53b2523230343236313533b7b04c4c4a4e494d53aa0500cde210bf",
    packet_hex: "544e425500000000020000000002000bf0f1f2f3f4f5f6f7f8f9fafbfcfdfeff000000010000004c0ade14897962866c7bbb7da4e881b304ab0fbdd5a36fc0545b19b3b77876b736314f4450aad08f5f739c2f57523f0f3036fda4a600edd359bee06a6736433dd459499ba251f550e37133381c",
};
