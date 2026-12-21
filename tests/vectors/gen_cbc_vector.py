#!/usr/bin/env python3
"""Generate the independent AES-CBC inform vector used by core/src/test_vectors.rs.

Uses only the Python standard library (zlib, struct) and the `openssl` CLI for
AES-128-CBC, so the vector does not depend on the Rust implementation.

    python3 -I tests/vectors/gen_cbc_vector.py
"""
import struct
import subprocess
import zlib

KEY = "ba86f2bbe107c7c57eb5f2690775c712"  # MD5("ubnt"), the factory key
IV = bytes(range(16))
MAC = "02:00:00:00:00:01"  # locally administered, documentation-only
JSON = '{"_type":"noop","interval":10,"server_time_in_utc":"1700000000000"}'

compressed = zlib.compress(JSON.encode(), 6)
cipher = subprocess.run(
    ["openssl", "enc", "-aes-128-cbc", "-K", KEY, "-iv", IV.hex()],
    input=compressed, capture_output=True, check=True,
).stdout
flags = 0x01 | 0x02  # encrypted + zlib
header = (
    b"TNBU" + struct.pack(">I", 0) + bytes.fromhex(MAC.replace(":", ""))
    + struct.pack(">H", flags) + IV + struct.pack(">I", 1) + struct.pack(">I", len(cipher))
)
print("json      :", JSON)
print("zlib_hex  :", compressed.hex())
print("packet_hex:", (header + cipher).hex())
