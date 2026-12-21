// Generate the independent AES-GCM inform vector used by core/src/test_vectors.rs.
// Uses only Node.js built-ins (zlib + crypto/OpenSSL), not the Rust code.
//
//     node tests/vectors/gen_gcm_vector.mjs
import { createCipheriv } from "node:crypto";
import { deflateSync } from "node:zlib";

const KEY = Buffer.from("ba86f2bbe107c7c57eb5f2690775c712", "hex"); // MD5("ubnt")
const IV = Buffer.from([...Array(16).keys()].map((i) => 0xf0 + i)); // f0..ff
const MAC = Buffer.from("020000000002", "hex"); // locally administered
const JSON_TEXT = '{"_type":"setparam","cfgversion":"0123456789abcdef"}';

const compressed = deflateSync(Buffer.from(JSON_TEXT), { level: 6 });
const flags = 0x01 | 0x02 | 0x08; // encrypted + zlib + GCM
const header = Buffer.alloc(40);
header.write("TNBU", 0, "ascii");
header.writeUInt32BE(0, 4); // packet version
MAC.copy(header, 8);
header.writeUInt16BE(flags, 14);
IV.copy(header, 16);
header.writeUInt32BE(1, 32); // payload version
header.writeUInt32BE(compressed.length + 16, 36); // ciphertext + tag
const c = createCipheriv("aes-128-gcm", KEY, IV);
c.setAAD(header);
const body = Buffer.concat([c.update(compressed), c.final(), c.getAuthTag()]);
console.log("json      :", JSON_TEXT);
console.log("zlib_hex  :", compressed.toString("hex"));
console.log("packet_hex:", Buffer.concat([header, body]).toString("hex"));
