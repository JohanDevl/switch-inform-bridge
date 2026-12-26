# Contributing

Thanks for your interest. Issues and pull requests are welcome; please read
this first.

## Branches

* `develop` is the integration branch. **Open pull requests against
  `develop`**, from a `feat/<topic>` or `fix/<topic>` branch.
* `main` holds releases only. It moves through a release pull request
  `develop` -> `main` opened by the maintainer; CI fails any other pull
  request into `main`.
* Nobody pushes directly to `develop` or `main`.

## Pull requests

* Keep a pull request to one topic. Describe what changes, why, and how you
  checked it (commands run, lab used); say what you could not test.
* CI must be green: `cargo fmt`, `cargo clippy -D warnings`, the tests, the
  MSRV check (`rust-version` in `Cargo.toml`), `cargo-deny` (`deny.toml`)
  and the multi-arch image build.
* Add an entry under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md) for
  user-visible changes (not for tests or CI-only changes).
* Use **documentation values only** in code, tests, fixtures, docs and
  screenshots: RFC 5737 IPs (`192.0.2.x`, `198.51.100.x`, `203.0.113.x`),
  RFC 7042 MACs (`00:00:5e:00:53:xx`) or locally administered MACs
  (`02:…`). Never commit a real MAC, IP, password, serial or controller
  export.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

## Safety rules for drivers

The bridge talks to production switches with fragile web UIs. A change to a
driver must keep: a fixed allow-list of requests, a single login per session,
a hard deadline, a logout on every path, and at most one read per minute.
The project is read-only by default. The only write path, enabling and
disabling a port, is opt-in, limited to listed ports, sent at most once per
session, checked field by field before it leaves and confirmed by a read-back:
keep all of that. Do not add another write path without discussing its design
in an issue first. Test against fixtures (`switch.fixtures_dir`) or the
`fake_switch` example, and never against someone else's hardware.

## Releases (maintainer)

1. On `develop` (through a pull request): bump `[workspace.package] version`
   in `Cargo.toml`, move the `Unreleased` entries of `CHANGELOG.md` into a
   dated `## [X.Y.Z] - YYYY-MM-DD` section.
2. Open the pull request `develop` -> `main`. CI (`release-pr`) checks the
   source branch, that tag `vX.Y.Z` does not exist yet and that the CHANGELOG
   section exists and is dated. It also runs when a pull request is
   retargeted to `main`.
3. Merge it. CI on `main` creates the tag, the GitHub Release with the static
   binaries and checksums, and pushes the `X.Y.Z`, `X.Y`, `latest` and `main`
   images, all built from scratch in a throwaway builder.

By contributing, you agree that your contributions are licensed under the
[MIT License](LICENSE).
