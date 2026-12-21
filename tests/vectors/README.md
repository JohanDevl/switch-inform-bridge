# Inform test vectors

The codec is tested against vectors produced by implementations that share no
code with this repository:

| Vector | Generator | Cipher | Checks |
|---|---|---|---|
| `CBC_OPENSSL` | `gen_cbc_vector.py`: Python `zlib` + `openssl enc -aes-128-cbc` | AES-128-CBC, PKCS#7 | decode gives the JSON; sealing the same zlib stream with the same IV gives the exact bytes |
| `GCM_NODE` | `gen_gcm_vector.mjs`: Node.js `zlib` + `crypto` (`aes-128-gcm`) | AES-128-GCM, 16-byte nonce, 40-byte header as AAD | same |

Both use the public factory key `MD5("ubnt")` and locally administered MACs.
The values are copied into `crates/core/src/test_vectors.rs`.

Interoperability with a real controller (UniFi Network Application 10.6.109,
disposable lab container) was checked end to end: pre-adoption informs in
AES-CBC with the factory key, then the controller's `setparam` switching the
device to its own key and AES-GCM. Controller replies are not committed because
they carry the lab device key.
