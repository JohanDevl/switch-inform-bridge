#!/usr/bin/env python3
"""Checks that a file is a static Linux ELF executable for the given arch.

Usage: check-elf.py <file> <x86_64|aarch64>

Static means no PT_INTERP program header (no dynamic loader needed), so the
binary runs on any Linux of that architecture, distroless/static included.
"""
import struct
import sys

MACHINES = {"x86_64": 0x3E, "aarch64": 0xB7}
PT_INTERP = 3


def main() -> int:
    path, arch = sys.argv[1], sys.argv[2]
    with open(path, "rb") as f:
        data = f.read()
    if data[:4] != b"\x7fELF":
        print(f"{path}: not an ELF file", file=sys.stderr)
        return 1
    if data[4] != 2 or data[5] != 1:
        print(f"{path}: not a 64-bit little-endian ELF", file=sys.stderr)
        return 1
    machine = struct.unpack_from("<H", data, 18)[0]
    if machine != MACHINES[arch]:
        print(f"{path}: e_machine 0x{machine:x}, expected {arch} (0x{MACHINES[arch]:x})", file=sys.stderr)
        return 1
    phoff = struct.unpack_from("<Q", data, 32)[0]
    phentsize, phnum = struct.unpack_from("<HH", data, 54)
    for i in range(phnum):
        (p_type,) = struct.unpack_from("<I", data, phoff + i * phentsize)
        if p_type == PT_INTERP:
            print(f"{path}: dynamically linked (has PT_INTERP)", file=sys.stderr)
            return 1
    print(f"{path}: ELF64 {arch}, static, {len(data)} bytes")
    return 0


if __name__ == "__main__":
    sys.exit(main())
