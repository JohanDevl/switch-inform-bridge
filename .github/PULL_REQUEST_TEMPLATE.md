<!-- Target branch: develop (main only receives release PRs from develop). -->

## Summary

<!-- What changes and why. Link the issue if there is one. -->

## Validation

<!-- What you ran (commands, lab: fixtures, throwaway controller...) and the
     result. Say what you could NOT test, and why. -->

## Checklist

- [ ] Targets `develop`, from a `feat/…` or `fix/…` branch
- [ ] `cargo fmt`, `cargo clippy -D warnings` and `cargo test` pass
- [ ] `CHANGELOG.md` updated under `Unreleased` (user-visible changes only)
- [ ] Documentation values only (RFC 5737 IPs, `00:00:5e:00:53:xx` or `02:…` MACs): no real MAC, IP, password or serial
- [ ] Driver changes keep the safety rules (allow-list, one login, deadline, logout on every path, ≤ 1 read/min, no write outside opt-in port control)
