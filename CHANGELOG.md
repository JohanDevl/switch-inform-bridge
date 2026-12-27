# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
While the version is `0.y.z`, a minor bump may change the configuration format.

<!-- The CI publishes the section whose heading matches the version in
     Cargo.toml as the GitHub Release notes. Before the release PR
     (develop -> main), date that section on develop, through a pull request
     (`## [X.Y.Z] - YYYY-MM-DD`): CI refuses to release an undated one. -->

## [Unreleased]

## [0.2.1] - 2026-12-27

Documentation only: the program is the same as 0.2.0.

### Added

- README: link to the project's website, <https://switch-inform-bridge.johandev.com>,
  and to the two articles about the project, in English and French.
- README: screenshots of a GS810EMX in UniFi Network (ports, topology, device
  panel, adoption), taken in a throwaway controller with the bridge in lab mode.

## [0.2.0] - 2026-12-26

**Port control**, opt-in: enabling and disabling switch ports from UniFi
Network. Without the new `[control]` section, the bridge stays read-only and
sends the switch the same requests as 0.1.1, apart from the fix below.

Tested on a real GS810EMX (firmware 1.7.1.3, UniFi Network 11.2.51): three ports
with nothing plugged in, two of them with a label, were each disabled, then
enabled again, and nothing else changed. Every write is checked by a read-back.
Try it first on a port with nothing plugged in.

### Added

- `[control]` (`enabled`, `allowed_ports`): a port disabled or enabled in the
  controller is disabled or enabled on the switch, for the listed ports only.
  Off by default, GS810EMX only. The bridge refuses to start if the list
  contains the uplink port, or if `inform.uplink_port` is not set explicitly.
  Never list the port of the host running the bridge.
- Only a change made in the controller leads to a write: adoption, restarts,
  re-adoption and other settings never do. The last wanted states are kept in
  `state_file` (0.1 ignores them). When enabling it on a bridge that is already
  adopted, change any setting of the device once: the first configuration
  received is only a baseline. Never restore an old `state_file` while port
  control is enabled without removing `port_desired` from it: a port could be
  disabled without any click.
- Write sessions of their own, serialised with the reads: at most one write,
  its content checked field by field, confirmed only by reading the page back.
  One retry at most, 30 s between two write sessions, quick toggles grouped.
- Port control locks itself until a restart if a write changed anything else,
  or left the port in a state that was not asked for (a forced speed). When the
  read-back fails, this is checked on the next page read, before another write.
- Ports with a forced speed, or with a label that cannot be read whole and sent
  back unchanged (shown in a form field or next to the port number, for
  example), are refused.
- With port control, the controller shows the administrative state read from
  the switch, and the log tells at start-up which ports can be controlled, with
  the label read for each: compare it with the switch's web UI.
- The bridge informs the controller as soon as a write session ends, instead of
  waiting for the interval the controller asked for.
- `check` prints whether port control is enabled.
- `fake_switch` example: a fake GS810EMX for tests and labs.

### Fixed

- No logout is sent any more when the switch closed the session by itself
  during a read (it answers with its login page). That logout replayed a dead
  token, which can freeze or reboot the switch. Every other path still logs
  out, including when a port label looks like part of the login page.

## [0.1.1] - 2026-12-22

Maintenance release, and the first one with a public repository. The switch
and controller behaviour is unchanged.

### Changed

- The repository is renamed `switch-inform-bridge` (was `netgear-unifi-bridge`),
  matching the binary and image names. Old URLs redirect.
- Dependencies: `rand` 0.10 (inform IVs still come from the OS-seeded
  thread-local CSPRNG), `toml` 1.2 (the configuration file may now use
  TOML 1.1 syntax, such as multi-line inline tables), `scraper` 0.29 (NETGEAR
  page parsing, same results on the fixtures). `rand` 0.8 and the old `phf`
  crates leave the dependency tree. `aes` stays on 0.8 with `cbc` 0.1 and
  `aes-gcm` 0.10: the 0.9 line needs Rust 1.89, above the 1.88 MSRV. (#17)
- Dependencies: `md-5` 0.11 (NETGEAR login hash, same output on the test
  vectors, non-ASCII passwords included) and `thiserror` 2. (#19, #21, #23)
- README: ten Mermaid diagrams (architecture, switch session, adoption,
  topology, traffic rates and more). (#18, #22)
- Images and binaries are now built on GitHub-hosted runners.
- README: with Docker on Linux, the password file must belong to the
  container's user (uid 65532), otherwise the bridge cannot read it.

## [0.1.0] - 2026-12-21

First version: step 1 of the project, **read-only**. In production against a
NETGEAR GS810EMX since 2026-12-21.

### Added

- Inform protocol on behalf of a non-UniFi switch: TNBU framing, AES-128-CBC
  and AES-128-GCM, zlib and snappy, adoption with the factory key then the
  device key (stored in a `0600` state file). Configuration pushed by the
  controller is acknowledged and logged, never applied; upgrade and reboot
  commands are ignored. No discovery broadcast. (#1)
- `netgear-plus` driver for the NETGEAR "Plus" EMx web UI, tested on the
  GS810EMX (GS110EMX and XS512EM untested): an allow-list of five requests,
  a single login POST, an 8 s deadline per session, a logout on every path
  (error, timeout, panic, cancellation), at most one read per minute, with
  back-off. Reads port link, speed, duplex, byte counters and CRC errors. (#1)
- Impersonated UniFi model chosen from the port layout through a table
  (`USLP8P` for the GS810EMX), and a reported firmware version that the
  controller (UniFi Network 10.6) does not offer to upgrade. (#1)
- `run`, `check` and `read-once` commands; lab mode on captured, anonymised
  pages (`switch.fixtures_dir`). (#1)
- `[inform.uplink_neighbor]`: a declared upstream device, reported as the
  LLDP neighbour of the uplink port, so the controller draws the link to the
  gateway. (#3)
- Per-port `mac_table` in the payload, for drivers that can read one (the
  EMx cannot). (#3)
- `[[inform.static_clients]]`: optional, declarative list of clients per
  port, reported while their port has link, validated at start-up. (#4)
- `[inform.uplink_neighbor] port_mac`, and the uplink neighbour in the uplink
  port's `mac_table`, so the controller resolves the gateway port number. (#6)
- Steady traffic rates: byte counters ramp linearly between two reads, so the
  controller's own rate computation shows a steady rate instead of zeros and
  spikes; counter resets and impossible deltas are held rather than shown as
  spikes, for rx and tx separately. (#3, #4)
- The state file records the MAC its key was issued for; the bridge refuses
  to start if `inform.mac` no longer matches it. (#3, #4)
- Container image: distroless static, non-root (uid 65532), `/data` owned by
  that user so a named volume is writable; the bridge checks at start-up that
  it can write its state. (#1, #8)
- Release pipeline: multi-arch image (`linux/amd64`, `linux/arm64`,
  cross-compiled) on GHCR, static musl release binaries with SHA-256
  checksums, and a GitHub Release per version, all published by CI from
  `main`. CI on a self-hosted runner, MSRV check (Rust 1.88), `cargo-deny`
  audit, Dependabot. (#2, #8)
- README, `CONTRIBUTING.md`, `SECURITY.md`, issue and pull request templates.
  (#5, #8)

### Known limitations

- Read-only: nothing set in the controller is applied to the switch.
- The EMx web UI has no MAC address table: clients behind the switch are not
  learnt (see `static_clients`).
- The uplink neighbour is declared, not read: it goes stale if the cable
  moves.
- On a site with a UniFi OS gateway, the uplink rate the controller shows is
  computed by the gateway, not from the bridge's counters.

[Unreleased]: https://github.com/JohanDevl/switch-inform-bridge/compare/v0.2.1...HEAD
[0.2.1]: https://github.com/JohanDevl/switch-inform-bridge/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/JohanDevl/switch-inform-bridge/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/JohanDevl/switch-inform-bridge/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/JohanDevl/switch-inform-bridge/releases/tag/v0.1.0
