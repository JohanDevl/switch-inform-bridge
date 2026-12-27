<div align="center">

# switch-inform-bridge

**Show a non-UniFi managed switch in UniFi Network: no flashing, no firmware change, read-only by default.**

**[switch-inform-bridge.johandev.com](https://switch-inform-bridge.johandev.com)**

[![CI](https://github.com/JohanDevl/switch-inform-bridge/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/JohanDevl/switch-inform-bridge/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/JohanDevl/switch-inform-bridge?sort=semver)](https://github.com/JohanDevl/switch-inform-bridge/releases/latest)
[![Image](https://img.shields.io/badge/ghcr.io-switch--inform--bridge-2496ED?logo=docker&logoColor=white)](https://github.com/JohanDevl/switch-inform-bridge/pkgs/container/switch-inform-bridge)
[![Website](https://img.shields.io/badge/website-switch--inform--bridge.johandev.com-10484A)](https://switch-inform-bridge.johandev.com)
[![License: MIT](https://img.shields.io/badge/license-MIT-green)](LICENSE)
[![MSRV](https://img.shields.io/badge/MSRV-1.88-orange?logo=rust)](Cargo.toml)
[![Switch access: read-only by default](https://img.shields.io/badge/switch%20access-read--only%20by%20default-success)](#safety-guarantees)

</div>

A small Rust daemon speaks the UniFi *inform* protocol **on behalf of** a
switch that is not a UniFi device, and feeds the controller with the switch's
real port state, read from the switch's own web interface. The switch appears
in UniFi Network next to your UniFi gear, with its ports, link speeds, traffic
and its place in the topology.

> **Not affiliated with Ubiquiti or Netgear.** "UniFi" and "NETGEAR" are
> trademarks of their owners and are used only to describe compatibility.

## Contents

- [Why an inform proxy](#why-an-inform-proxy)
- [How it works](#how-it-works)
- [Screenshots](#screenshots)
- [Supported hardware](#supported-hardware)
- [Quick start](#quick-start)
- [Configuration](#configuration)
- [Port control (opt-in)](#port-control-opt-in)
- [Safety guarantees](#safety-guarantees)
- [Known limitations](#known-limitations)
- [Troubleshooting and FAQ](#troubleshooting-and-faq)
- [Adding a driver](#adding-a-driver)
- [Development](#development)
- [Versioning and releases](#versioning-and-releases)
- [Articles](#articles)
- [Credits](#credits)
- [License](#license)

## Why an inform proxy

UniFi Network only manages devices that talk *inform* to it. Consumer and
"smart" switches (NETGEAR Plus and others) do not, and they cannot be flashed
with UniFi firmware. Rather than touching the switch, the bridge:

* **impersonates** a UniFi switch towards the controller (adoption, device
  key, periodic informs), with a UniFi model chosen from the real port layout;
* **reads** the switch through the same web UI you would use, at most once a
  minute, with a strict allow-list of pages;
* **does not write** to the switch by default. Configuration pushed by the
  controller (port profiles, VLANs, PoE, firmware upgrades, reboots) is
  received, logged and acknowledged so the device stays adopted, but it is
  **not applied**. The one exception is opt-in: with
  [port control](#port-control-opt-in), the controller can **enable and
  disable** the ports you list, and nothing else.

Nothing is installed on the switch. Without port control nothing changes on it
either: removing the bridge leaves the switch exactly as it was.

## How it works

```mermaid
flowchart LR
    SW["NETGEAR switch<br/>web UI (HTTP)"]
    subgraph BR["switch-inform-bridge"]
        direction LR
        DRV["driver<br/>backend-netgear-plus"]
        POLL["poller + cache<br/>last snapshot"]
        AG["inform agent<br/>crates/core"]
        ST[("state_file<br/>device key, 0600")]
    end
    UC["UniFi Network<br/>controller"]

    SW -- "HTML pages: 1 session<br/>at most once a minute" --> DRV
    DRV -- "snapshot" --> POLL
    POLL -- "last snapshot (an inform<br/>never triggers a read)" --> AG
    AG <--> ST
    AG -- "inform every ~10 s<br/>(AES-CBC / AES-GCM)" --> UC
    UC -. "replies: logged,<br/>not applied to the switch" .-> AG
```

Two independent loops share the cache: the poller reads the switch, the
agent informs the controller. A controller reply does not reach the switch,
unless [port control](#port-control-opt-in) is enabled.

```mermaid
sequenceDiagram
    participant SW as NETGEAR switch
    participant P as Poller + cache
    participant A as Inform agent
    participant UC as UniFi controller

    loop every poll.interval_secs (min 60 s), back-off on failure
        P->>SW: GET / · POST login · GET 2 pages · GET logout
        SW-->>P: HTML pages
        Note over P: parse, store snapshot
    end
    loop every ~10 s (or the interval of the controller's noop, 5-300 s)
        alt no good read for stale_after_intervals
            Note over A: informs paused: device shows offline
        else cache fresh
            A->>P: last snapshot
            A->>UC: inform (status built from the cache)
            UC-->>A: noop, or setparam / upgrade / cmd...
            Note over A: setparam: keys and cfgversion kept,<br/>config logged, NOT applied.<br/>After a command: re-inform after 3 s
            Note over A,UC: inform failed: retry after 30 s
        end
    end
```

* **Inform side** (`crates/core`): TNBU framing, AES-128-CBC and AES-128-GCM,
  zlib (and snappy on decode). Before adoption the factory key is used; the
  controller's first `setparam` delivers the device key and usually switches to
  AES-GCM. The key is stored in a JSON state file created with mode `0600`.
  The bridge only ever posts to the configured inform URL: URLs suggested by
  the controller are ignored. It sends **no discovery broadcast**: you adopt it
  by pointing it at your controller.
* **Switch side** (`crates/backend-netgear-plus`): one session of five
  allow-listed requests, the login being `md5(merge(password, rand))`; the
  full sequence is in [Safety guarantees](#safety-guarantees).
* **Cache** (`crates/core/src/poller.rs`): a single task reads the switch
  (exponential back-off on failures, up to `poll.max_backoff_secs`, 15 min by
  default) and keeps the last snapshot. If no read has succeeded for
  `poll.stale_after_intervals` intervals (default 5, i.e. 5 minutes), the
  bridge **stops informing** until a read succeeds again: the controller shows
  the device offline rather than a frozen state (ports up, counters stuck).
* **Traffic**: the controller computes the rates it displays from the byte
  counters of consecutive informs. Since the switch is read once a minute and
  informs go out every ~10 s, the bridge reports byte counters that **ramp
  linearly over one read interval** between two real reads, so the controller
  shows a steady rate instead of zeros and spikes (see
  [Traffic counters](#traffic-counters)).

## Screenshots

Taken in a throwaway UniFi Network 10.6 controller, with the bridge in lab mode:
names and addresses are invented (see [docs/README.md](docs/README.md)).

![The port list of a GS810EMX in UniFi Network: ports 1 and 2 at 10 GbE, ports 3 and 4 at 1 GbE, port 6 at 100 Mb/s, the others without a link](docs/device-ports.png)

| Topology | Device |
|---|---|
| <img src="docs/topology.png" width="520" alt="The topology: a core switch, below it the GS810EMX, and below that three declared clients"> | <img src="docs/device.png" width="300" alt="The device panel: USW Pro 8 PoE, connected to port 5 of the core switch, with its ports, clients and address"> |

## Supported hardware

| Driver | Model | Ports | Status |
|---|---|---|---|
| `netgear-plus` (NETGEAR "Plus" EMx web UI) | **GS810EMX** (Nighthawk SX10), firmware 1.7.1.3 | 2 x 10G + 8 x 1G RJ45 | **tested**, in production |
| `netgear-plus` | GS110EMX | 8 x 1G + 2 x 10G RJ45 | untested |
| `netgear-plus` | XS512EM | 12 x 10G (2 combo SFP+) | untested (no 12-port UniFi model in the table: set `unifi_model` yourself) |

Untested models log a warning at start-up. Other switch families need a new
driver: see [Adding a driver](#adding-a-driver).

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

### Firmware version

The controller marks a device "upgradable" whenever the reported version
differs from the latest release it knows for the model, even a higher one. The
bridge reports `7.6.11.17272` by default (latest USW release known to
Network 10.6), configurable with `inform.firmware`. Upgrade commands, manual
or automatic, are logged and ignored; the device stays connected.

## Quick start

You need the switch's web UI password, its IP, your controller's inform URL
(`http://<controller>:8080/inform`), and a host on the same network (amd64 or
arm64: a NAS, a Raspberry Pi, a Mac with Docker...).

1. Put the web UI password in a file readable only by you:
   `printf '%s\n' 'your-password' > switch_password && chmod 600 switch_password`.
   With Docker on Linux, also give it to the container's user:
   `sudo chown 65532:65532 switch_password` (see **Password file** below).
   Do this first: if the file is missing, Docker creates a directory with
   that name.
2. Write `config.toml` from [`config.example.toml`](config.example.toml) (see
   [Configuration](#configuration)) and validate it with `check` (no network
   I/O).
3. Start the bridge with one of the three options below, then adopt the device
   (see [Adoption](#adoption)).

### Docker Compose (recommended)

Multi-arch image (`linux/amd64`, `linux/arm64`):
`ghcr.io/johandevl/switch-inform-bridge`.

```yaml
services:
  switch-inform-bridge:
    image: ghcr.io/johandevl/switch-inform-bridge:latest   # or pin a version, e.g. :0.2.1
    restart: unless-stopped
    stop_grace_period: 30s
    volumes:
      - ./config.toml:/config/config.toml:ro
      - ./switch_password:/run/secrets/switch_password:ro
      - switch-inform-bridge-data:/data
volumes:
  switch-inform-bridge-data:
```

```sh
docker compose run --rm switch-inform-bridge --config /config/config.toml check
docker compose up -d
docker compose logs -f switch-inform-bridge
```

Plain Docker:

```sh
docker run -d --name switch-inform-bridge --restart unless-stopped \
  --stop-timeout 30 \
  -v "$PWD/config.toml:/config/config.toml:ro" \
  -v "$PWD/switch_password:/run/secrets/switch_password:ro" \
  -v switch-inform-bridge-data:/data \
  ghcr.io/johandevl/switch-inform-bridge:latest
```

The image is distroless (`gcr.io/distroless/static-debian12:nonroot`, about
10 MB, under 4 MB to download, no shell) with a static binary, runs as a
non-root user (uid/gid **65532**) and needs no capability. It must reach the
switch (HTTP, port 80) and the controller (inform port, 8080 by default).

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
* **Password file.** The container runs as uid 65532. On a Linux host, a
  `switch_password` with mode `0600` that belongs to you cannot be read by the
  bridge, which exits with `Permission denied`: run
  `sudo chown 65532:65532 switch_password` (changing the password later then
  needs `sudo` too). `check` does not open this file, so it does not report
  the problem. `config.toml` holds no secret and only has to be readable by
  that user (mode `0644`).
* **Stop timeout (30 s).** On `SIGTERM` the bridge lets a switch session in
  progress finish and log out. The worst case (read hitting its 8 s deadline,
  then the logout and its timeout) is about 17 s, 21 s for a port control
  session (12 s deadline), more than Docker's default
  10 s before `SIGKILL`: set `--stop-timeout 30` / `stop_grace_period: 30s`,
  otherwise a stop during a read can leave the switch's web session open
  until it times out on the switch.

### Release binary

Each [release](https://github.com/JohanDevl/switch-inform-bridge/releases)
ships static Linux binaries (musl, no runtime dependency) for `x86_64` and
`aarch64`, with their SHA-256:

```sh
v=0.2.1; t=x86_64-unknown-linux-musl          # or aarch64-unknown-linux-musl
base=https://github.com/JohanDevl/switch-inform-bridge/releases/download/v$v
curl -fLO "$base/switch-inform-bridge-v$v-$t.tar.gz"
curl -fLO "$base/switch-inform-bridge-v$v-$t.tar.gz.sha256"
sha256sum -c "switch-inform-bridge-v$v-$t.tar.gz.sha256"
tar -xzf "switch-inform-bridge-v$v-$t.tar.gz"
./switch-inform-bridge-v$v-$t/switch-inform-bridge --config config.toml check
```

Run it under a service manager (systemd, launchd...) with a stop timeout of
at least 30 s, as a dedicated user that owns the `state_file` directory.

### From source

Rust **1.88** or newer:

```sh
git clone https://github.com/JohanDevl/switch-inform-bridge.git
cd switch-inform-bridge
cargo build --release --locked
./target/release/switch-inform-bridge --config config.toml check
```

Or build the image yourself, for both architectures on any host: the
Dockerfile cross-compiles, no emulation is needed.

```sh
docker buildx build --platform linux/amd64,linux/arm64 -t switch-inform-bridge .
```

### Commands

```sh
switch-inform-bridge --config config.toml check      # validate, print model mapping, no I/O
switch-inform-bridge --config config.toml read-once  # one read of the switch, JSON to stdout (no secrets)
switch-inform-bridge --config config.toml run        # the daemon (default)
```

`--config` defaults to `/config/config.toml`. Log level: `RUST_LOG`
(default `info`).

### Adoption

1. Start the bridge. It informs the controller with the factory key; the
   device appears as **pending adoption** (`USW Pro 8 PoE` for a GS810EMX), here
   on the last line:

   ![A list of devices in UniFi Network: two are online, and a USW Pro 8 PoE says Click to Adopt](docs/adoption.png)

2. Click **Adopt** in the controller. The controller answers with the device
   key; the bridge stores it in `state_file` and switches to AES-GCM.
3. The device becomes **Online** with its ports, speeds and counters.

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Startup
    Startup --> Refused : state_file adopted under another MAC
    Refused --> [*] : exits with an error
    Startup --> Pending : no state_file, or not adopted
    Startup --> Adopted : state_file adopted for inform.mac
    Pending --> Pending : inform with the factory key (AES-CBC)
    Pending --> Adopted : Adopt, then setparam delivering the device key
    Adopted --> Adopted : noop, or setparam (logged, see Port control)
    Adopted --> Pending : setdefault (device forgotten)

    Pending : Pending adoption
    Pending : factory key, AES-CBC
    Adopted : Online
    Adopted : device key in state_file, usually AES-GCM
    Refused : Refuses to start
    Refused : see Which MAC
```

The key, the cipher (`use_aes_gcm`) and the MAC they were issued for are saved
to `state_file` as soon as they arrive, so a restart goes straight back to
**Online**. After any command (`setparam`, `upgrade`, `cmd`...) the bridge
informs again after 3 s instead of waiting for the next interval (at most 3
times in a row, then the normal interval applies). After a failed inform it
waits 30 s before trying again.

Stopping the bridge (SIGTERM, or Ctrl-C during `read-once`) lets any switch
session in progress finish and log out before exiting.

### Rolling back

1. In the controller: device -> settings -> **Remove (Forget)**.
2. Stop and remove the container (`docker compose down`).
3. Delete the state volume (`docker volume rm <project>_switch-inform-bridge-data`).

Without port control, nothing has to be undone on the switch: the bridge never
changes its configuration. With it, enable the ports you disabled first (in the
controller, or later in the switch's web UI: *Port Status*, speed `Auto`).

## Configuration

A TOML file; unknown keys are rejected. All addresses below and in
[`config.example.toml`](config.example.toml) are **documentation values**
(RFC 5737 IPs, RFC 7042 `00:00:5e:00:53:xx` MACs, locally administered `02:…`
MACs): replace them with yours.

```toml
[switch]
driver = "netgear-plus"
model = "GS810EMX"
host = "192.0.2.10"                              # switch web UI address
password_file = "/run/secrets/switch_password"   # or env SIB_SWITCH_PASSWORD

[poll]
interval_secs = 60                     # minimum 60
max_backoff_secs = 900
stale_after_intervals = 5              # no good read for 5 intervals: stop informing

[inform]
url = "http://192.0.2.1:8080/inform"   # controller inform URL
mac = "00:00:5e:00:53:01"              # the switch's own MAC (see "Which MAC")
ip = "192.0.2.10"                      # IP shown in the controller
hostname = "gs810emx"
unifi_model = "auto"                   # or e.g. "USLP8P"
uplink_port = 1                        # switch port cabled to the gateway / upstream switch (required with [control])
state_file = "/data/state.json"

[inform.uplink_neighbor]               # optional, recommended (see "Topology")
chassis_mac = "00:00:5e:00:53:fe"      # MAC of the upstream device, as shown in the controller
port = 5                               # its port the switch is plugged into
port_mac = "00:00:5e:00:53:05"         # optional: MAC of that port (LLDP port ID)

[[inform.static_clients]]              # optional, repeatable (see "Clients behind the switch")
mac = "00:00:5e:00:53:21"
port = 3
name = "nas"

[control]                              # optional, OFF by default (see "Port control")
enabled = true
allowed_ports = [7, 8]                 # never the uplink, never the bridge host's port
```

### Reference

| Key | Default | Description |
|---|---|---|
| `switch.driver` | required | `netgear-plus` (the only driver today). |
| `switch.model` | required | `GS810EMX`, `GS110EMX` or `XS512EM` (case-insensitive). |
| `switch.host` | required | IP or host name of the web UI (plain HTTP). Not needed in lab mode. |
| `switch.password_file` | none | File whose first line is the web UI password. If absent, the `SIB_SWITCH_PASSWORD` environment variable is used. Never on the command line, never logged, zeroed on drop. |
| `switch.fixtures_dir` | none | Lab mode: serve captured pages from this directory, contact no switch. |
| `poll.interval_secs` | `60` | Seconds between two reads of the switch. Minimum 60. |
| `poll.max_backoff_secs` | `900` | Ceiling of the exponential back-off after failed reads. |
| `poll.stale_after_intervals` | `5` | Intervals without a successful read before informs pause (the device shows offline). Minimum 2. |
| `inform.url` | required | Controller inform URL (`http(s)://…/inform`). A host name is resolved (the controller rejects informs whose `inform_ip` is not an IP address). |
| `inform.mac` | required | MAC presented to the controller. See [Which MAC](#which-mac). |
| `inform.ip` | required | IP shown in the controller (usually the switch's). |
| `inform.hostname` | `switch-inform-bridge` | Name shown in the controller. |
| `inform.unifi_model` | `auto` | UniFi model code to impersonate, or `auto` (from the port layout). |
| `inform.firmware` | `7.6.11.17272` | Firmware version reported to the controller. |
| `inform.uplink_port` | `1` | Switch port (1-based) cabled to the gateway or upstream switch. **Required** when `control.enabled = true`: the bridge refuses to start rather than guess the port it must never disable. |
| `inform.state_file` | required | Adoption state (device key), created with mode `0600`. |
| `inform.uplink_neighbor.chassis_mac` | required in the table | MAC of the upstream device, as the controller shows it. Unicast, not `inform.mac`. |
| `inform.uplink_neighbor.port` | required in the table | Port (1-based) of the upstream device the switch is plugged into. |
| `inform.uplink_neighbor.port_mac` | none | MAC of that upstream port (a UniFi gateway lists it in its `port_table[].mac`), sent as the LLDP port ID. |
| `inform.uplink_neighbor.port_id` | `Port <port>` | Free-form LLDP port ID instead of `port_mac` (mutually exclusive). |
| `inform.static_clients[].mac` | required in an entry | MAC of a client plugged into the switch. Unicast, declared once, neither `inform.mac` nor the uplink neighbour. |
| `inform.static_clients[].port` | required in an entry | Switch port (1-based) it is plugged into; must exist, never `uplink_port`. |
| `inform.static_clients[].name` | none | Free text for you; never sent to the controller. |
| `control.enabled` | `false` | Let the controller enable and disable the ports of `allowed_ports`. GS810EMX only. See [Port control](#port-control-opt-in). |
| `control.allowed_ports` | `[]` | Explicit list of ports (1-based). The bridge refuses to start if it contains `uplink_port` (even with `enabled = false`), a port the switch does not have, or a duplicate. |

### Which MAC

```mermaid
flowchart TD
    Q{"Is inform.ip the<br/>switch's own IP?"}
    M{"inform.mac"}
    OK["one device: no IP conflict,<br/>gateway port found from that MAC"]
    CONFLICT["IP conflict between the device<br/>and the switch seen as a client"]
    LAA["a locally administered MAC<br/>e.g. 02:00:00:00:00:01"]
    SAFE["cannot collide with a real device"]

    Q -- "yes (usual case)" --> M
    M -- "the switch's own MAC<br/>(label or web UI)" --> OK
    M -. "any other MAC" .-> CONFLICT
    Q -- "no, or a lab" --> LAA --> SAFE
```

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
a UniFi switch does. With the [example configuration](#configuration):

```mermaid
flowchart LR
    subgraph GW["Gateway = uplink_neighbor<br/>chassis_mac 00:00:5e:00:53:fe"]
        G5["port 5<br/>port_mac 00:00:5e:00:53:05"]
    end
    subgraph SW["NETGEAR switch = inform.mac"]
        S1["port 1<br/>uplink_port"]
        S3["port 3"]
    end
    NAS["nas 00:00:5e:00:53:21<br/>static_clients"]

    G5 === |"port 1 reports: lldp_table,<br/>last_uplink, mac_table entry<br/>for chassis_mac"| S1
    S3 === |"port 3 reports: mac_table<br/>entry for the client"| NAS
```

The controller then draws gateway (port 5) -> switch -> `nas`. Each port
reports its entries only while it has link. What the bridge sends on the
uplink port:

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
finding the upstream device in the uplink port's `mac_table`, then this switch
in the upstream device's `downlink_table`, the port where it sees the switch's
MAC. That is why the bridge reports `chassis_mac` on the uplink port, and why
[Which MAC](#which-mac) recommends the switch's real MAC: the gateway sees that
one on its port. In a 10.6 lab, a child bridge reported by its parent on
port 3 gets `uplink_remote_port: 3` and `uplinkPortNumber: 3`; without either
half, the port stays unknown (`uplinkPortNumber: 0`). `port_mac` (the upstream
port's MAC, e.g. the gateway's `port_table[].mac` for that port) makes the
LLDP row look like a UniFi device's; `port` stays the port number reported in
`last_uplink`.

Without a neighbour, the controller only learns the uplink from the gateway's
own forwarding table. The switch itself sends very little traffic (the
bridge, not the switch, talks to the controller), so its MAC can age out of
the gateway's table: the link then **comes and goes**, and the device reports
no `uplink_mac` of its own. Configure the neighbour even when `inform.mac` is
the switch's real MAC; `chassis_mac` is the MAC the controller shows for the
gateway (or upstream switch).

The neighbour is **declared, not read**: if the switch's cable moves to
another port of the gateway (or to another upstream device), the topology
stays wrong until you update `[inform.uplink_neighbor]` and restart the
bridge.

### Clients behind the switch (`static_clients`)

The GS810EMX/EMx web UI has **no MAC address table** (see
[Known limitations](#known-limitations)): the bridge cannot learn which device
is plugged into which port, so by default the controller shows the clients
behind the switch directly under the gateway port the switch is plugged into.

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

### Traffic counters

The controller computes the rates it displays (`rx_bytes-r`, `tx_bytes-r` of
each port and of the uplink) **itself, from the byte counters of consecutive
informs**; the `*-r` values the bridge sends are overwritten. The switch is
read once a minute while informs go out every ~10 s, so raw counters would
show 0 most of the time and a spike when they move (seen in a Network 10.6
lab: 0, 0, 0, then 3x the real rate). The bridge therefore reports byte
counters that **ramp linearly over one read interval** from the previous
read's values to the last read's values: their slope is the rate measured
between two real reads, and they never exceed a value actually read (they lag
one interval behind the switch). For example, with the default 60 s interval:

```mermaid
sequenceDiagram
    participant SW as Switch (rx bytes of a port)
    participant B as Bridge
    participant UC as Controller

    SW->>B: read n-1: 1000 MB
    SW->>B: read n, 60 s later: 1600 MB
    loop informs every 10 s until read n+1
        B->>UC: 1000, 1100, 1200 ... 1600 MB
    end
    Note over UC: steady 10 MB/s instead of<br/>0, 0, 0 ... then a spike
    SW->>B: read n+1: ramps from 1600 MB to the new value
```

Each direction (rx, tx) of each port is handled on its own at every read:

```mermaid
flowchart TD
    R["new read of one counter"] --> B{"lower than at<br/>the previous read?"}
    B -- "yes (reboot,<br/>counters cleared)" --> B2{"still above the<br/>last reported value?"}
    B2 -- no --> RESET["report it as read:<br/>the controller sees the reset"]
    B2 -- yes --> HOLD
    B -- no --> C{"growth beyond<br/>the link capacity?"}
    C -- "yes (rebooted, already<br/>past its old value)" --> HOLD["hold the last reported value<br/>for this interval"]
    C -- no --> RAMP["ramp to it over<br/>one read interval"]
```

* **Hold**: the interval has no usable delta. The reported counter then stays
  below the switch's own counter by that amount and ramps again with the real
  slope from the next read, so the controller never computes a spike (and,
  after a reset that is still above what was reported, there is no decrease to
  show).
* The other direction of the same port keeps ramping normally.

The bridge also sends `rx_bytes-r`/`tx_bytes-r`/`bytes-r` on every port row,
and the uplink rate where Network 10.5+ reads it: `rx_rate`/`tx_rate` (bit/s)
on the uplink port row and in the `if_table` row named by `uplink`, plus the
device-level `bytes`, `rx_bytes`, `tx_bytes`, `*-r`, `rx_rate`, `tx_rate`
(seen from the clients: what the uplink receives is the device's download).
Rates appear two poll intervals after the start (the first interval has no
previous read), then change once per read.

## Port control (opt-in)

With `[control]`, disabling or enabling a port in UniFi Network (device ->
Ports -> the port -> *Disabled* / *Active*) does it on the switch. **Only this
setting, only for the ports you list.** VLANs, speed, port names, flow control
and PoE are still not applied.

```toml
[control]
enabled = true
allowed_ports = [7, 8]
```

> **Status: tested on a real GS810EMX** (firmware 1.7.1.3, UniFi Network
> 11.2.51): three ports with nothing plugged in, two of them with a label, were
> each disabled, then enabled again, through UniFi. The labels were kept, no
> other port changed and the switch stayed reachable throughout.
> Other firmwares have not been tried, and the other models are not supported.
> The form itself was first documented on a GS110EMX by
> [`python-netgear-switch-library`](https://github.com/mithro/python-netgear-switch-library).
> Every write is still checked by reading the page back. Try it first on a port
> with nothing plugged in.

### Before you enable it

* **Never list the port of the host the bridge runs on**, nor any port on the
  path between the bridge, the switch and the controller (a downstream switch,
  a NAS that hosts the controller...). Once it is disabled, the bridge can no
  longer reach the switch or the controller, so the port **cannot be enabled
  again from UniFi**: you would need the switch's web UI from another port, or
  a factory reset. The bridge cannot detect this for you; it only knows, and
  refuses, `inform.uplink_port`, which must be set explicitly.
* Start the bridge and read its log: after the first read, each allowed port is
  reported as `this port can be controlled`, or `CANNOT be controlled` with the
  reason. This check writes nothing. The first message gives the `label` read
  for the port: **compare it with the switch's web UI** before you use the port
  in UniFi. If the switch shows a label and the log does not, take the port out
  of the list and open an issue, since a write would erase that label.
* **Bridge already adopted?** Change any setting of the device in UniFi once
  (rename a port, for example) after enabling port control. The first
  configuration the bridge receives only serves as its baseline: without this,
  your first click on a port would be that one, and would not be applied. The
  log says `port control has no baseline yet` until then.
* **Never restore an old `state_file` (`state.json`) while `[control]` is
  enabled.** It holds the last wish per port. With an older one, a setting that
  has been in UniFi for a while looks like a new change: a port UniFi has as
  disabled but the switch has enabled would be **disabled at start-up, without
  any click**. If you must restore the file, stop the bridge and remove
  `port_desired` from it first; the next configuration is then only a baseline.
  For the same reason, after `port orders dropped: the state file cannot be
  written`, the dropped change may be applied at the next restart: put the port
  back in UniFi first if you no longer want it.

### What triggers a write

UniFi Network has no "disable port 7" message: it sends its **whole**
configuration again, at adoption and whenever any setting changes. In it, a
disabled port has one more line, `switch.port.7.status=disabled`; an enabled
port has none (observed with Network 10.6.109 and 11.2.51). The bridge
therefore acts on **changes** only:

```mermaid
flowchart TD
    M["configuration received (setparam)"] --> K{"port described<br/>and readable?"}
    K -- no --> N["keep the last known wish"]
    K -- yes --> F{"first one since<br/>the adoption?"}
    F -- yes --> B["baseline: record it,<br/>write nothing"]
    F -- no --> C{"differs from the<br/>last wish recorded?"}
    C -- no --> Z["nothing to do"]
    C -- yes --> A{"port in<br/>allowed_ports?"}
    A -- no --> R["refused, logged"]
    A -- yes --> S["wait 5 s: last state wins"]
    S --> D{"differs from the<br/>state read on the switch?"}
    D -- no --> Z
    D -- yes --> W["one write session"]
```

* The last wish per port is kept in `state_file`. Adopting, forgetting and
  adopting again, restarting the bridge or changing another setting writes
  nothing. A change made in UniFi while the bridge was stopped is applied when
  it comes back.
* A missing or unreadable line never means "disabled".
* If UniFi and the switch disagree (a port disabled in the switch's web UI, a
  different baseline), the bridge logs it once and **corrects nothing**.

### One write session

```mermaid
sequenceDiagram
    participant P as Poller
    participant D as Driver session
    participant SW as Switch web UI

    P->>D: set_port_enabled(7, off), never during a read
    D->>SW: GET / (model must be the configured one)
    D->>SW: POST /homepage.html (login)
    D->>SW: GET /iss/specific/port_settings.html
    Note over D: port already off: stop, log out.<br/>Forced speed, unknown value, label that cannot<br/>be read or echoed: refuse, log out
    D->>SW: POST /iss/specific/port_settings.html (once)
    SW-->>D: the port page, or SUCCESS (proves nothing)
    D->>SW: GET /iss/specific/port_settings.html (read-back)
    D->>SW: GET /iss/specific/logout.html
    D-->>P: confirmed, not applied, unexpected, or unknown
```

* **Only the read-back confirms.** The GS810EMX answers the form with its port
  page; the GS110EMX is documented to answer `SUCCESS`, even when it applies
  nothing. The bridge accepts both as normal replies and as proof of nothing.
  "Enabled" means back to `Auto`: a port that comes back with a forced speed is
  an error, not a success.
* **No loop.** A write that was not applied, or whose result is unknown (e.g. a
  timeout), is never sent again in the same session. The next regular read
  tells; if the port is still in the old state, the bridge tries **once** more,
  then logs an error and gives up. An order that cannot be carried out within
  10 minutes (switch unreachable) is abandoned rather than applied late.
* **Rate limit**: one port per session, at least 30 s between two write
  sessions and 10 s between a write and a read.
* **Nothing else changes.** The page's form always carries the port's flow
  control and label: both are echoed from the port's current row. A port with a
  forced speed (not `Auto`) is refused, since disabling it would lose that
  speed, and so is a port whose label the bridge is not sure to read whole
  (shown in a form field or next to the port number, for example), since
  writing could erase it.
* **Any other change locks port control** until the bridge is restarted: a
  setting of another port, a label, a flow control, or the port itself in a
  state that is neither the old nor the requested one. If the read-back fails,
  the comparison is made on the next page read, before any other write. A
  setting changed by hand in the switch's web UI in between locks it too. The
  log says `LOCKED` and lists the changes.
* **UniFi shows the switch's real state**, never the requested one: if a write
  fails, the port goes on being shown as it is.
* **Allow about half a minute** between the change in UniFi and the new state
  shown there: 21 to 27 s in the test above, longer when several changes follow
  each other (30 s at least between two write sessions). The bridge informs the
  controller as soon as a write session ends, successful or not (one inform per
  session, at least 3 s after the previous one), instead of waiting for the
  interval the controller asked for.

### Turning it off

Set `enabled = false` (or remove the section) and restart the bridge: it is
read-only again. Going back to a 0.1 image also works with the same
`state_file`, once the `[control]` section is removed (0.1 rejects unknown
sections). Neither changes the ports: enable the ones you disabled first.

## Safety guarantees

The switch is a production device with a fragile web UI: consumer "Plus"
switches accept a single web session, and some firmwares freeze or reboot on
unexpected requests (for example replaying an expired session token). The
bridge is built around this. One read is exactly this session:

```mermaid
sequenceDiagram
    participant P as Poller
    participant D as Driver session
    participant SW as Switch web UI

    P->>D: read() (one session at a time)
    D->>SW: GET / (login page: rand, model)
    Note over D: model on the page is not switch.model:<br/>stop here, no login
    D->>SW: POST /homepage.html (login, the only POST)
    SW-->>D: session token, kept in memory only
    D->>SW: GET /iss/specific/port_settings.html
    D->>SW: GET /iss/specific/interface_stats.html
    D->>SW: GET /iss/specific/logout.html
    Note over D,SW: once logged in, the logout is sent on every path:<br/>success, error, timeout, panic, cancelled read<br/>(unless the switch already closed the session)
    D-->>P: snapshot or error
```

* **One POST per read, the login.** A second POST is refused.
* **Allow-list of these five requests**: every other method or path is
  refused by a guard before reaching the network.
* **No write unless you enable [port control](#port-control-opt-in).** Then,
  and only in a session opened for one given port and state, one more request
  is allowed, once: the port form. A second guard checks its content field by
  field (the port, the state, and no other field or value) before it is sent.
  Without `[control]`, the bridge sends exactly the requests above. Other
  controller configuration, upgrades and reboots are always logged and ignored.
* **Logout on every path**: after success, errors, timeouts and panics; a
  cancelled read spawns its logout from `Drop`, and `SIGTERM` waits for the
  session to finish. The session token is never reused after the logout. **One
  exception**: if the switch answers a request with its login page, it has
  already closed the session. No logout is sent then, since it would replay a
  dead token.
* **Hard deadline per session**: 8 s for a read, 12 s for a write session (it
  sends one request more). After it, only the logout may be sent. The port form
  is not sent either if there is not enough time left to read the result back.
* **At most one read per minute** (`poll.interval_secs` cannot go below 60),
  with exponential back-off on failures, one session at a time, write sessions
  included. Informs to the controller are served from a cache and never
  trigger a read.
* **Secrets**: the password comes from a file or an environment variable,
  never the command line; it is never logged and is zeroed on drop. The
  device key lives only in the `0600` state file.
* The bridge only talks to the configured inform URL (URLs suggested by the
  controller are ignored) and sends no discovery broadcast.

Do not loosen these limits. While the bridge reads the switch (about 4.3 s
per read on a GS810EMX, logout included), you cannot log in to its web UI,
and if you are logged in, the bridge's read fails (it backs off and retries
later). Do not run two tools that read the same switch.

## Known limitations

* **Almost read-only**: VLANs, speeds, names and PoE set in the controller are
  not applied (they are logged). Enabling and disabling a port is, if you
  [opt in](#port-control-opt-in). The controller may show settings that do not
  exist on the switch.
* **Port control is for the GS810EMX only**, and was tested on one firmware
  (1.7.1.3) and three unused ports. Without it, the administrative state of the
  ports is not reported: a port disabled in the switch's web UI is shown as
  enabled and down.
* **No MAC address table on the EMx.** The GS810EMX/EMx web UI has no MAC
  address table page: none in the NETGEAR user manuals (GS810EMX, GS110EMX),
  none in `py-netgear-plus`'s EMx pages, and the HOME page's "switch
  connections" is only a count. So nothing is read into `mac_table`, and the
  controller shows the clients behind the switch **directly under the gateway
  port** the switch is plugged into. The payload carries a per-port
  `mac_table` for drivers that can read a forwarding table. Optional
  workaround: declare stable wired clients in
  [`static_clients`](#clients-behind-the-switch-static_clients); that list is
  declarative, never verified, and goes stale when a cable moves.
* **Static uplink neighbour**: no LLDP read from the switch; the neighbour is
  configured (see [Topology](#topology)) and goes stale if the cable moves.
* **Uplink rate computed by the gateway**: on a site with a UniFi OS gateway
  (which processes the traffic statistics), the controller does not take the
  device's uplink byte counters from the inform; the uplink rate it shows is
  the gateway's. Per-port rates always come from the bridge's counters.
* Only link, speed, duplex, bytes in/out and CRC errors are read: no packet
  counters, no PoE, no VLANs.
* Uptime shown is the bridge's uptime, not the switch's (not exposed by the
  allow-listed pages). A switch reboot is visible as counters going back down.
* The switch name, firmware version and serial are not read; the controller
  shows the configured hostname and the impersonated model.
* Port layout cosmetics: see [Impersonated UniFi model](#impersonated-unifi-model).
* The bridge is not a UniFi device: SSH, "locate", speed tests, reboot and
  firmware upgrade from the controller do nothing.

## Troubleshooting and FAQ

**The device never shows up as pending adoption.**
Check `inform.url` (it must be reachable from the bridge's host, port 8080 by
default) and the logs (`docker compose logs switch-inform-bridge`). The bridge
sends no discovery broadcast, so the controller only learns about it through
informs. Run `check` to validate the configuration without any I/O.

**Reads fail with a login error or time out.**
Someone (or something) is probably logged in to the switch's web UI: the
switch accepts a single session. Log out, and make sure no other tool reads
the same switch. The bridge backs off (up to `poll.max_backoff_secs`) and
retries. `read-once` performs a single read and prints it as JSON (no
secrets), which checks the credentials.

**The device goes offline in the controller.**
No read succeeded for `poll.stale_after_intervals` intervals: the bridge
pauses its informs on purpose rather than reporting a frozen state. See the
previous question.

**The bridge refuses to start: `/data` is not writable.**
A bind-mounted directory must belong to uid/gid 65532:
`sudo chown 65532:65532 <dir>`. A named volume needs nothing.

**The bridge refuses to start: the state file was issued for another MAC.**
`inform.mac` changed after adoption. Follow the four steps in
[Which MAC](#which-mac).

**The controller reports an IP conflict.**
`inform.ip` is the switch's IP but `inform.mac` is not the switch's MAC. Use
the switch's own MAC ([Which MAC](#which-mac)).

**The controller says an update is available.**
It does whenever `inform.firmware` differs from the latest version it knows
for the model. Upgrades are ignored; set `inform.firmware` to that version to
hide the badge.

**The link to the gateway comes and goes, or the gateway port is unknown.**
Configure `[inform.uplink_neighbor]` with the gateway's MAC and port, and
`port_mac` (see [Topology](#topology)).

**Rates show 0 right after start.**
Rates need two successful reads: they appear about two poll intervals after
the start.

**Can it disable a port? Change VLANs?**
A port, yes, if you enable [port control](#port-control-opt-in) for it. VLANs,
speeds and names, no.

**I disabled a port in UniFi and nothing happens.**
Look at the log. `order REFUSED: this port is not in control.allowed_ports`:
the port is not listed. `CANNOT be controlled`: the reason follows. `order
FAILED`: the switch accepted the request but did not apply it, or applied
something else; please open an issue. `port control is LOCKED`: a write changed
something it should not have; check the listed ports in the switch's web UI,
then restart the bridge. With no `order received` line at all, check that the log says `PORT
CONTROL ENABLED` at start-up; if it also said `port control has no baseline
yet`, your click was the baseline: put the port back to the state it has on the
switch, then toggle it again.

**UniFi and the switch disagree about a port.**
The bridge never corrects a difference by itself (the log says `the
controller's setting differs from the switch`). Toggle the port in UniFi to the
state it already has on the switch (nothing is written), then to the one you
want.

**Can I try it without a switch?**
Yes: `switch.fixtures_dir` runs the full stack against captured, anonymised
pages (`crates/backend-netgear-plus/fixtures/gs810emx`), e.g. against a
throwaway controller.

## Adding a driver

A driver is the only part that talks to the switch; everything else in the
core is shared:

```mermaid
flowchart LR
    CFG["config.toml<br/>switch.driver"] --> REG["crates/bridge/src/drivers.rs<br/>one arm per driver"]
    REG -- "builds" --> BE["your crate:<br/>impl SwitchBackend"]
    BE -- "hardware()" --> MOD["models::select<br/>UniFi model, if unifi_model = auto"]
    POLL["poller + cache"] -- "read(), at most<br/>once a minute" --> BE
    BE -. "SwitchSnapshot" .-> POLL
    POLL --> AG["inform agent"]
    MOD --> AG
```

1. Create a crate (e.g. `crates/backend-<family>`) depending on
   `switch-inform-core`, and implement `switch_inform_core::SwitchBackend`:
   * `hardware()` declares the ports (index, RJ45 or cage, max speed) and PoE;
     the UniFi model is derived from it;
   * `read()` performs one complete, bounded session and returns a
     `SwitchSnapshot`. It must guarantee a single session at a time and close
     it on every path;
   * leave the write methods (`set_port_enabled`, `set_port_vlans`) and
     `write_capabilities()` at their defaults (unsupported) until the write
     path has its own design and review. `set_port_enabled` makes one complete
     session with at most one write, and reports what the read-back shows.
2. Add one arm in `crates/bridge/src/drivers.rs`.
3. Ship anonymised fixtures and parser tests; mark the model untested until it
   has run against real hardware.

A new model of the EMx family only needs a new `EmxModel` variant with its port
layout in `crates/backend-netgear-plus/src/lib.rs`.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

`switch.fixtures_dir` runs the full stack against the anonymised pages in
`crates/backend-netgear-plus/fixtures/gs810emx` without any switch. Inform
codec vectors and their independent generators are in `tests/vectors/`.

Port control needs a switch that can change: `cargo run -p
switch-inform-netgear-plus --example fake_switch -- 127.0.0.1:8081` starts the
fake one used by the tests (password `fixture`). With
`switch.host = "127.0.0.1:8081"` and a throwaway controller, the whole chain
can be tried without any hardware.
See [CONTRIBUTING.md](CONTRIBUTING.md) for the branch flow.

## Versioning and releases

The project follows [Semantic Versioning](https://semver.org/). The single
source of the version is `[workspace.package] version` in `Cargo.toml`; the
changes are listed in [CHANGELOG.md](CHANGELOG.md). While the version is
`0.y.z`, a minor bump may change the configuration format.

```mermaid
flowchart LR
    F["feat/… or fix/…"]
    D["develop"]
    M["main"]
    PD["images :develop<br/>and :sha-&lt;short&gt;"]
    REL["tag vX.Y.Z + GitHub Release<br/>(notes, binaries, SHA-256)"]
    IMG["images :X.Y.Z, :main,<br/>:X.Y and :latest (stable only)"]
    NONE["nothing published"]

    F -- "PR, green CI<br/>(image built, not pushed)" --> D
    D -- "push" --> PD
    D -- "release PR: version bump,<br/>dated CHANGELOG section" --> M
    M -- "push, version not tagged yet" --> REL
    M -- "push, version not tagged yet" --> IMG
    M -. "push without a version bump" .-> NONE
```

* Work happens on `feat/…` or `fix/…` branches, merged into **`develop`**
  through pull requests with green CI.
* A release starts on `develop`, through a pull request: it bumps the version
  and dates its `CHANGELOG.md` section (`## [X.Y.Z] - YYYY-MM-DD`).
* **`main`** only moves through a release pull request `develop` -> `main`.
  CI rejects any other source, a version whose tag already exists, and an
  undated CHANGELOG section, including when an existing pull request is
  retargeted to `main`.
* The tag `vX.Y.Z` is annotated; the Release notes come from `CHANGELOG.md`
  and the static binaries are built for `x86_64` and `aarch64`.

Image tags on `ghcr.io/johandevl/switch-inform-bridge` (multi-arch
`linux/amd64` + `linux/arm64`):

| Tag | Moves | Built from |
|---|---|---|
| `X.Y.Z` (e.g. `0.2.1`) | never | a release |
| `X.Y` (e.g. `0.2`) | to the latest patch of that line | `main` |
| `latest` | to the latest release | `main` |
| `main` | with each release | `main` |
| `develop` | with each push to `develop` | `develop` (pre-release, for testing) |
| `sha-<short>` | never | a `develop` commit |

Pin a version (`:0.2.1` or `:0.2`) in production.

## Articles

Two articles on the author's blog tell how the bridge was made and tested:

* [Making a NETGEAR switch show up in UniFi Network, without flashing or replacing it](https://blog.johandev.com/en/posts/netgear-switch-in-unifi-network)
  ([en français](https://blog.johandev.com/posts/switch-netgear-dans-unifi)), written for version 0.1;
* [Disabling a NETGEAR switch port from UniFi, and checking that nothing else changed](https://blog.johandev.com/en/posts/disable-netgear-switch-port-from-unifi)
  ([en français](https://blog.johandev.com/posts/switch-netgear-couper-port-unifi)).

## Credits

* [`benklop/unifi-tlsg`](https://github.com/benklop/unifi-tlsg) (MIT): inform
  proxy for TP-Link switches; the inform codec, adoption flow and response
  handling were designed after it and rewritten in Rust.
* [`foxey/py-netgear-plus`](https://github.com/foxey/py-netgear-plus)
  (Apache-2.0): knowledge of the NETGEAR "Plus" EMx web UI (`EMxSeries` login,
  `merge_hash`, page layout); the fixtures follow its sample pages. No code is
  copied (the project ships no NOTICE file).
* [`mithro/python-netgear-switch-library`](https://github.com/mithro/python-netgear-switch-library)
  (Apache-2.0): documentation of the EMx port form, taken from a real GS110EMX
  (field names and values, the `PORT_NO` semicolon, the `SUCCESS` reply that
  proves nothing). No code is copied.
* Protocol documentation and prior art:
  [The unofficial guide to UniFi - Inform](https://jrjparks.github.io/unofficial-unifi-guide/protocols/inform.html),
  [`amd989/unifi-gateway`](https://github.com/amd989/unifi-gateway),
  [`konstruktor1/unifi-stubd`](https://github.com/konstruktor1/unifi-stubd)
  (protocol notes only, no code reused),
  [`ArmedGuy/unifiction`](https://github.com/ArmedGuy/unifiction).

This project is **not affiliated with, endorsed by or sponsored by Ubiquiti
Inc. or NETGEAR, Inc.** "UniFi" and "NETGEAR" are trademarks of their
respective owners, used only to describe compatibility.

## License

[MIT](LICENSE) © 2026 Johan Devlaminck. To report a vulnerability, see
[SECURITY.md](SECURITY.md).
