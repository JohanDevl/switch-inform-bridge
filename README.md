# switch-inform-bridge

Show a **non-UniFi managed switch** in a **UniFi Network** controller, without
touching the switch firmware. A small Rust daemon speaks the UniFi *inform*
protocol on behalf of the switch and feeds the controller with the real port
state, read from the switch's own web interface.

**Read-only.** Configuration pushed by the controller (port profiles, VLANs,
PoE, firmware upgrades, reboots) is received, logged and acknowledged so the
device stays adopted, but it is **never applied** to the switch. This release
contains no code able to change a setting on the switch.

> Not affiliated with or endorsed by Ubiquiti Inc. "UniFi" is used only to
> describe compatibility. NETGEAR is a trademark of its owner.

| Driver | Model | Status |
|---|---|---|
| `netgear-plus` | GS810EMX (Nighthawk SX10), firmware 1.7.1.3 | tested |
| `netgear-plus` | GS110EMX | untested |
| `netgear-plus` | XS512EM | untested (no 12-port UniFi model in the table: set `unifi_model` yourself) |

## Warning

* **The switch web UI is fragile.** Consumer "Plus" switches accept a single
  web session, and some firmwares freeze or reboot on unexpected requests (for
  example replaying an expired session token). The bridge is built around this:
  an allow-list of five requests, one login per session, a hard deadline, and a
  logout on every path. Do not loosen these limits.
* **One session at a time.** While the bridge reads the switch (about 4.3 s
  per read on a GS810EMX, logout included), you cannot log in to its web UI,
  and if you are logged in, the bridge's read fails (it backs off and retries
  later). Do not run two tools that read the same switch.
* **Conservative interval.** The default (and minimum) is one read per minute.
  Informs to the controller are answered from a cache and never trigger a read.
* Models other than the GS810EMX are **untested**.

## How it works

```
 UniFi Network  <-- inform (HTTP, AES) every ~10 s --  switch-inform-bridge  -- 1 read / min (HTTP) -->  switch web UI
  controller    -- setparam / noop / upgrade ------->   (cache + state)        <-- HTML pages ---------
```

* **Inform side** (`crates/core`): TNBU framing, AES-128-CBC and AES-128-GCM,
  zlib (and snappy on decode). Before adoption the factory key is used; the
  controller's first `setparam` delivers the device key and usually switches to
  AES-GCM. The key is stored in a JSON state file created with mode `0600`.
  The bridge only ever posts to the configured inform URL: URLs suggested by
  the controller are ignored. It sends **no discovery broadcast**: you adopt it
  by pointing it at your controller (see below).
* **Switch side** (`crates/backend-netgear-plus`): one read is
  `GET /` (login page, random `rand`) -> `POST /homepage.html`
  (`md5(merge(password, rand))`) -> `GET /iss/specific/port_settings.html` ->
  `GET /iss/specific/interface_stats.html` -> `GET /iss/specific/logout.html`.
  Every other method or path is refused by a guard before reaching the
  network; the logout runs after errors, timeouts and panics, and a cancelled
  read spawns its logout from `Drop`. The session token is never reused after
  the logout.
* **Cache** (`crates/core/src/poller.rs`): a single task reads the switch at
  the configured interval (minimum 60 s, exponential back-off up to 15 min on
  failures) and keeps the last snapshot. Byte rates are computed from two
  consecutive successful reads (byte delta / time delta) and stay constant
  until the next read: every inform served from the cache reports the same
  rate, with no drop to zero between reads (the byte counters themselves are
  ramped between reads, see "Topology"). A counter going backwards (switch
  reboot, cleared counters) or a delta above what the link can carry gives a
  rate of 0 for that interval instead of a spike; after a failed read the next
  good one averages over the whole gap. If no read has succeeded for
  `poll.stale_after_intervals` intervals (default 5, i.e. 5 minutes), the
  bridge **stops informing** until a read succeeds again: the controller shows
  the device offline rather than a frozen state (ports up, counters stuck).

### Impersonated UniFi model

The model is chosen from the port layout the driver declares, through a table
(`crates/core/src/models.rs`), not from the switch name. The rule: same number
of ports, then the closest number of multi-gig ports, then the closest layout
position by position, then the same PoE capability. For the GS810EMX
(2 x 10G + 8 x 1G, 10 ports) this gives **`USLP8P` (USW Pro 8 PoE)**:
8 x 1G + 2 x 10G, a model every current controller knows. No 10-port UniFi
model with ten RJ45 ports and no PoE is known to the controller database
(`USW-Flex-2.5G-8` is not known to Network 10.6), so PoE is reported as absent
on every port. Ports are reported 1:1, so the controller draws the two 10G
ports as "SFP+ 1/2" (ports 9-10) while the real multi-gig ports of the
GS810EMX are ports 1-2; the speed shown for each port is the real one.

### Firmware upgrades

The controller marks a device "upgradable" whenever the reported version
differs from the latest release it knows for the model, even a higher one. The
bridge reports `7.6.11.17272` by default (latest USW release known to
Network 10.6), configurable with `inform.firmware`. Upgrade commands, manual
or automatic, are logged and ignored; the device stays connected.

## Configuration

`config.example.toml`:

```toml
[switch]
driver = "netgear-plus"
model = "GS810EMX"
host = "192.0.2.10"                    # switch web UI address
password_file = "/run/secrets/switch_password"   # or env SIB_SWITCH_PASSWORD

[poll]
interval_secs = 60                     # minimum 60
max_backoff_secs = 900
stale_after_intervals = 5              # no good read for 5 intervals: stop informing

[inform]
url = "http://192.0.2.1:8080/inform"   # controller inform URL
mac = "02:00:00:00:00:01"              # MAC shown in the controller (see "Which MAC")
ip = "192.0.2.10"                      # IP shown in the controller
hostname = "gs810emx"
unifi_model = "auto"                   # or e.g. "USLP8P"
uplink_port = 1                        # switch port cabled to the gateway / upstream switch
state_file = "/data/state.json"

[inform.uplink_neighbor]               # optional, recommended (see "Topology")
chassis_mac = "00:00:5e:00:53:fe"      # MAC of the upstream device, as shown in the controller
port = 5                               # its port the switch is plugged into
port_mac = "00:00:5e:00:53:05"         # optional: MAC of that port (LLDP port ID), see "Topology"

# [[inform.static_clients]]            # optional, repeatable (see "Clients behind the switch")
# mac = "00:00:5e:00:53:21"
# port = 3
# name = "nas"
```

* **Password**: first line of `password_file` (e.g. a Docker secret), or the
  `SIB_SWITCH_PASSWORD` environment variable. Never on the command line, never
  logged, zeroed on drop.
* **Inform URL**: if it uses a host name, the bridge resolves it (the
  controller rejects informs whose `inform_ip` is not an IP address).

All addresses in this README and in `config.example.toml` are documentation
values (RFC 5737 IPs, RFC 7042 `00:00:5e:00:53:xx` MACs, locally administered
`02:…` MACs).

### Which MAC

**Recommended when the bridge represents the switch itself** (the usual case,
`ip` = the switch's IP): set `inform.mac` to **the switch's own MAC** (on its
label, or in its web UI). The gateway already sees that MAC on the port the
switch is cabled to, and already knows the switch as a client with that IP:

* a different MAC with the same IP makes the controller report an **IP
  conflict** between the bridged device and the "client" that is the real
  switch;
* with the real MAC, the device and that client are one and the same: the
  conflict disappears and the controller can attach the device to the gateway
  port where it sees the MAC.

Use a **locally administered** MAC (second hex digit 2, 6, A or E, e.g.
`02:00:00:00:00:01`) only in a lab, or when `ip` is not the switch's own IP,
so that it cannot collide with a real device.

**Changing `inform.mac` means a new device for the controller** (it also
caches the model per MAC):

1. stop the bridge;
2. delete `state_file` (the device key belongs to the old MAC);
3. forget the old device in the controller;
4. start the bridge and adopt the new device.

The state file records the MAC its key was issued for: if `inform.mac` no
longer matches it, the bridge refuses to start and says so, instead of
informing with a key the controller cannot use. A file written by an earlier
version, adopted but without a MAC, gets the current `inform.mac` recorded at
the first start (nothing else in it changes) and is checked from the next
start on: upgrade **before** changing `inform.mac`, not at the same time.

### Topology

A UniFi switch tells the controller which device it hangs off through LLDP.
The NETGEAR switch's web UI exposes no LLDP neighbours, so the bridge reports
the one you configure in `[inform.uplink_neighbor]`, on `uplink_port`, the way
a UniFi switch does:

* `lldp_table`: `chassis_id` = `chassis_mac`, `port_id` = `port_mac` (or
  `Port <port>`), `local_port_idx` = `uplink_port`;
* `last_uplink`: `uplink_mac`, `uplink_remote_port`;
* an entry for `chassis_mac` in the uplink port's `mac_table` (and in the
  device-level `mac_table`): the address a switch learns from its upstream
  device.

All three are only reported while `uplink_port` has link, like a real
neighbour. In a UniFi Network 10.6 lab the controller then sets the device's
uplink to `uplink_source: "lldp_uplink"` with `uplink_mac` = the configured
MAC, and draws the edge in the topology.

**Remote port number** (`uplink.uplink_remote_port`, the edge's
`uplinkPortNumber`). Network 10.6 does not take it from the bridge's
`port_id`, nor from `last_uplink`. It takes it from the upstream device:
either from that device's own LLDP table (filled by the LLDP frames UniFi
switches and APs send, which the bridge cannot emit for the switch), or by
finding the upstream device in the uplink
port's `mac_table`, then this switch in the upstream device's
`downlink_table`, the port where it sees the switch's MAC. That is why the
bridge reports `chassis_mac` on the uplink port, and why "Which MAC" above
recommends the switch's real MAC: the gateway sees that one on its port. In
a 10.6 lab, a child bridge reported by its parent on port 3 gets
`uplink_remote_port: 3` and `uplinkPortNumber: 3`; without either half, the
port stays unknown (`uplinkPortNumber: 0`). `port_mac` (the upstream port's
MAC, e.g. the gateway's `port_table[].mac` for that port) makes the LLDP row
look like a UniFi device's; `port` stays the port number reported in
`last_uplink`.

Without it, the controller only learns the uplink from the gateway's own
forwarding table. The switch itself sends very little traffic (the bridge,
not the switch, talks to the controller), so its MAC can age out of the
gateway's table: the link then **comes and goes**, and the device reports no
`uplink_mac` of its own. Configure the neighbour even when
`inform.mac` is the switch's real MAC; `chassis_mac` is the MAC the controller
shows for the gateway (or upstream switch).

The neighbour is **declared, not read**: if the switch's cable moves to
another port of the gateway (or to another upstream device), the topology
stays wrong until you update `[inform.uplink_neighbor]` and restart the
bridge.

### Clients behind the switch (`static_clients`)

The GS810EMX/EMx web UI has **no MAC address table** (see "Known
limitations"): the bridge cannot learn which device is plugged into which
port, so by default the controller shows the clients behind the switch
directly under the gateway port the switch is plugged into.

As an option, you can **declare** the clients you know are plugged into a
given port:

```toml
[[inform.static_clients]]
mac = "00:00:5e:00:53:21"   # the client's MAC
port = 3                    # switch port it is plugged into (1-based)
name = "nas"                # optional, for you only: never sent to the controller

[[inform.static_clients]]
mac = "00:00:5e:00:53:22"   # e.g. a VM behind the same port
port = 3
```

* This list is **declarative**: it is not a reading of the switch and the
  bridge never verifies it. The only thing taken from the switch is the link
  state of the port: a client is reported in that port's `mac_table` (and in
  the device-level `mac_table`) **only while its port was up at the last
  successful read**. When the port goes down, the client disappears from the
  table at the next inform; before the first successful read nothing is
  reported. The controller then keeps listing the client for a few minutes
  (its own expiry: about 6 to 11 minutes in a Network 10.6 lab).
* **Keep it up to date**: if you plug a device into another port, or remove
  it, edit the list and restart the bridge. Otherwise the controller keeps
  showing it behind the old port as long as that port has link.
* A **wrongly declared** client (wrong MAC, or a device that is not plugged
  into that port at all) is shown behind that port for as long as the port
  has link, whatever is really connected to it: the bridge cannot tell.
* Entries have the shape of a learnt entry on a UniFi switch (`mac`,
  `port_idx`, `vlan` = 1, `age` = 0, `static` = false, `uptime`). The
  controller attaches a client to the deepest device that reports it on a
  non-uplink port.
* Checked at start-up (the bridge refuses to start otherwise): a valid unicast
  MAC (not 00:00:00:00:00:00, multicast or broadcast), not `inform.mac` nor
  the uplink neighbour's `chassis_mac`, each MAC declared once, a port that
  exists on the switch, never `uplink_port` (devices upstream of the switch
  must not be placed behind it). Several clients may share a port.
* Suited to stable wired clients (a PC, a NAS and the VMs/containers behind
  it). A laptop that moves between Wi-Fi and a desk port is better left out.

**Traffic.** The controller computes the rates it displays (`rx_bytes-r`,
`tx_bytes-r` of each port and of the uplink) **itself, from the byte counters
of consecutive informs**; the `*-r` values the bridge sends are overwritten.
The switch is read once a minute while informs go out every ~10 s, so raw
counters would show 0 most of the time and a spike when they move (seen in a
Network 10.6 lab: 0, 0, 0, then 3x the real rate). The bridge therefore
reports byte counters that **ramp linearly over one read interval** from the
previous read's values to the last read's values: their slope is the rate
measured between two real reads, and they never exceed a value actually read
(they lag one interval behind the switch). Each direction (rx, tx) of each
port is handled on its own:

* a counter that goes **backwards** (switch reboot, counters cleared) is
  reported as read, without a ramp, so that the controller sees the reset.
  If an earlier hold left the reported counter below the switch's, so that
  the new value is still above what was last reported, it **holds** instead
  (there is no decrease to show, and no spike);
* a counter whose growth over the interval **exceeds the link capacity**
  (the switch rebooted and the counter already grew past its old value) has
  no usable delta: the reported counter **holds** its last value for that
  interval, then ramps again with the real slope from the next read. It then
  stays below the switch's own counter by the unusable amount, so that the
  controller never computes a spike;
* the other direction keeps ramping normally in both cases.

The bridge also sends `rx_bytes-r`/`tx_bytes-r`/`bytes-r` on every port row,
and the uplink rate where Network 10.5+ reads it: `rx_rate`/`tx_rate` (bit/s)
on the uplink port row and in the `if_table` row named by `uplink`, plus the
device-level `bytes`, `rx_bytes`, `tx_bytes`, `*-r`, `rx_rate`, `tx_rate`
(seen from the clients: what the uplink receives is the device's download).
Rates appear two poll intervals after the start (the first interval has no
previous read), then change once per read.

Commands:

```sh
switch-inform-bridge --config config.toml check      # validate, print model mapping, no I/O
switch-inform-bridge --config config.toml read-once  # one read of the switch, JSON to stdout (no secrets)
switch-inform-bridge --config config.toml run        # the daemon (default)
```

## Running with Docker

```sh
docker build -t switch-inform-bridge .
docker run -d --name switch-inform-bridge --restart unless-stopped \
  --stop-timeout 30 \
  -v "$PWD/config.toml:/config/config.toml:ro" \
  -v "$PWD/switch_password:/run/secrets/switch_password:ro" \
  -v switch-inform-bridge-data:/data \
  switch-inform-bridge
```

With Compose:

```yaml
services:
  switch-inform-bridge:
    image: switch-inform-bridge
    restart: unless-stopped
    stop_grace_period: 30s
    volumes:
      - ./config.toml:/config/config.toml:ro
      - ./switch_password:/run/secrets/switch_password:ro
      - switch-inform-bridge-data:/data
volumes:
  switch-inform-bridge-data:
```

`switch_password` is a file readable only by you (mode `0600`) holding the
web UI password, or a Docker/Compose secret. The image is distroless
(`gcr.io/distroless/cc-debian12:nonroot`, about 45 MB), runs as a non-root user
(uid/gid **65532**) and needs no capability. It must reach the switch (HTTP,
port 80) and the controller (inform port, 8080 by default).

* **State directory (`/data`).** It holds the device key received at
  adoption; if it is lost, the device cannot reconnect after a restart until
  it is forgotten in the controller. A **named volume** (as above) is
  initialised from the image and already belongs to 65532. A **bind mount**
  (e.g. a Synology shared folder) is not: create the directory and give it to
  the bridge's user first:

  ```sh
  mkdir -p /volume1/docker/switch-inform-bridge/data
  sudo chown 65532:65532 /volume1/docker/switch-inform-bridge/data
  # then: -v /volume1/docker/switch-inform-bridge/data:/data
  ```

  The bridge checks at startup that it can write there and **refuses to
  start** otherwise, with a message pointing to this `chown`.
* **Stop timeout (30 s).** On `SIGTERM` the bridge lets a switch session in
  progress finish and log out. The worst case (read hitting its 8 s deadline,
  then the logout and its timeout) is about 17 s, more than Docker's default
  10 s before `SIGKILL`: set `--stop-timeout 30` / `stop_grace_period: 30s`,
  otherwise a stop during a read can leave the switch's web session open
  until it times out on the switch.

### Adoption

1. Start the bridge. It informs the controller with the factory key; the
   device appears as **pending adoption** (`USW Pro 8 PoE` for a GS810EMX).
2. Click **Adopt** in the controller. The controller answers with the device
   key; the bridge stores it in `state_file` and switches to AES-GCM.
3. The device becomes **Online** with its ports, speeds and counters.

Stopping the bridge (SIGTERM, or Ctrl-C during `read-once`) lets any switch
session in progress finish and log out before exiting.

## Rolling back

1. In the controller: device -> settings -> **Remove (Forget)**.
2. Stop and remove the container: `docker stop switch-inform-bridge && docker rm switch-inform-bridge`.
3. Delete the state volume (`docker volume rm switch-inform-bridge-data`).

Nothing has to be undone on the switch: the bridge never changes its
configuration.

## Known limitations

* Read-only: port enable/disable, VLANs, names and PoE set in the controller
  are not applied (they are logged). The controller may show settings that do
  not exist on the switch.
* **No client list per port.** The GS810EMX/EMx web UI has no MAC address
  table page: none in the NETGEAR user manuals (GS810EMX, GS110EMX), none in
  `py-netgear-plus`'s EMx pages, and the HOME page's "switch connections" is
  only a count. So nothing is read into `mac_table`, and the controller keeps
  showing the clients behind the switch **directly under the gateway port**
  the switch is plugged into. The payload carries a per-port `mac_table` (the
  shape UniFi switches use) for drivers that can read a forwarding table.
  Optional workaround: declare stable wired clients in
  `[[inform.static_clients]]` (see "Clients behind the switch"). That list is
  declarative, never verified, and goes stale when a cable moves.
* No LLDP read from the switch (the uplink neighbour is configured, see
  "Topology"), no packet counters: only link, speed, duplex, bytes in/out and
  CRC errors.
* Uptime shown is the bridge's uptime, not the switch's (not exposed by the
  allow-listed pages). A switch reboot is visible as counters going back down.
* The switch name, firmware version and serial are not read; the controller
  shows the configured hostname and the impersonated model.
* Port layout cosmetics: see "Impersonated UniFi model".
* The bridge is not a UniFi device: SSH, "locate", speed tests, reboot and
  firmware upgrade from the controller do nothing.

## Adding a driver

1. Create a crate (e.g. `crates/backend-<family>`) depending on
   `switch-inform-core`, and implement `switch_inform_core::SwitchBackend`:
   * `hardware()` declares the ports (index, RJ45 or cage, max speed) and PoE;
     the UniFi model is derived from it;
   * `read()` performs one complete, bounded session and returns a
     `SwitchSnapshot`. It must guarantee a single session at a time and close
     it on every path;
   * leave the write methods (`set_port_enabled`, `set_port_vlans`) and
     `write_capabilities()` at their defaults (unsupported) until the write
     path has its own design and review.
2. Add one arm in `crates/bridge/src/drivers.rs`.
3. Ship anonymised fixtures and parser tests; mark the model untested until it
   has run against real hardware.

A new model of the EMx family only needs a new `EmxModel` variant with its port
layout in `crates/backend-netgear-plus/src/lib.rs`.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

`switch.fixtures_dir` runs the full stack against the anonymised pages in
`crates/backend-netgear-plus/fixtures/gs810emx` without any switch. Inform
codec vectors and their independent generators are in `tests/vectors/`.

## Credits

* [`benklop/unifi-tlsg`](https://github.com/benklop/unifi-tlsg) (MIT): inform
  proxy for TP-Link switches; the inform codec, adoption flow and response
  handling were designed after it and rewritten in Rust.
* [`foxey/py-netgear-plus`](https://github.com/foxey/py-netgear-plus)
  (Apache-2.0): knowledge of the NETGEAR "Plus" EMx web UI (`EMxSeries` login,
  `merge_hash`, page layout); the fixtures follow its sample pages. No code is
  copied (the project ships no NOTICE file).
* Protocol documentation and prior art:
  [The unofficial guide to UniFi - Inform](https://jrjparks.github.io/unofficial-unifi-guide/protocols/inform.html),
  [`amd989/unifi-gateway`](https://github.com/amd989/unifi-gateway),
  [`konstruktor1/unifi-stubd`](https://github.com/konstruktor1/unifi-stubd)
  (protocol notes only, no code reused),
  [`ArmedGuy/unifiction`](https://github.com/ArmedGuy/unifiction).

## License

MIT, see [LICENSE](LICENSE).
