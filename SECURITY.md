# Security policy

## Supported versions

Only the latest release receives fixes. The `develop` image is a pre-release
for testing.

## Reporting a vulnerability

Please **do not open a public issue** for a security problem. Report it
privately through GitHub's
[private vulnerability reporting](https://github.com/JohanDevl/switch-inform-bridge/security/advisories/new)
("Report a vulnerability" in the Security tab).

Include what you found, the version or image tag, and how to reproduce it,
with documentation values instead of your real addresses and no credentials.
You should get an answer within a week. Once a fix is released, the advisory
is published with credit to you if you wish.

## Scope

In scope, for example:

* anything that makes the bridge send a request to the switch outside its
  allow-list, more than one login per session, more often than the
  configured interval, or that leaves a web session open;
* anything that changes a setting on the switch while port control is off, or,
  with `[control]`, anything but the enabled/disabled state of a port of
  `allowed_ports`; a write without a change made in the controller; a write
  sent more than once in a session or more than twice per order;
* leaks of the switch password or of the device key (logs, `read-once`
  output, files other than the `0600` state file);
* acceptance of a forged or tampered inform reply, or informs sent to a URL
  other than the configured one.

Out of scope: vulnerabilities of the switch firmware or of UniFi Network
themselves (report them to NETGEAR or Ubiquiti), and attacks that require
control of the host running the bridge.

## Design notes

The bridge holds two secrets: the switch's web UI password (read from a file
or `SIB_SWITCH_PASSWORD`, never logged, zeroed on drop) and the device key
issued by the controller at adoption (only in the state file, mode `0600`).
With port control (`[control]`, off by default), whoever administers the
controller can disable the ports of `allowed_ports`, and so can anyone able to
write to `state_file` or to forge inform replies with the device key. Keep the
list short; the uplink port is always refused.
The switch's web UI is plain HTTP on the consumer models supported today:
run the bridge on the same trusted network segment as the switch.
