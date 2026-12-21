#!/usr/bin/env bash
# Verifies the release binaries produced by `--target artifacts` for
# linux/amd64 and linux/arm64 (layout: <dist>/linux_<arch>/switch-inform-bridge):
#   1. each is a static ELF of the right architecture;
#   2. each runs: `--version` prints the Cargo version, and `check` accepts
#      config.example.toml (no network I/O).
# amd64 runs directly on the (amd64) runner. arm64 runs under QEMU user-mode
# emulation in a throwaway container ($QEMU_IMAGE, e.g. tonistiigi/binfmt):
# the emulator is called explicitly, so no binfmt_misc registration is needed
# on the host.
set -euo pipefail
dist=${1:?usage: verify-binaries.sh <dist> <version>}
version=${2:?usage: verify-binaries.sh <dist> <version>}
: "${QEMU_IMAGE:?set QEMU_IMAGE}"
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
expected="switch-inform-bridge $version"

python3 -I "$here/check-elf.py" "$dist/linux_amd64/switch-inform-bridge" x86_64
python3 -I "$here/check-elf.py" "$dist/linux_arm64/switch-inform-bridge" aarch64

amd64="$dist/linux_amd64/switch-inform-bridge"
got=$("$amd64" --version)
[ "$got" = "$expected" ] || { echo "::error::amd64 --version: '$got', expected '$expected'"; exit 1; }
"$amd64" --config "$root/config.example.toml" check >/dev/null
echo "amd64: $got, check OK"

# arm64 under qemu-user. This qemu build takes argv[0] as the argument after
# the program path, hence the repeated name.
run_arm64() {
  local cid out rc=0
  cid=$(docker create --entrypoint /usr/bin/qemu-aarch64 "$QEMU_IMAGE" \
    /sib switch-inform-bridge "$@")
  docker cp "$dist/linux_arm64/switch-inform-bridge" "$cid:/sib" >/dev/null
  docker cp "$root/config.example.toml" "$cid:/config.toml" >/dev/null
  out=$(docker start -a "$cid" 2>&1) || rc=$?
  docker rm -f "$cid" >/dev/null
  printf '%s\n' "$out"
  return "$rc"
}
got=$(run_arm64 --version)
[ "$got" = "$expected" ] || { echo "::error::arm64 --version: '$got', expected '$expected'"; exit 1; }
run_arm64 --config /config.toml check >/dev/null
echo "arm64 (qemu-user): $got, check OK"
