# Documentation assets

Screenshots and diagrams referenced from the main [README](../README.md).

Screenshots (from a lab controller, not from a real network):

| File | Shows |
|---|---|
| `device-ports.png` | The bridged switch in UniFi Network: port list, speeds, what is connected. |
| `topology.png` | The topology view: upstream switch -> switch -> declared clients. |
| `device.png` | The device panel: model, uplink port resolved, ports, clients, address. |
| `adoption.png` | The device pending adoption (`USW Pro 8 PoE`), next to two adopted ones. |

Taken in UniFi Network 10.6.111 with the bridge 0.2.0. The upstream switch is a
second bridge in lab mode. More ports are up than in the fixtures of the
repository, and the clients were named in the controller.

Rules for any image added here:

* Capture it from a **throwaway lab controller** running the bridge in lab
  mode (`switch.fixtures_dir`), never from a production network.
* **Documentation values only**: RFC 5737 IPs (`192.0.2.x`), RFC 7042 MACs
  (`00:00:5e:00:53:xx`) or locally administered MACs (`02:…`); generic host
  and site names. Check every visible field (MACs, IPs, serials, site name,
  account name, client names) before committing.
* PNG, cropped to the relevant part, under 300 KB.
