#!/usr/bin/env python3
"""Checks every platform of a multi-arch image exported as an OCI archive.

Usage: check-image.py <image.oci.tar> <dist>

<image.oci.tar> comes from `docker buildx build --platform ... --output
type=oci,dest=...`; <dist> holds the release binaries
(<dist>/linux_<arch>/switch-inform-bridge). For linux/amd64 and linux/arm64:

  * the image config has the right architecture, runs as nonroot:nonroot,
    with the expected entrypoint;
  * /data is a directory owned by 65532:65532, mode 0755 (Docker initialises
    a named volume from it: it must be writable by the bridge);
  * /usr/local/bin/switch-inform-bridge is byte-identical to the release
    binary of that architecture.

Reads the archive only: nothing is run, no emulation needed.
"""
import hashlib
import io
import json
import sys
import tarfile

EXPECTED = {"amd64", "arm64"}
BINARY = "usr/local/bin/switch-inform-bridge"
ENTRYPOINT = ["/usr/local/bin/switch-inform-bridge"]
USER = "nonroot:nonroot"
UID = GID = 65532
INDEX_TYPES = {
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
}


def main() -> int:
    archive, dist = sys.argv[1], sys.argv[2]
    errors = []
    with tarfile.open(archive) as oci:

        def blob(digest):
            algo, hexdigest = digest.split(":", 1)
            f = oci.extractfile(f"blobs/{algo}/{hexdigest}")
            data = f.read()
            if hashlib.new(algo, data).hexdigest() != hexdigest:
                raise SystemExit(f"{archive}: blob {digest} does not match its digest")
            return data

        def manifests(index):
            for desc in index["manifests"]:
                if desc["mediaType"] in INDEX_TYPES:
                    yield from manifests(json.loads(blob(desc["digest"])))
                else:
                    yield desc

        index = json.loads(oci.extractfile("index.json").read())
        seen = set()
        for desc in manifests(index):
            arch = desc.get("platform", {}).get("architecture")
            if arch not in EXPECTED:
                # Attestation manifests (unknown/unknown) carry no image.
                continue
            seen.add(arch)
            manifest = json.loads(blob(desc["digest"]))
            config = json.loads(blob(manifest["config"]["digest"]))
            cfg = config.get("config", {})
            if config.get("architecture") != arch:
                errors.append(f"linux/{arch}: config architecture {config.get('architecture')!r}")
            if cfg.get("User") != USER:
                errors.append(f"linux/{arch}: User {cfg.get('User')!r}, expected {USER!r}")
            if cfg.get("Entrypoint") != ENTRYPOINT:
                errors.append(f"linux/{arch}: Entrypoint {cfg.get('Entrypoint')!r}")
            # Walk the layers in order: the last entry for a path wins.
            data_dir = binary = None
            for layer in manifest["layers"]:
                with tarfile.open(fileobj=io.BytesIO(blob(layer["digest"]))) as t:
                    for m in t:
                        name = m.name.lstrip("./").rstrip("/")
                        if name == "data":
                            data_dir = (m.isdir(), m.uid, m.gid, m.mode & 0o7777)
                        elif name == BINARY and m.isfile():
                            binary = hashlib.sha256(t.extractfile(m).read()).hexdigest()
            if data_dir != (True, UID, GID, 0o755):
                errors.append(f"linux/{arch}: /data is {data_dir} (is_dir, uid, gid, mode), "
                              f"expected (True, {UID}, {GID}, 0o755)")
            with open(f"{dist}/linux_{arch}/switch-inform-bridge", "rb") as f:
                release = hashlib.sha256(f.read()).hexdigest()
            if binary != release:
                errors.append(f"linux/{arch}: image binary {binary} != release binary {release}")
            if not any(e.startswith(f"linux/{arch}:") for e in errors):
                print(f"linux/{arch}: User {USER}, /data {UID}:{GID} 0755, binary {release}")
    if seen != EXPECTED:
        errors.append(f"platforms in the image: {sorted(seen)}, expected {sorted(EXPECTED)}")
    for e in errors:
        print(f"::error::{e}")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
