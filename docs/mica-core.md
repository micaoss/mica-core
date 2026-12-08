# mica-core

mica-core is the management plane of Mica OS: the software that owns a device's configuration,
turns it into running services, exposes it to operators, drives signed updates, and boots and
shuts the device down around a signed, read-only root. This document describes it as it is: the
packages and what they run, the daemons and their contracts with the rest of the system, and how
the repository is built, checked and released.

## 1. Where it sits

| Repository | Provides | Relationship |
| --- | --- | --- |
| `micaoss/mica-build-env` | The build images | Every build and gate here runs in them (`locks/mica-build-env.lock`) |
| `micaoss/mica-build-tools` | The lock, packing and release rules | Pinned by commit (`locks/mica-build-tools.pin`), run through `bin/mica-tools` |
| `micaoss/mica-system-base` | The floor root, both inits and the option packages (SSH, Wi-Fi, Bluetooth, time zones) | mica-core's packages run on it and drive its services by name (section 3.8) |
| `micaoss/mica-pkgs` | The feature packages: the MQTT broker and bridge, the SFTP server | micad renders the MQTT configuration and starts both MQTT services by name (`mica-pkgs:docs/mica-pkgs.md` section 3) |
| `micaoss/mica-podman` | The container engine and its supervisor, mica-containerd | micad's container reconciler starts mica-containerd and declares the containers to it |
| `micaoss/mica-build` | Boards, products and the signed images | Pins a mica-core release, installs its packages into each product's root, and signs its core components into core sets, one of which every image carries |
| `micaoss/mica-res` | The resource service behind `res.micaos.dev` | Serves the update root mica-deploy reads (6.2) |
| `micaoss/mica-fleet` | The fleet service | None yet: apid reports the fleet document (6.2), and nothing on the device is a client of it |
| `micaoss/mica` | The user documentation | Describes what an operator sees of micad, apid and the console |

## 2. Core components and packages

Two things ship as **core components**, not as Debian packages: they are composed over the root
at boot from the device's core set (6.2), so a mica-core release reaches devices without a new
root or a new deployment. Each is a squashfs of its `/usr` and `/etc`
with an appended dm-verity hash tree, and an unsigned `mica/core/v1` record naming it; both are
layers of the release's pool, pool items of the types `core.img` and `core.json` named by `item`
rows of `mica-core.lock` (`mica-build-tools:docs/spec/release-lock.md` 1.2.7). mica-build signs the
root hash with the product's key.

| Component | What it holds | systemd | OpenRC | Started |
| --- | --- | --- | --- | --- |
| `micad` | The management daemon and its D-Bus policy, and the API, `/usr/bin/mica-apid` (a link to `micad`, the same as `micad apid`), with the OpenAPI document; the operator's command `/usr/bin/mica` (a link, section 3.15); feature `micad` | `micad.service`, `apid.service` | `/etc/init.d/micad`, `/etc/init.d/apid` | micad at boot (the component links it); apid by micad (`access.web.mode`) |
| `mica-apid-ui` | The web console at `/usr/share/mica-apid/ui`; feature `ui`, at micad's exact version | -- | -- | Served by apid; optional |

The rest are Debian packages built into the root:

| Package | What it installs | systemd | OpenRC | Started |
| --- | --- | --- | --- | --- |
| `mica-deploy` | The deployment client | -- | -- | By micad and the boot health gate |
| `mica-lifecycle` | `mica-runkit`, static, which the assembly packs into the signed kernel | -- | -- | PID 1 of the initramfs and the exit ramdisk |

**Each component and package carries the start-up files of its own services, for both inits, and
none of another's.** micad enables itself: a `multi-user.target.wants` link and an
`/etc/runlevels/default` link, in the micad component (mica-openrc keeps runlevel links it
finds). apid and the MQTT daemons of mica-pkgs are enabled on neither init; micad starts them
after writing their configuration, apid unless `access.web.mode` is `off`.

On OpenRC the scripts run under `supervise-daemon` with their output in syslog, and
`/etc/init.d/micad` reports micad started only once it serves `/com/mica/micad` on the system
bus (waiting up to `micad_ready_timeout`, 90 s), which is what its `READY=1` does under systemd
(`Type=notify`), and
`/etc/init.d/apid` only once `mica-apid --healthcheck` answers (up to `apid_ready_timeout`, 90 s),
so an apid reported started already answers, its first TLS identity made.

## 3. micad

`crates/micad`, root, no network listener. It loads and persists the settings, runs the
reconcilers that turn them into system configuration, keeps the live-state tree and the
read-only observers, provisions the device, executes power, reset and recovery, drives updates
through `mica-deploy`, and keeps a registry of the other `com.mica.*` services on the bus.

micad is optional: a product without the feature `micad` composes no daemon, and its root still
boots, runs and updates (`mica:docs/architecture.md` 1.1). So what micad drives is Base's to
start: each service it configures reads a file on DATA at boot, which micad writes and then
restarts or stops the service, never enabling or disabling one. SSH and time hold to this today;
the table there lists the services still to follow (sections 3.4 and 3.8 say what each drives).

### 3.1 Startup

The daemon is `micad daemon`, as both units run it; a bare `micad` prints the usage and exits 2.
In order: `--version` is answered before anything is read; micad connects to the bus and owns
`com.mica.micad` without queueing or allowing replacement, so a second micad says `micad is
already running` and exits 1 having read and written nothing; the settings are loaded, and micad
refuses to start when the DATA medium holding `/mica/config` is not there (a device that cannot
read its configuration must not render another); a staged reset and a boot recovery intent are
applied; a staged provisioning document is imported; first-boot provisioning mints identity and
credentials; the product file is read; the reconcilers are built; the reconcilers that only
render files and make bus calls (hostname, network, web) are applied once; the interface is
served and micad reports ready; then the ones that start or restart another service (sshd, wifiClient, wifiAp,
container, mqtt, time, bluetooth) and the mDNS and SSDP responders are applied, again every 10 s
while one fails, for up to five minutes. micad's readiness thus waits on no other service: the
container reconciler waits for mica-containerd, and on OpenRC `rc-service start` waits for the
service and what it needs (the MQTT units need micad itself, mica-ntpd the network).

| Variable | Default | Meaning |
| --- | --- | --- |
| `MICAD_SETTINGS_PATH` | `/var/lib/mica/settings.toml` | The STATE document |
| `MICAD_CONFIG_DIR` | `/mica/config` | The configuration documents on DATA |
| `MICAD_BUS` | `system` | `system` or `session` |
| `MICAD_SHADOW_PATH` | `/etc/shadow` | Where a transient root password goes |
| `MICAD_META_MANIFEST_PATH` | `/usr/share/mica/meta/updates/manifest.json` | The baked update configuration |
| `MICAD_UPDATE_POLICY_PATH` | `/mica/config/updates.json` | The operator's update policy |
| `MICAD_PROVISIONING_ROOT` | `/run/mica/provisioning` | Where offline provisioning media are staged |
| `MICAD_DEFAULTS_DIR` | `/usr/share/mica/defaults` | The board's default settings (3.3) |
| `MICAD_DRY_RUN` | unset | `1`: no provisioning, no reconcilers, no host access (the tests) |

The tests relocate the rest of what micad writes the same way: the reconcilers' output
(`MICAD_NETWORK_DIR`, `MICAD_WPA_SUPPLICANT_DIR`, `MICAD_HOSTAPD_DIR`, `MICAD_SSHD_ENV`,
`MICAD_PASSWD_PATH`, `MICAD_MQTT_BROKER_CONFIG`), the DATA pool a reset clears (`MICA_DATA_ROOT`,
`/mnt/data`), the audit ring (`MICA_AUDIT_RING_DIR`) and the recovery inputs
(`MICA_RECOVERY_DECLARATION_PATH`, `MICA_RECOVERY_CMDLINE_PATH`, `MICA_PRESENCE_MARKER_PATH`).

### 3.2 The product

`/usr/lib/mica/product.conf`, written when the root is composed and authenticated with it:

- `PRODUCT` names the product a deployment must be built for.
- `FEATURES` lists what the product carries. micad serves `wifi`, `bluetooth`, `ssh`,
  `containers` and `mqtt`: the reconciler, the bus members and the API routes of one not listed
  do not exist on the device; a write to its subtree is refused as `feature not in this product`,
  and its routes answer 404. Other words are ignored by micad, and no file, or no `FEATURES` line,
  serves every feature. The same words select the core components at boot (6.2): `micad` the
  daemon, `ui` the console. The runkit reads the line exactly once and quoted, and cannot compose
  the core set of a root without it.
- `INIT` is `systemd` (the default) or `openrc`, and decides every backend below. An unknown
  init stops micad.
- `DOCS_URL` is the root of the product's online documentation, and `DOCS_URL_EN` the root of its
  English tree when that has its own: each an `https://` address ending in `/`, of at most 512
  characters, with no space, quote, backslash or angle bracket; any other value counts as absent.
  apid reports them as `docsUrl` and `docsUrlEn` in `GET /api/v1/meta`. The console's Help tab
  uses `DOCS_URL` in Chinese and `DOCS_URL_EN` in any other language (`DOCS_URL` when there is no
  `DOCS_URL_EN`), and links that root and its pages `operate/troubleshooting/`,
  `operate/recovery/` and `operate/updates/`, each in a new tab. Without a root for the language
  there is no link and Help says no online documentation is configured.
- `CONTAINER_ENGINE` is `podman` (the default) or `docker`, and decides the container backend
  (3.9). An unknown engine stops micad.
- `CLAIM_DEVICE_CODE` is `required` or `off`: whether the console's claim asks for the device code
  (section 4). Without the line the claim asks for it whenever the device has one; any word but
  `off` keeps it. `off` changes only the claim: the code is still derived, logged, put on the login
  prompt and read by `GET /api/v1/device/code`, whose answer carries the effective `gate`.
- `MDNS` is `on` (the default) or `off`: whether the device announces itself over mDNS while
  `access.mdns.enabled` is unset (section 3.12). Any word but `off` is on.
- `SSDP` is the same for UPnP discovery while `access.ssdp.enabled` is unset (section 3.13).
- `CLOUD_ADMINS` is `on` or `off` (the default): whether the cloud's SSH users are administrators
  while `access.cloudAdmins.enabled` is unset (section 3.14). Only `on` grants.
- `SSH_SERVER` is `dropbear` (the default) or `openssh`: Base's choice of SSH server. micad does
  not read it; both servers take the same environment and unit (section 3.8).

### 3.3 Settings

One typed tree (`crates/micad-settings`), addressed by dot-paths:

| Subtree | Contents |
| --- | --- |
| `hostname` | The hostname |
| `network.<iface>` | `kind` (`physical`, `vlan`, `bridge`, `wireguard`, `can`) and its block, DHCP (optionally with `dns`, servers used instead of the lease's; `dhcp` absent is false) or static addressing, routes, and `internet` (physical, bridge and VLAN entries, the radio's too, which holds the Wi-Fi client's addressing; absent is `true`, or `false` on a port the board declares internal, section 3.11): `false` keeps the interface off the default route, section 3.4; `probe`, the uplink's reachability check (below); a `can` entry has its block alone (below) |
| `dns` | `global` (`enabled` and up to three IPv4 `servers`, kept while switched off) replaces every interface's servers; `staticRecords` (up to 100 `{id, hostname, address, comment?}`, the address IPv4 and the id unique) go into the hosts file |
| `access` | SSH (switch, listen addresses, authorized keys), the console, who reaches the API and where it listens (`web`), LAN discovery (`mdns.enabled` and `ssdp.enabled`, sections 3.12 and 3.13; absent is the product's choice, and each is written only once set), whether the cloud's SSH users are administrators (`cloudAdmins.enabled`, section 3.14, on the same rule), the admin password hash, the device credential, API tokens, claim state |
| `wifi` | `client` (the station, on by default, and its known networks) and `ap` (the access point, off by default). On a product with Wi-Fi, first-boot provisioning turns the access point on (`always`) and the station off, unless the tree already declares a network to join; its SSID is the device code's, and its key the one the device drew at first boot, used only while the device is unclaimed: a claimed device's access point runs only on `wifi.ap.psk` (`docs/factory-ap-key.md`). `ap.security` is `wpa2-wpa3` by default, WPA2 alone on a radio without SAE |
| `container` | The engine switch (`enabled`) and the declared Compose projects (`projects`, section 3.9) |
| `bluetooth` | The switch (on by default), the trust list, and `provisioning.autoWhenOffline` (BLE provisioning, `docs/ble-provisioning.md`; on by default). Documents that still carry `discoverable`, `alias` or `pin` load, and the keys are dropped at the next save |
| `mqtt` | The switch, the broker listener (default `127.0.0.1:1883`), whether clients authenticate |
| `time` | NTP servers and the presentation timezone |
| `logging` | `persistent` (the log kept on DATA across boots) and `maxSizeKiB` (its cap, 1024 to 131072 KiB), each absent until set so the image's and the board's defaults apply; `remote` (`enabled`, an IPv4 or IPv6 `address`, never a host name, `port`, default 514, and `protocol` `udp` or, on systemd only, `tcp`), kept while switched off |
| `services` | The user's own services (`units`, section 3.10) |
| `provisioning`, `reset` | Provisioning status; a staged reset |

What an integrator sets lives on DATA, one JSON document per concern in `/mica/config/`
(`system`, `network`, `dns`, `wifi`, `ssh`, `mqtt`, `time`, `logging`, `container`, `bluetooth`, `services`, directory `0700`,
documents `0600`), beside `updates.json`; what the device mints (identity, credentials,
provisioning state, a staged reset) is `settings.toml` on STATE. Each document has its own
schema version, and an unknown key or version is refused, never converted. A document that does
not parse disables only the subtrees it carries. Writes are validated against the whole tree,
go through a fsynced undo journal, and are applied as a task (`SetSettings` returns its id;
`TaskChanged` reports it). A task is `kind` `network.apply` when it reaches the network and
`settings.apply` otherwise, in `phase` `saved`, `applying`, then `applied`; a finished network
apply names the `interfaces` it added, changed or removed.

**Network apply.** Under networkd, a network apply replaces the `50-mica-*` units whole, each
written beside its place and renamed over it, and reloads networkd. After the first apply of
the process, it waits up to 30 s for each interface whose units changed: networkd configured it,
or it is `routable`, `degraded` or `enslaved`; one without carrier, or a device not plugged in,
is not waited for, and one the apply creates must appear. When one fails or times out, the
previous units go back, the devices whose `.netdev` changed are deleted, networkd reloads, the
task fails naming the interface, and the stored network map goes back to the one last applied.
Every DHCP link micad renders gets `LinkLocalAddressing=yes`: with no DHCP server on the wire the
link still takes a `169.254.0.0/16` address, which networkd picks and defends, so a laptop cabled
straight to the port reaches the console (`yes`, not `ipv4`, keeps the IPv6 link-local address
DHCPv6 and router advertisements need). Every DHCP link micad renders gets `[DHCPv4] RouteMetric=`: 100 for the first in name order and
10 more for each next one, so two uplinks never tie. Each also gets `[DHCPv4] UseMTU=yes`, the
Wi-Fi client's too: the link takes the lease's MTU (option 26), which is how a cloud network's,
smaller than Ethernet's (GCE's 1460), arrives; networkd ignores it on a link whose
`[Link] MTUBytes=` is set. A wired port (`eth*`, not a VLAN) the map
does not declare gets `60-mica-auto-<iface>.network`, the image's DHCP with its metric, which
sorts before the image's `80-dhcp.network`; declaring the port removes it, and a port the board
hides gets none (section 3.11). The Wi-Fi client's
lease has metric 600. A static gateway's default route has metric 20 on the first entry with one
in name order and 1 more on each next one, so it beats every lease and stays below micad's
failover route (metric 10, *Uplink failover* below); a declared default route with a metric
below 20 is refused with `route_metric_reserved`. Every writer meets the network map's rules
and its stored defaults (a check's targets, below) in micad's own write path, the one every
settings write takes: apid's routes, BLE provisioning, a settings path over the bus and `mica`
alike, including a tunnel port a service holds (`port_in_use`, below); apid also checks first,
with the same functions, to answer each refusal by field. On OpenRC the same numbers go
into each DHCP stanza as `metric <n>` and into `/var/lib/mica/wifi/client.env` as `metric=600`, for
Base's `mica-udhcpc` to give the lease's default route (section 3.8). An interface with
`internet: false` takes its lease's address and subnet route and no gateway: `[DHCPv4]` and
`[IPv6AcceptRA]` `UseGateway=no`, and on OpenRC `internet 0` in its stanza. The servers its lease
names are used as any lease's are. A static gateway or a `0.0.0.0/0` route on it is refused with
`gateway_not_allowed`; nothing refuses a map in which no interface keeps `internet`, and the
console warns about one. Once an apply converges, the
private key of every WireGuard tunnel the map no longer declares is removed; a rolled-back apply
keeps them, since the units it puts back name them. On OpenRC the observation finds a tunnel by its
sysfs `DEVTYPE=wireguard` and reads its peers from the kernel, as on systemd.

**VLAN parent adoption.** A network write whose VLAN names a parent the map does not declare
declares that parent with the entry that keeps what the image's own `.network` gives it, and a
dry run lists it in `adopted`. micad observes that entry per link as `adoption`: the file
networkd chose for the link and its drop-ins (micad's own global-DNS drop-in left out), read for
`DHCP=` (IPv4), one `Address=` with its `Gateway=` and `DNS=`. `[Match]` is not read: networkd
already matched the file to the link, so `Name=eth*` adopts like `Name=eth1`, and neither is
`[DHCPv4] RouteMetric=` and `UseMTU=` or `LinkLocalAddressing=`, so a `60-mica-auto-` unit adopts as DHCP. Anything else (another
section or key, DHCP for IPv6, servers or an address beside DHCP) is refused as
`vlan_parent_unsupported`, naming it.

**Uplink reachability check.** `probe` on a physical, bridge or VLAN entry, the radio's too,
switches on rounds of probes out of that interface; absent, or `enabled: false`, is off, and
`enabled: false` keeps the targets. It is off by default. Switched on, it makes the device
contact its targets from every uplink that has it, each round:

| Field | Meaning |
| --- | --- |
| `enabled` | Whether the check runs |
| `targets` | 1 to 4, each `{address, method, port?}`: `address` an IPv4 unicast address or `gateway` (the uplink's own router, the lease's or the static one), `method` `icmp` (one echo request) or `tcp` (a connect, closed at once; a refusal answers too), `port` for `tcp` only, default 443. A write that switches the check on with no targets stores the defaults, `1.1.1.1` and `8.8.8.8` by `tcp` on port 53, so the stored entry names what the device contacts |
| `intervalS` | Seconds between rounds, 2 to 300, default 10 |
| `timeoutMs` | Each probe's bound, 200 to 10 000 ms and below `intervalS`, default 2000 |
| `failuresToDown` | Failed rounds in a row before the uplink is `down`, 1 to 20, default 3 |
| `successesToUp` | Good rounds in a row before it is `up`, 1 to 50, default 5 |

The default targets are two public resolvers on different networks, and port 53 because both
serve DNS over TCP there, while a captive portal or transparent proxy commonly answers a
connect to any port 443, which would make an uplink that reaches nothing look up. A round
succeeds when any target answers. At the defaults, one target costs about 1.5 MB a day, which
counts on a metered uplink. A check on an `internet: false`, `wireguard` or `can` entry is
refused with `probe_not_allowed`; the other codes are `probe_targets`, `probe_address`,
`probe_method`, `probe_port`, `probe_interval`, `probe_timeout` and `probe_threshold`, each at
its field. A probe change is a `settings.apply`.

**CAN interfaces.** `kind: "can"` is a CAN controller the kernel registered (`can0`); its
`can` block:

| Field | Meaning |
| --- | --- |
| `bitrate` | Required: the nominal (arbitration) bit rate, 1 to 1 000 000 bit/s |
| `restartMs` | The delay before the controller restarts after bus-off, 0 to 60 000 ms; 0 or absent never restarts it |
| `fd` | `true` switches CAN FD on; `false` and absent switch it off, which an FD-capable controller needs to come up at a classic bit rate and a controller without CAN FD accepts |
| `dataBitrate` | The CAN FD data-phase bit rate, 1 to 8 000 000 bit/s; required with `fd: true`, refused otherwise |

A CAN entry carries no addressing: `dhcp` true, `static`, `dns` and `routes` are
refused, and so is a CAN entry named as a bridge port or a VLAN parent. A `can` block on an entry
of another kind is refused.

**Board defaults.** A board package may ship `/usr/share/mica/defaults/network.json`, a
`network.json` document of this schema (`schema_version` and `network`). Every boot, after
first-boot provisioning (3.7), micad takes each entry it declares that STATE's record
`seeded-defaults.json` does not name: one the tree does not declare is added and saved to DATA,
and either way the name is recorded. So a provisioning document's entry is the tree's, a device
that updates onto a board with a new default gets it, an added entry is edited like any other,
and one the operator deleted stays deleted. A `configuration` reset removes the
record, and the defaults come back. A defaults document that does not parse or validate is
logged and adds nothing. cx3576 ships `can0` with `bitrate` 250 000, `restartMs` 100 and `fd`
false.

### 3.4 Reconcilers

Each owns one subtree and converges the system to it, returning the applied state into the
live-state tree under its name.

| Reconciler | systemd | OpenRC |
| --- | --- | --- |
| `hostname` | `/etc/hostname`, hostnamed | `/etc/hostname`, `sethostname(2)` |
| `network` | networkd `.network`/`.netdev` under `/run/systemd/network`, which Base links to `/var/lib/mica/network/networkd` on DATA, for every kind; WireGuard keys generated on the device, named by file and removed with the tunnel; a tunnel's netdev sets `RouteTable=off` and its `.network` carries one `[Route]` (`Destination=`, `PreferredSource=` the tunnel's address) per distinct peer prefix, except a default route, a prefix of a family the tunnel has no address in, one its own subnet reaches on-link and one the entry declares as its own route, so networkd adds and removes the peers' routes; a `can` entry is a `.network` of `[Match]` and `[CAN]` alone, with `BitRate=`, `RestartSec=<restartMs>ms` and `DataBitRate=` for the fields it declares and `FDMode=yes` or, otherwise, `FDMode=no` | `/var/lib/mica/network/interfaces` for busybox ifupdown (`ifdown -a` on the old file, `ifup -a` on the new): DHCP (with `dns`, the lease is asked for no DNS option and the servers go into `/run/mica/resolv.d/00-<iface>`), static IPv4/IPv6 with DNS into `/run/mica/resolv.d/<iface>`, or no addressing; undeclared `eth*` get DHCP. Each DHCP stanza carries `metric <n>`, the networkd numbers, and asks for the lease's MTU (`udhcpc_opts … -O mtu`), which Base's `mica-udhcpc` sets on the link. A `can` entry is an `inet manual` stanza that sets the link with iproute2's `ip`, by its path (the first of `/usr/sbin/ip`, `/usr/bin/ip`, `/sbin/ip`, `/bin/ip`): `pre-up <ip> link set dev <iface> type can bitrate <b>` with `restart-ms <ms>` when declared and `fd on dbitrate <d>` or, otherwise, `fd off`, then `<ip> link set dev <iface> up` (and `down`); a root whose `ip` is absent or BusyBox's (which cannot set CAN parameters) refuses a CAN entry by name and writes nothing. On a static or manual stanza each static route is an `up ip route add <destination> [via <gateway>] dev <iface> [metric <m>]` line with the matching `down ip route del … \|\| :`; on a DHCP stanza, whose link is up before its lease, each is a `route_<n>` option (`<destination> [via <gateway>] [metric <m>]`, numbered from 1) for Base's `mica-udhcpc` (section 3.8). A `wireguard` entry is never in the file: micad runs it over netlink. It creates the link (with the alias `mica`), sets its private key from the key store, its port and each peer whole with `WG_CMD_SET_DEVICE` (a dropped peer removed alone, so the others keep their sessions), keeps its static address as the link's only global one, brings it up, and adds the routes networkd would (the gateway's, the declared ones, and the peers' prefixes as above) with route protocol 109. Each apply changes only what differs from the kernel, so a micad restart leaves a healthy tunnel alone, and a reboot builds it again. Only links with the alias `mica` are deleted, and only routes of protocol 109; a name another link holds is refused. A numeric endpoint is set with its peer; a host name is resolved by micad, each try bounded to 5 s, at once and then after 5, 15, 30 and 60 s, the last wait repeating, and set alone; until then the peer is `pending_endpoint_resolution`. A tunnel takes a static address, not DHCP. A key rotation is set in place by the apply after it. VLAN and bridge are refused by name |
| `dns` | `/run/mica/hosts` (where `/etc/hosts` links): localhost, `127.0.1.1` for the hostname and the static records, rewritten when the hostname changes; the records alone are saved in `/var/lib/mica/dns/hosts`, which Base's `mica-hosts` adds at boot. resolved's `/run/systemd/resolved.conf.d/60-mica-dns.conf`, a directory Base links to DATA (resolved restarted when it changes) always empties `FallbackDNS=` and sets `MulticastDNS=no` (micad's own responder holds the port, section 3.12) and, with global servers on, names them in `DNS=`; with them on, beside every `.network`, the image's included, a drop-in clears its `DNS=` and sets `UseDNS=no` and `UseDomains=no` for DHCPv4, DHCPv6 and router advertisements (networkd reloaded) | the same hosts file and records. Global servers: `/var/lib/mica/dns/resolv.global` on DATA, which Base's `mica-resolv` makes the whole of `resolv.conf`, then `mica-resolv` |
| `sshd` | `/var/lib/mica/ssh/sshd.env`, the authorized keys of `root` and `mica`, `mica-sshd.service` (restarted or stopped, never enabled or disabled) | the same files, `mica-sshd` |
| `wifi_client` | wpa_supplicant configuration in `/etc/wpa_supplicant`, `wpa_supplicant@<if>`, networkd DHCP | configuration in `/var/lib/mica/wpa_supplicant`, `/var/lib/mica/wifi/client.env`, `mica-wifi-client` |
| `wifi_ap` | hostapd configuration in `/etc/hostapd`, `hostapd@<if>`, networkd address and DHCP server, which hands out the global DNS servers while they are on and the uplink's otherwise | configuration in `/var/lib/mica/hostapd`, `/var/lib/mica/wifi/ap.env`, busybox udhcpd on the same pool (`/var/lib/mica/wifi/ap-udhcpd.conf`) with the global DNS servers while they are on, `mica-wifi-ap` |
| `container` | Starts `mica-containerd.service` and declares the projects as one set; switched off, stops every container, then stops the service (section 3.9) | the same, `mica-containerd` |
| `mqtt` | `/var/lib/mica/mqtt/broker.toml`, `/var/lib/mica/mqtt/mqttd-device.env`, `mica-mqtt-broker.service` and `mica-mqttd.service` (`mica-pkgs:docs/mica-pkgs.md` section 3) | the same files, `mica-mqtt-broker` and `mica-mqttd` |
| `time` | `/var/lib/mica/time/timesyncd.conf`, the target of the image's timesyncd drop-in link, `/run/mica/timezone` | `ntp_servers` in `/var/lib/mica/time/ntpd.conf`, `mica-ntpd` restarted |
| `logging` | `/var/lib/mica/log/log.env` (`LOG_PERSISTENT` and `LOG_MAX_KIB` only while set, `LOG_REMOTE`, `LOG_REMOTE_PROTOCOL`), staged and checked with Base's `mica-log-env` before it replaces the live file: a file Base refuses is never written, and the refusal quotes Base's reason. `mica-log-settings.service` restarted when the file changed the values in force, not when it only wrote the values already in force (a first boot with nothing set). The live state is the effective values `mica-log-env` reports, with `persistentSource` and `maxSizeKiBSource` `setting` or `default`; a root without `mica-log-env` reports `supported: false` and writes nothing | the same file and check, `mica-syslogd` restarted on the same condition |
| `web` | `access.web` into `/run/mica/apid.json`; `apid.service` started for `mode` `network` or `local` (a running one restarted when the settings differ from what it started with: the file as it was, or apid's defaults when there was none, as at boot) and stopped for `off` | the same, `apid` |
| `mdns` | micad's own mDNS responder (section 3.12), from `access.mdns`, the hostname and `access.web` | the same |
| `ssdp` | micad's own SSDP responder (section 3.13), from `access.ssdp`, the hostname and `access.web` | the same |
| `services` | The user's units through `mica-unit`, in `/usr/local/lib/systemd/system` (section 3.10) | the same, scripts in `/usr/local/etc` |
| `bluetooth` | `bluetooth.service`, the adapter's power and name (the hostname), each declared device's trust; a paired device nobody declares is removed. micad registers its pairing agent each time `org.bluez` appears on the bus, and then closes the adapter to pairing: it is discoverable and pairable only during a pairing window (`OpenBluetoothPairWindow`, 180 s, BlueZ's own timeouts set to the same and a timer of micad's closing it), in which a numeric comparison waits for the console and a fixed PIN or passkey is refused; closing the window refuses what still waits. A BLE provisioning window keeps the adapter powered while Bluetooth is switched off | the same through `mica-bluetoothd` |

The units `wifi_client`, `wifi_ap`, `container` and `mqtt` enable and disable are also saved in
`/var/lib/mica/units/enabled` on DATA, one unit a line, and whether a unit is enabled is answered
from that file (a unit the init reports `masked` stays masked): enablement on the read-only root
lasts only until the next boot. Base's `mica-units` starts every listed unit at boot, with or
without micad, so these services come back as last configured.

The station and the access point share one radio and take turns; when one write turns the access
point off and the station on, the access point stops before the supplicant starts. The station
is on by default: its supplicant runs whenever `wifi.client.enabled` is set, with no network
block until one is added, so a scan works before any network is chosen and nothing is joined; networkd DHCP is
rendered only once a network exists. A device provisioned before the default changed keeps the
`enabled` it stored. An access point on the station's interface reports
`conflict` and does not start; the console asks the operator before switching the other role off,
and a scan without a station answers `reason` `access-point` or `client-off`.

**Uplink failover.** micad's uplink engine never changes the routes networkd and `mica-udhcpc`
own: each uplink keeps its own default route at its own metric (3.3). It probes every uplink
whose check is on, out of that uplink alone: each probe socket is bound to the interface
(`SO_BINDTODEVICE`) and to its IPv4 address, so the uplink's own default route carries it
whichever is active. Each uplink is `off` (no check), `unknown` (checking, no verdict yet),
`up`, `down`, `noRoute` (no default route on it: no carrier, no lease; at once, with no
threshold, and `unknown` again when the route returns) or `blocked` (strict reverse-path
filtering, `rp_filter` 1 on the interface or `all`, which drops the replies on an uplink that
is not active). The uplink the kernel would pick, the lowest metric, is the natural one; the
active one is the lowest-metric uplink that is `up`, `unknown` or `off`. When they differ, micad
adds one default route of its own via the active uplink, protocol 109, metric 10, in the main
table, and removes it when they agree again or no uplink is eligible: when every uplink fails,
the device routes as it would with no check. The engine runs every second and on each
rtnetlink route, address or link event, so the route comes back as soon as a lease renewal's
address flush or networkd's reconfigure takes it; at start micad deletes any protocol-109
default route left behind. micad tells its route by the protocol, read over rtnetlink; BusyBox
`ip route` on OpenRC does not print the protocol, so there it shows as the default route with
`metric 10`. A switch moves new connections only; an open one keeps its source
address and stalls until it reconnects. Each switch is logged as `MICA_UPLINK active=<if>
previous=<if> reason=<probe|link|recovered|none-up>` and signalled as `UplinkChanged`.

DNS follows the uplinks: an uplink that is `down` while another is active is not asked for
names. On systemd micad sets `SetLinkDefaultRoute` false on it, so each lookup goes to the other
links' servers, true again once it is not down, and the false again every 10 s while it lasts,
since networkd may reset it when it reconfigures the link. resolved takes the call for a link
networkd does not manage; for one it does, resolved answers `LinkBusy` and micad makes the call
to networkd (`org.freedesktop.network1.Manager.SetLinkDefaultRoute`), as `resolvectl` does,
which reloads nothing and leaves DHCP alone. On OpenRC micad
writes `/run/mica/resolv.order` (through a sibling and a rename), the active uplink first and
the down ones last, each as its two `resolv.d` file names, `00-<iface>` (the servers a DHCP
entry declares) then `<iface>` (the lease's, or a static entry's, which its stanza writes; a DHCP
entry with its own servers asks the lease for none, so its `<iface>` exists only when the server
sends DNS unasked), and
runs Base's `mica-resolv`, which builds `resolv.conf` in that order and skips a name with no
file; with nothing to steer it removes the file and runs `mica-resolv` again. While every uplink is down,
or the natural one is active with none down, nothing is steered. With the global servers on,
every lookup goes to them whichever uplink is active.

Services are driven through one trait (`UnitControl`): systemd over D-Bus, with runtime
enablement; on OpenRC, `rc-service` (`x.service` is `x`, `a@b.service` is `a.b`), with enablement
a no-op because `/etc/runlevels` is read-only and micad starts what it wants on every boot.
On OpenRC no service is started, stopped, restarted or zapped while OpenRC starts or stops a
runlevel (`/run/openrc/rc.starting` or `rc.stopping` exists): `openrc` takes each member's
exclusive lock without waiting and, when another `rc-service` holds it, gives up on every member
left, the health gate among them. The verb waits up to 120 s for the runlevel to finish (a
member is then started already, and starting it again is a no-op), then goes ahead with a
warning. `status` takes no lock and does not wait. The health gate's calls to micad (`GetState`,
`ReportHealth`) take no lock a waiting apply holds, so the wait never delays the gate.
Every reconciler that starts a service is deferred, so micad's own start in the default
runlevel never waits on it. Under systemd start jobs are queued and merged by the manager, so
nothing waits there.

### 3.5 D-Bus

Bus name `com.mica.micad`, object `/com/mica/micad`, interface `com.mica.micad1`, values as JSON
strings. The policy (`crates/micad/dist/com.mica.micad.conf`) makes it root-only in both
directions, because `SettingsChanged` carries setting values.

| Group | Members |
| --- | --- |
| Settings and state | `GetSettings`, `SetSettings`, `SetSettingsMany`, `GetTask`, `GetState`, `ReportHealth`, `ForgetService`; signals `SettingsChanged`, `TaskChanged`, `UplinkChanged` (`{at, from, to, reason}`, 3.4) |
| Observation | `GetNetworkState`, `GetObservedNetwork`, `GetTimeStatus`, `GetStorageStatus`, `GetStorageMedia`, `GetSystemInfo`, `GetDeviceCode`, `GetTelemetry`, `GetFailureEvidence`, `GetLog`, `GetLogOfBoot`, `GetContainers`, `GetContainerLog`, `ScanWifi`, `TestDnsServers`, `GetDnsProbe`, `ProbeDns`, `GetBluetooth` |
| Actions | `Reboot`, `PowerOff`, `SetTransientRootPassword`, `RotateWireguardKey`, `UnmountMedia`, `EjectMedia`, `FactoryReset` (the administrator password, or none from a caller the bus knows as uid 0, the requester and its source; a refusal is `com.mica.micad1.Error.FactoryResetRefused`, its description the JSON `{code, message}`) and `GetFactoryReset` (section 3.7) |
| Claim and BLE provisioning | `Claim` (one write, refused `com.mica.micad1.Error.AlreadyClaimed` once the device has an administrator, so two claims cannot both land), `AdminPasswordSet` and `AdminLoggedIn` (the BLE verifier and lockout, `docs/ble-provisioning.md`); `GetBleProvisioning`, `OpenBleProvisioning` (a `manual` window, answering its temp code) and `CloseBleProvisioning`. While a session holds the radio, `SetSettings`, `SetSettingsMany` and `Claim` refuse writes reaching `wifi` with `com.mica.micad1.Error.WifiLocked` (apid: 423 `wifi_locked`) |
| Updates | `GetUpdateState`, `CheckUpdate`, `FetchUpdate`, `ImportUpdate`, `InstallUpdate`, `InstallLatestUpdate`, `ConfirmDeployment`, `RejectDeployment`, `RollbackDeployment`, `SetRebootOverride`, `SetUpdateConfig` |
| The user's services | `GetUnits`, `StartUnit`, `StopUnit`, `RestartUnit`, `GetUnitLog` |
| Owner certificates and driver extensions | `GetOwnerCerts`, `AddOwnerCert`, `RemoveOwnerCert`, `GetExtensions`, `InstallExtension`, `InstallExtensionFiles`, `RemoveExtension`, `DropExtension` (section 3.7) |
| Containers and Bluetooth | `CheckContainerProject`, `CheckContainerProjectIn`, `StartContainer`, `StopContainer`, `RestartContainer`, `SetBluetoothDiscovery` (no API route serves it), `OpenBluetoothPairWindow`, `CloseBluetoothPairWindow`, `PairBluetoothDevice`, `ConfirmBluetoothPairing` (an accepted pairing is declared untrusted), `SetBluetoothDeviceFlag` (a declared device's `trusted` or `blocked`), `RemoveBluetoothDevice` |

A value the tree refuses is `org.freedesktop.DBus.Error.InvalidArgs`.

### 3.6 Observation

Every observer is a trait with an "unavailable" default, so a test never reads its host, and
absence is reported with its reason rather than as a healthy reading:

- **Network**: networkd `Describe`, wpa_supplicant and hostapd sockets (micad's reply sockets are
  bound under `/run/mica`: its unit has a private `/tmp`, which neither daemon can answer into)
  and a resolved probe; on
  OpenRC the same document from sysfs, busybox `ip` and `/run/mica/resolv.d`. Each link's routes
  outside the `local` table carry `family`, `protocol` (`kernel` for an address's own subnet,
  `dhcp`, `static`, …) and `scope`. An rtnetlink lookup of the route to `1.1.1.1` (what `ip
  route get` answers) marks each IPv4 default route `effective` when it leaves by that link and
  gateway; without an answer no route carries the field. Each running access point carries the
  `channel` and `frequencyMhz` hostapd's `STATUS` reports, absent while it is still choosing one.
- **Uplinks** (`uplinks` in the observed network, section 3.4): `active`, `natural`,
  `override` and `lastChange`, and per uplink its `metric`, `state`, `since`, the round counters,
  its check's settings and the last round with each target's answer (`ok`, `latencyMs` or
  `detail`).
- **Resolution check** (`GetDnsProbe`, `ProbeDns`): `0.debian.pool.ntp.org` looked up every
  60 s and on demand, within 3 s, through resolved's `ResolveHostname` with
  `SD_RESOLVED_NO_CACHE`, or on OpenRC through the C library's resolver; the last result is
  `{ok, name, latencyMs, checkedAt, detail?}`.
- **Time**: timesyncd; on OpenRC whether `mica-ntpd` runs and the kernel's synchronized bit.
- **Storage**: tiers from the signed boot policy, bind namespaces, usage, DATA's project quotas
  (`quotactl_fd`), media health and pressure, and the user's own mounts and swaps (section 6.1,
  *The user's own disks*).
- **System and telemetry**: identity, board, kernel, image, packages, the running deployment;
  thermal zones, watchdogs, the reset reason.
- **Failure evidence**: failed services, and warnings of this boot (`journal`) and of the
  previous boot (`previousBoot`, absent with the reason when the log keeps none), from
  `journalctl`, or Base's `logread -b 0` / `-b -1` and `mica-init failed`.
- **The board's ports** (section 3.11): the observed network carries `board` (`declared` or
  `discover`), each listed interface its `declared` (or `null`), and each declared port the
  device lacks as `{name, present: false, declared}`.
- **Logs** (`GetLog`): the newest 200 lines of one allowlisted service (`micad`, `apid`, `time`,
  `ssh`, `wifi-client`, `wifi-ap`, `bluetooth`, `mqtt-broker`, `mqttd`), bounded in bytes and
  time. `GetLogOfBoot` reads the same of `current` or `previous`: on systemd `journalctl -b -1`
  once `journalctl --list-boots` names that boot, on OpenRC Base's `logread -b -1`, from its
  `mica-boot` marker. A log that keeps no previous boot (in RAM, or none kept yet) answers
  `available: false` with that reason.
- **No secret at the source.** A log may be kept on DATA or forwarded raw (`logging.remote`), so
  micad and apid log no password, pre-shared key, WireGuard key, token, pairing code or device
  code, and a parser's sentence about a refused document or STATE is logged with the values it
  quotes replaced by `"…"`. Tests capture the log of each path that handles one with marker
  values. apid's scrub of what leaves through the API stays as a second line.

### 3.7 Lifecycle

- **Provisioning.** First boot generates identity and per-device credentials on the device;
  nothing secret is baked into an image. SSH starts on or off as the product's `SSH=on|off` line
  says (off when it names none), and the operator decides from then on. A provisioning document on the boot medium or removable
  media is validated whole, applied atomically and recorded, so a second application is a no-op.
- **Updates.** micad runs `mica-deploy` with bounded time and output, and adds the operator's
  policy: the check cadence and its optional time of day, the maintenance window, the
  safe-to-reboot gate and its bounded override, and the failed IDs and generation floor that keep
  a rejected release from coming back.
  One update at a time, a set or a deployment: a check reads the core line of the channel the
  device follows (`channels.core`: the operator's, else the product's, else `general`) and names
  a newer core set that selects on the running root before it reads the product line. A set that
  does not select is shown as `update.lifecycle.waitsForSystem`, and a core line that cannot be
  read (a set-check that fails) as `update.lifecycle.coreCheckFailed` (`code`, `reason`); either
  way the check goes on to the product line, so a broken core line never blocks a system update. A system update on the `general` channel fetches the channel's latest set for the
  new root too (`set-fetch --deployment`), and `install` is given the newest staged `general` set
  (`--core-set`) and takes the set the table of 6.2 names, as one pair with the deployment.
  Fetch, install, the maintenance window and the reboot gate are the same for both; `update.lifecycle` says what is on offer and staged
  (`kind` is `deployment` or `set`, with `setKind`), a `failed` state names the operation it ended
  in `failedDuring` (`check`, `fetch` or `discard`), and `update.sets.core` the sets held and the
  boots a set on trial has left. micad comes from the
  core set and `mica-deploy` from the root, so micad reads the client's `status` leniently: the
  client may be the newer of the two.
  `InstallLatestUpdate` is the operator's one request for the newest release: the maintenance
  window, a metered link and the check's admission refuse it at once, and the check, fetch and
  install then run in the background through the same gates; it never reboots.
  `mica update` is that request on the device's command line: `status`,
  `check`, `install` and `rollback`, the last two rebooting only with `--reboot`. Nothing
  installs without `install`.
- **Power, reset and recovery.** Reboot and power-off are recorded with their caller before they
  run. A staged reset applies one tier: `configuration` or `application-data`.
  `configuration` returns the settings to their defaults and clears `/mica/config`, keeping the
  identity, the device credential, the administrator, the claim, the API tokens, the
  access-point key and the user's applications: `services.units`, `container.projects` and the
  paired Bluetooth devices. The container and Bluetooth switches go back to their defaults.
  `application-data` keeps the settings and takes the applications: their declarations, and
  DATA/state
  `containerd`, `systemd-units` and `openrc-local` (the user's services, section 3.10) and
  `accounts` (the service accounts, then `mica-accounts build`: on systemd as
  `systemctl restart mica-accounts.service`, so PID 1 binds the new `/etc/passwd` and
  `/etc/group` where every process sees them, not in micad's own mount namespace), and
  refuses to run while `/run/docker.pid` names a live dockerd, whose storage it would clear
  under it. No tier opens `/srv`: it is the user's, and only a factory reset, which makes DATA
  again, takes DATA's `/srv` with it. No tier crosses into a mount either: a directory of a
  tree it clears that something is mounted on (the mount table's mounts on DATA's own
  directories, through any bind, or a directory on another device than its parent), such as
  the user's disk at `/mica/containers/storage`, is left in place with all under it, and a
  directory whose removal answers busy, a mountpoint in another namespace, stays too; what is
  on DATA itself is cleared. A board-declared physical recovery action at boot maps to a tier. A
  transient root password lives in `/etc/shadow` until the next boot and in no setting.
- **Factory reset.** The software stays at its current version; everything configured is
  erased. `FactoryReset` checks the administrator password, or asks none of a caller whose
  uid the bus daemon reports as 0 (root on the device) and sends an empty one; an empty
  password from any other caller is refused (`password_required`). It has mica-deploy stage the reset
  (6.3), then reboots after 3 s; the runkit carries it out at the next boot (6.5). Everything
  on DATA goes: STATE with the settings, the claim, the API tokens, the keys, the SSH host keys
  and the machine-id, the containers, `/srv`, `/mica` and the logs kept there. The
  device code, derived from the hardware, is unchanged, so the device comes back unclaimed, its
  access point on a newly drawn key, since the old one went with STATE; a `random` code, whose
  seed is on DATA, is drawn again.

  The reset returns the device to the deployment that is running, which must be confirmed. The
  request and a snapshot of the files of DATA's `meta/` that describe SYSTEM (the firmware
  receipt, the catalog checkpoints, the deployment state) are staged on SYSTEM
  (6.1), the snapshot first; a pending candidate is rejected. The runkit makes DATA again
  instead of emptying it: a `gpt` board's with the root's `mke2fs` as `board.dataFormat` says
  (6.4), a `ubi` board's by emptying the `data` volume (6.6). A DATA it cannot make again is
  erased in place, and the reset goes on. It then restores the snapshot. The first start of the
  root after it finishes the reset on SYSTEM: micad runs `mica-deploy factory-reset --finish`
  before anything else, and every locked mica-deploy command finishes it first. The finish
  removes every other deployment and every core set but the running deployment's, with the
  objects only they held, and every driver extension and enrolled owner certificate, which the
  boot into the reset neither maps nor loads (6.5), records the reset in `meta/` and removes the request last, so an
  interruption anywhere before that runs the reset again at the next boot. While a reset is
  staged, mica-deploy refuses everything that would change what it keeps. A runkit that says
  only `{"factoryReset": true}` erases DATA in place and keeps `meta/` (6.5); micad then stages
  the request in `meta/` itself. It is refused, with a `code`, when the booted runkit does not
  carry it out (`factory_reset_unsupported`: it writes no `/run/mica/runkit.json`, or says
`false`), on an encrypted DATA (`data_encrypted`: the runkit says `"dataEncrypted": true`), on an
  unclaimed device (`not_claimed`), while an update is installing, holds the transaction lock or
  waits for its reboot (`update_in_progress`), while a deployment or set is on trial
  (`trial_pending`), and on a wrong password (`password_incorrect`). After 3 wrong passwords
  each one doubles a wait from 5 s to 300 s (`login_throttled`). `mica factory-reset` is the
  same request from root on the device, without the password: it prints what is erased and what
  is kept, then asks for the hostname or `factory-reset` to be typed on the terminal, or takes
  `--yes`; with neither, or standard input not a terminal, nothing is reset. The first boot
  after a reset logs its record (`factory-reset-done.json`: requested, completed, by, source,
  the entries an erase in place could not remove and, from the finish, whether DATA was made
  again: `formatted`), keeps a copy on STATE so later boots do not
  repeat it, and discards DATA's free space in the background (`FITRIM`), skipped where the
  filesystem or the device does not discard (UBIFS, a card without TRIM). It is not a
  certified wipe. `GetFactoryReset` answers whether the runkit supports it and the last
  completed reset; `GetStorageStatus` names it in `lifecycle.factoryReset`.
- **Owner certificates and driver extensions** (6.3, 6.5). `GetOwnerCerts` answers
  `mica-deploy owner-certs`, `GetExtensions` the `extensions` of `mica-deploy status` with the
  running `kernel`. Each change asks for the administrator password again, in the factory
  reset's backoff (one counter for both), and is refused on an unclaimed device
  (`not_claimed`); a refusal is `com.mica.micad1.Error.DriversRefused`, its description the JSON
  `{code, message}`. An admitted change answers a task id and runs as a task of kind
  `drivers.apply`, whose transitions are `TaskChanged` signals; it applies from the next boot.
  `AddOwnerCert` (the PEM or DER bytes) runs `owner-cert-add`, with `--clock-synced` while the
  device believes its clock, and `RemoveOwnerCert` runs `owner-cert-remove`, both with the
  requester and its source. `InstallExtension` takes a `MICAUPD1` archive (`extension-import`),
  `InstallExtensionFiles` the three files of a build (`extension-install`), each a file directly
  in the update uploads, which goes once read; `RemoveExtension` runs `extension-remove` and
  `DropExtension` `extension-drop`. The task's message is mica-deploy's refusal, or the warning
  of a certificate whose validity period was not checked. An automatic update whose kernel
  waits for an extension is deferred (`waits-for-extension`) until the owner uploads a build or
  drops it.
- **Service registry.** Other `com.mica.*` names are recorded as they appear and vanish; the name
  rule is `crates/mica-busname`, the rule of `mica-pkgs:docs/mica-pkgs.md` section 3.5.

### 3.8 What micad drives on OpenRC, and who ships it

The contract between micad and the packages whose services it drives on an OpenRC root:

| Service | Shipped by | micad writes |
| --- | --- | --- |
| `mica-sshd` | mica-ssh (dropbear) or mica-openssh | `/var/lib/mica/ssh/sshd.env` (`SSH_ENABLED`, `SSH_LISTEN`, `SSH_PASSWORD`, `SSH_ROOT_LOGIN`) |
| `mica-wifi-client` | mica-wifi | `/var/lib/mica/wifi/client.env` (`interface`, `config`, `metric`) |
| `mica-wifi-ap` | mica-wifi-ap | `/var/lib/mica/wifi/ap.env` (`interface`, `config`, `address`, `udhcpd`), `/var/lib/mica/wifi/ap-udhcpd.conf` (pidfile `/run/mica-wifi-ap.udhcpd.pid`) |
| `mica-bluetoothd` | mica-bluetooth | -- |
| `mica-ntpd` | mica-openrc | `/var/lib/mica/time/ntpd.conf` (`ntp_servers`) |
| `mica-network` | mica-openrc | `/var/lib/mica/network/interfaces` |
| `mica-syslogd` | mica-openrc | `/var/lib/mica/log/log.env` (`LOG_PERSISTENT`, `LOG_MAX_KIB`, `LOG_REMOTE`, `LOG_REMOTE_PROTOCOL`), checked with `mica-log-env` |
| `docker` | mica-docker | -- |

The SSH server is `mica-sshd` on both inits (`mica-sshd.service` on systemd), dropbear or
OpenSSH as the product's `SSH_SERVER` says; nothing in micad depends on which. Its environment,
`/var/lib/mica/ssh/sshd.env` on DATA, is four shell-sourceable lines:

```
SSH_ENABLED=yes
SSH_LISTEN="22"
SSH_PASSWORD=no
SSH_ROOT_LOGIN=yes
```

`SSH_ENABLED` is what the init reads at boot, so SSH starts as it was last configured without
waiting for micad: `mica-sshd.service` is enabled in the image and its `ExecCondition=` skips the
start unless `SSH_ENABLED=yes`; on OpenRC, `mica-sshd-boot` in the default runlevel starts
`mica-sshd` the same way. micad writes the file whatever `access.ssh.enabled` says, restarts the
server when it changed and stops it when SSH is turned off. `SSH_LISTEN` is the bare port, listening on every address, or one `addr:port` per
`access.ssh.listenAddresses` entry (at most 10), space-separated, IPv6 in brackets
(`"192.0.2.5:22 [2001:db8::5]:22"`). `SSH_PASSWORD` is `yes` only while password logins are
asked for and a transient root password is active. `SSH_ROOT_LOGIN=no` refuses root by every
method. Either server logs as `mica-sshd`: the unit's `SyslogIdentifier` on systemd, the syslog
tag on OpenRC, which is what the `ssh` log reads.

A DHCP lease's default-route metric reaches Base's udhcpc script, `/usr/lib/mica/mica-udhcpc`,
as `IF_METRIC` in its environment: busybox ifupdown exports a stanza's `metric <n>` that way to
the udhcpc it starts, and `mica-wifi-client` passes the `metric` of its environment file the
same way. The script puts the default route at that metric (`ip -4 route replace default via
<router> dev <iface> metric <n>`), and at none when `IF_METRIC` is unset or empty. An interface
kept off the internet reaches it as `IF_INTERNET=0`, from its stanza's `internet 0`: the script
then sets the lease's address and leaves the default route alone, and still writes the lease's
DNS servers. Any other value, or none, is today's behaviour.

A DHCP interface's static routes reach the script as `IF_ROUTE_1`, `IF_ROUTE_2`, … (no gaps), from
its stanza's `route_<n>` options, each `<destination> [via <gateway>] [metric <m>]` with parsed
addresses only. On `bound` and `renew` the script applies each after the lease's address and
default route, as `ip -4 route replace <value> dev <iface>`, so a route via a gateway the lease's
subnet reaches finds it; on `deconfig` it deletes each (`ip -4 route del <value> dev <iface>`, a
missing one ignored). A route that fails is logged and the others still apply. Until the script
does this, a DHCP interface's static routes are not set on OpenRC; a static or manual stanza sets
its own with `up` and `down` lines (section 3.4).

On OpenRC micad renders no link-local fallback: it is the script's to give. The hand-off: on
`leasefail` (udhcpc, started with `-b`, goes on asking in the background) the script starts
BusyBox `zcip` on the interface once, which claims and defends a `169.254.0.0/16` address with no
route beyond its subnet; on `bound` it stops that `zcip`, and the flush removes the address. Until
Base's script does this, an OpenRC port with no DHCP server has no IPv4 address.

At start micad logs where the device code comes from (`device code on the login prompt`, or
`device code present` for a `random` code, with its source, never the code, which a log kept or
forwarded off the device would carry) and writes it to `/run/mica/device-code.issue`, replaced
whole: `Device code: XXXX-XXXX-XXX` (for a `random` code, which is not shown, the line says to
run `sudo mica internal device-code` after login, `docs/factory-ap-key.md`), then a
`Console: <url>` line for each IPv4 address the device holds (the loopback and the container
engines' links left out, a link-local address kept) and one for `<hostname>.local`, as
`access.web` serves the console (section 4), then a blank line. micad reads the addresses again
every 5 s and rewrites the file when its text changes, so a lease or a link-local address reaches
the prompt within that. A device without a code gets only the console lines, and no file when
apid serves no network either. Base links `/etc/issue.d/50-mica-device-code.issue` to that
file, so agetty shows it under `/etc/issue` on the serial console and every local login prompt.

Failed services are read with mica-openrc's `/usr/lib/mica/mica-init failed`, the log with
its `logread` (`-b 0` for this boot, `-b -1` for the previous; a Base whose `logread` refuses
`-b` is read whole), and power goes through `openrc-shutdown`.

### 3.9 Containers

On a podman product every container is mica-containerd's (`micaoss/mica-podman`, README
*mica-containerd*); micad holds the declarations and hands them over. On a docker product nothing
is declared and micad is a client of dockerd (*On docker* below). A declaration is a **Compose
project**: one Compose file, held to the subset mica-containerd carries out, each service one
container named by its `container_name`, else `<project>-<service>-1`.

**Settings.** `container.enabled` is the switch; `container.projects.<project>` is the project's
Compose text, a string. A project name is 1 to 40 of `[a-z0-9_-]`, starting with a letter or a
digit (mica-containerd's rule); at most 32 projects, each at most 64 KiB, together at most 256
KiB. `container.projectDirs.<project>` is a project's directory, an absolute path: mica-containerd
resolves the project's relative host paths (`./data`, an `env_file`) in it, and a project without
one has `/mica/volumes/<project>/`. A directory of a project that is not declared is refused, and a
write that removes a project removes its directory. `container.json` holds `enabled` and
`projectDirs` and nothing else: one with any other key is a refused document of the `container`
subtree, and a write of `container` replaces it. Each project is its
own file, `/mica/config/container/<project>.yaml` (directory `0700`, files `0600`), written and
removed in the same undo journal as every other document. A file in that directory not named
`<project>.yaml` is ignored; one that cannot be read as UTF-8 text is a refused document of the
`container` subtree. A file changed by hand is read when micad starts.

**A write is checked.** A write that adds or changes a project, its text or its directory, runs
`mica-containerd compose check --project <project> [--project-dir <dir>] -` on its text: no daemon
is needed, so this works with containers off. A refusal is `InvalidArgs` naming the project and
every problem; a check that cannot run is a failed write. `CheckContainerProject` runs the same
check in the project's stored directory and answers its result whole, so a caller can show the
problems field by field; `CheckContainerProjectIn` runs it in a directory it is given.

**The reconciler.** Switched on, it enables and starts `mica-containerd`, waits for it to answer
(30 s), and declares the projects as one set, `PUT /v1/projects`
(`{"projects": {"<project>": "<text>"}}`, or `{"compose": "<text>", "projectDir": "<dir>"}` for
a project with a directory): every project, container and network the daemon
holds outside the set is removed. When this pass started the service, each container of every
project is then started (`POST /v1/containers/<name>/start`): a switch turned off stopped them,
and a stop holds until a start.

Switched off, while the service runs: every project's container (`GET /v1/projects`) is stopped
(`POST /v1/containers/<name>/stop`); once podman lists none of them running (60 s), the service
is stopped and disabled. The projects stay declared, in the settings and in the daemon's store;
turned on again, they are declared and started.

The applied state is `enabled`, `service`, `serviceState`, `declaredProjects` (names), the
daemon's answer (`projects`), `startedContainers` and `stoppedContainers`.

**Bus.** `GetContainers` answers `enabled`, `projects` (each name to its text), `projectDirs`,
`engine` (the daemon's `projects`, each with its `projectDir`, or unavailable with the reason) and
podman's `images`. `StartContainer`,
`StopContainer` and `RestartContainer` take `<project>` (every container of the project) or
`<project>/<service>`; a name the settings do not hold is refused before any call, and a
service's container is the one the daemon's `GET /v1/projects` names for it.
`CheckContainerProject(project, text)` and `CheckContainerProjectIn(project, text, project_dir)`
answer `{"ok": true, "containers": [<spec>...]}` or
`{"ok": false, "detail", "problems": [{"service", "field", "detail"}]}`.
`GetContainerLog(name, tail)` answers the last `tail` lines (1 to 1000) of
`<project>/<service>`, at most 256 KiB.

**On the device: `mica container`.** Root's, over the bus to micad, so it, the console
and the API change one set of declarations:

| Command | Does |
| --- | --- |
| `up [--project <project>] [--file <file\|->] [--project-dir <dir>]` | Checks the file, prints the problems and exits 1 when refused; otherwise stores it as the project with its directory and turns containers on |
| `down [--project <project>]` | Removes the project; its containers and network go, its directory and `/mica/volumes/<project>/` stay |
| `list` | Every project's containers: project, service, container, phase, health; `--json` prints `GetContainers` |
| `check [--project <project>] [--file <file\|->] [--project-dir <dir>]` | Checks a file without storing it: the containers it becomes, or the problems |
| `start`, `stop`, `restart <project>[/<service>]` | The verb on the project's every container, or on one |
| `logs <project>/<service> [--tail N]` | The last lines of its log (100 unless asked) |
| `status` | Whether containers are on (`container.enabled`); `--json` prints `{"enabled"}` |
| `on`, `off` | Writes `container.enabled` and waits for it; the projects stay declared |

`up`, `down` and `check` take docker compose's defaults. The file is the first of
`compose.yaml`, `compose.yml`, `docker-compose.yaml` and `docker-compose.yml` in the working
directory unless `--file` names one (`-` is stdin). The project directory is the file's directory
(the working directory for stdin) unless `--project-dir` names one. The project is `--project`, else the
file's top-level `name`, else the project directory's name in lower case with only `a-z`, `0-9`,
`_` and `-`, none of `_` and `-` leading; `down` takes the same name from the working directory.
So `cd /srv/bit-56-core && mica container up` declares project `bit-56-core`, its `./data` being
`/srv/bit-56-core/data`. `up` and `down` wait for the reconcile and report it; the exit codes are
`mica`'s (section 3.15).

**API.** `GET /api/v1/containers` is `GetContainers`. `PUT /api/v1/container-projects/{project}`
(`{"compose": "<text>"}`) declares or replaces a project, which keeps its directory; a refused file is 422 `compose_invalid`
with `problems` beside `message`. `DELETE /api/v1/container-projects/{project}` removes one.
`POST /api/v1/container-projects/{project}/check` checks a text without storing it.
`POST /api/v1/container-projects/{project}/{action}` and
`.../{project}/services/{service}/{action}` (`start`, `stop`, `restart`) are the verbs;
`GET .../{project}/services/{service}/logs?tail=` the log, `{"log"}`, scrubbed of secrets (200
lines unless asked). The console lists the projects with each service's state and verbs, and
edits a project's text with the check's problems beside it.

**On docker** (`CONTAINER_ENGINE=docker`) there is no mica-containerd, and micad is a client of
dockerd's API on `/run/docker.sock` (version 1.44, the oldest Docker 29 serves) and does nothing of
its own. Containers are made on the device with `docker` and `docker compose`; restart, boot start
and health are dockerd's, from each container's restart policy and health check.

- **The switch.** `container.enabled` turns Docker on and off, as on podman: on, the reconciler
  enables and starts `docker.service` (the OpenRC script `docker`, in the default runlevel) and
  waits 60 s for `/_ping`, and dockerd starts what its restart policies say; off, it stops and
  disables the service. Nothing is declared and no container is started or stopped by micad:
  dockerd runs with `live-restore` off (mica-docker), so stopping it stops its containers, as
  `systemctl stop docker` does, and the next start applies their restart policies.
- **Reads and verbs.** `GetContainers`, `mica container list` and the console list every container
  dockerd holds, as it reports it: a container compose made under its project and service (its
  labels), any other as the project and the service of its own name. The phase is dockerd's state
  (`created`, `running`, `paused`, `restarting`, `removing`, `exited`, `dead`); `health`,
  `restarts` and `exit_code` are dockerd's. `StartContainer`, `StopContainer` and
  `RestartContainer` take `<project>` (each of its containers) or `<project>/<service>`, and are
  dockerd's `start`, `stop` and `restart` (10 s before a kill); `GetContainerLog` is its `logs`.
- **No declarations.** A write that adds or changes `container.projects` or
  `container.projectDirs` is refused, and so are `CheckContainerProject(In)` and `mica container up`,
  `down` and `check`: they say to use docker compose.
- dockerd starts after micad, so a staged reset runs before it, and neither micad nor the boot's
  health waits for it: a dockerd that is late or absent is a container apply that fails and is
  retried, and the reads answer it unavailable.

`GetContainers` names the engine, `containerEngine`: `podman` or `docker`.

**A reset** of application data empties `projects` and `projectDirs` and clears `/mica/volumes/`
and `/mica/containers/` but its `networks` and `tmp`, which on docker is dockerd's storage.

### 3.10 The user's services

A user's own service -- a systemd unit or an OpenRC script, with its binaries on DATA (in
`/srv`, say) -- is declared in `services.units` and kept on DATA state by Base's `mica-unit`
(`mica-system-base:docs/floor-and-options.md`, *The user's own services*), which micad runs for
every change: one implementation of where it lives, how `[Install]` links it and how the init is
told. `mica-unit` stays on the device for a service micad does not manage.

**Settings.** `services.units.<name>` is `{"kind", "text", "conf"?, "enabled"}`, in
`/mica/config/services.json`. The name is the unit file's under systemd (`x.service`, `x.socket`,
`x.timer`, `x.path`, `x.target`, `x.mount`, `x.automount`, `x.swap`, a template `x@.service`; addressed quoted,
`services.units."x.service"`) and the script's under OpenRC (`[A-Za-z0-9._-]`, at most 64, no
leading `.`). `kind` is the init it is for, `systemd` or `openrc`; `text` the unit file or the
openrc-run script (its first line `#!/sbin/openrc-run`); `conf` the script's `conf.d` file
(OpenRC only); `enabled` whether it starts at boot. At most 32 services, each text at most 64
KiB, a conf at most 16 KiB, together at most 256 KiB. An enabled systemd unit needs `WantedBy=`,
`RequiredBy=` or `Alias=` in `[Install]`; a template is not enabled. A write that adds or changes
a service is refused when its `kind` is not the product's init, when the root ships its name or
one of its `Alias=` names (`/etc/systemd/system`, `/usr/lib/systemd/system`,
`/lib/systemd/system`; `/etc/init.d`), or when the root has no `/usr/lib/mica/mica-unit`.

**The reconciler** (after micad is ready, as every reconciler that starts a service):

- A service whose text differs from the installed file is installed (`mica-unit install`, and
  `install --conf` for a changed conf), from a fresh `0700` directory under `/run/mica`.
- Its links follow `enabled` (`mica-unit enable` and `disable`); a changed unit file of an
  enabled systemd service is linked again, for its `[Install]` may name other targets.
- It is started when it becomes enabled and stopped when it stops being so, against the record of
  what micad applied, `/var/lib/mica/services-applied.json`; an enabled service whose text or
  conf changed is restarted. A reconcile that changes nothing about a service does nothing to it:
  the init starts what is enabled at boot (systemd after the bind of
  `/usr/local/lib/systemd/system`, OpenRC through `mica-local`), a oneshot is not run again by an
  unrelated write, and a service a timer runs is not stopped.
- A service the record names and the settings no longer declare is stopped and removed
  (`mica-unit remove`). Only those: a service put there with `mica-unit` by hand stays. Declaring
  the name of one takes it over.
- A service declared for the other init (a restored or pushed document) is stored and not applied,
  and reported in `refused`.
- One that fails is named in the reconcile's error, and the others still apply.

The applied state is `available`, each applied service's `enabled` (and `error`), and `refused`.

**Bus.** `GetUnits` answers `init`, `available` (the root has `mica-unit`) and `units`: each
service declared or in `mica-unit`'s directory, with `declared`, `managed` (declared for this
init), `installed`, `enabled` (linked), the init's `active` state and, for one of the other init,
`refused`. `StartUnit`, `StopUnit` and `RestartUnit` take an installed service, managed or not,
through systemd's manager or `rc-service`; what they do lasts until the next boot or the next
change of `enabled`. `GetUnitLog` answers its newest lines as `GetLog` answers a service's: the
journal of the unit under systemd, and under OpenRC the RAM log's lines tagged with the script's
name, which is what the script sends to syslog. A name that is not installed is `InvalidArgs`.

**On the device: `mica unit`.** Root's, over the bus to micad, like `mica container`:

| Command | Does |
| --- | --- |
| `install <file\|-> [--name <name>] [--conf <file>] [--enable]` | Stores the file as a service named after it (`-` reads stdin and needs `--name`), with a conf on OpenRC; `--enable` enables it, and one already enabled stays so |
| `enable`, `disable <name>` | Enables it, which starts it; disables it, which stops it |
| `remove <name>` | Stops it and deletes it |
| `start`, `stop`, `restart <name>` | The verb, now, on any installed service |
| `list` | Every service: whether it is enabled, the init's state, and whether micad or a hand manages it; `--json` prints `GetUnits` |
| `logs <name> [--tail N]` | Its newest lines (200 unless asked) |
| `fstab check [<file>]` | OpenRC only: Base's `/usr/lib/mica/mica-unit fstab check`, on `/usr/local/etc/fstab` or `<file>`, its output and exit status as they are (0 accepted, 1 refused, 2 misused); under systemd a misuse (exit 2), the mounts being units |

Under systemd a name without a unit type is a `.service`. The writes wait for the reconcile and
report it; the exit codes are `mica`'s (section 3.15).

**API.** `GET /api/v1/units` is `GetUnits`. `PUT /api/v1/units/{name}`
(`{"kind", "text", "conf"?, "enabled"}`) declares or replaces a service, `DELETE` removes one;
`POST /api/v1/units/{name}/{action}` (`start`, `stop`, `restart`) is a verb, and
`GET /api/v1/units/{name}/logs` the log, each line scrubbed of secrets.

**Service accounts.** A service may run as an account of its own. Base's
`/usr/lib/mica/mica-accounts add <name> <uid> [<gid>]` (uids and gids 30000 to 39999) names one;
the accounts are kept in DATA/state `accounts` and bound over `/etc/passwd` and `/etc/group`, and
the unit names its account (`User=`, `command_user`). micad neither adds nor removes one.

**A reset** of application data empties `services.units` and clears the directories
`mica-unit` keeps them in, DATA/state `systemd-units` and `openrc-local`, and the service
accounts in `accounts`, which `mica-accounts build` then rebuilds without them.

### 3.11 The board's interfaces

The board package may ship `/usr/share/mica/board/interfaces.json`, the physical ports the
product has:

```json
{
  "version": 1,
  "interfaces": [
    { "name": "eth0", "kind": "ethernet", "label": "LAN1", "speedMbps": 1000 },
    { "name": "eth1", "kind": "ethernet", "label": "LAN2", "role": "internal" },
    { "name": "wlan0", "kind": "wifi", "label": "Wi-Fi", "ap": true, "bands": ["2.4", "5"] },
    { "name": "can0", "kind": "can", "label": "CAN", "fd": true }
  ]
}
```

A generic board ships `{"version": 1, "discover": true}`, which behaves as a root without the
file: the ports are what the kernel lists. Unknown members and versions are refused; a refused
file is logged and the device discovers.

- `name`: the kernel name, unique. Names are matched as they are, so a board whose names are not
  stable makes them stable in the image and declares the final one.
- `kind`: `ethernet`, `wifi` or `can`.
- `label`: 1 to 16 characters, shown beside the kernel name; not editable.
- The array's order is the order the console lists the ports in.
- `role` (`ethernet`, `wifi`): `uplink`, the default, or `internal`. It is the default of the
  port's `internet` (section 3.3): an internal port's entry without `internet` renders as
  `internet: false`, as does the port with no entry, until its entry sets `internet: true`. The
  device refuses a gateway only on an explicit `internet: false`; the console treats the role
  as the switch's starting position and asks for it on before it takes a gateway.
- Capabilities, each optional, absent meaning not known: `speedMbps` (`ethernet`), `ap` and
  `bands` (`wifi`, of `2.4`, `5`, `6`), `fd` (`can`). The console offers no access point on a
  radio with `ap: false` and offers the channels of the declared bands only.
- `hidden: true`: a port the product does not expose. It is not listed and gets no unit or
  stanza of micad's own unless the tree has an entry for it.

At start micad logs each declared port the kernel does not list and each physical link
(`/sys/class/net/<name>/device`) the board does not declare. The console lists declared ports
first, in order and with their label, an absent one as 未检测到, and tags a physical link the
board does not declare 未声明; it is still managed. `mica internal board check <file>` reads a file with
the same parser, for a build to verify the file it ships.

### 3.12 LAN discovery: mDNS

micad answers mDNS itself, on either init, with no avahi and no D-Bus: a responder on mdns-sd
(its own thread). It publishes on every interface that has an address, the access point's
included and whatever its `internet` or board role, but not on the loopback, the container
engines' links (`veth`, `podman`, `cni-`, `docker`, `dummy`), WireGuard (`wg`) or CAN:

- `<hostname>.local`, A and AAAA, with the addresses of the interface a query arrives on,
  link-local ones included.
- `_mica._tcp`, instance `<hostname>`, on the console's port (0 when apid serves no network),
  TXT `txtvers=1`, `product=<PRODUCT>` and `hostname=<hostname>`. Nothing else: no version, no
  claim state, no device code, no key.
- The console while `access.web.mode` is `network`: `_https._tcp` on `httpsPort` with HTTPS on,
  else `_http._tcp` on `httpPort`, instance `<hostname>`, TXT `path=/`.

SSH is never announced, over mDNS or SSDP.

**Scripts** add services of their own, after the built-in ones. A drop-in file
`<name>.json`, `<name>` 1 to 32 of `[a-z0-9-]` starting with a letter or digit, lies in
`/usr/share/mica/mdns.d/` (the image's) or `/run/mica/mdns.d/` (the running system's, gone at
reboot); a runtime file replaces the image's of the same name, and must be root's regular file
and writable by root alone, else it is refused:

```json
{"version": 1, "services": [
  {"instance": "Grafana", "type": "_http._tcp", "port": 3000, "txt": {"path": "/dashboards"}}
]}
```

`instance` is the hostname when absent, at most 63 bytes, no dot and no control character;
`type` is `_<name>._tcp` or `_<name>._udp`, `<name>` an RFC 6335 service name of at most 15
characters, never `_mica._tcp`; `port` is 1 to 65535; `txt` has at most 16 keys of printable
ASCII without `=`, each `key=value` at most 255 bytes and the record at most 1300. A file has at
most 8 services, 64 KiB, and no other key; one that breaks a rule is refused whole and named in
the live state and the log, and the others stay. A service whose name (`<instance>.<type>`) is
published already, by the device or an earlier source, is refused, as is any past 64 published services in all. micad watches
`/run/mica/mdns.d` with inotify and re-applies within a second of a change, at most once a
second, and reads the drop-ins again every 10 s.

`mica mdns status|list` show the switch, its source, the `.local` name and every service with its
source (`built-in`, `image:<name>`, `runtime:<name>`), and what is refused; `mica
mdns on|off` write `access.mdns.enabled` and wait for it; `mica mdns add <name> --type <type>
--port <port> [--instance <label>] [--txt KEY=VALUE]...` writes the runtime file `<name>.json`
whole, and `mica mdns remove <name>` removes it.

A change sends goodbyes for what went and announces what came; a new hostname withdraws every
record and publishes them under the new name. The responder answers only a query whose source
is in a subnet of the interface it arrived on, or link-local (RFC 6762 section 11), so a query
routed in from elsewhere, spoofed or not, gets nothing; it multicasts a record at most once a
second per interface (section 6) and answers at most 50 legacy unicast queries a second. Nothing
heard on one interface is repeated on another. mdns-sd is pinned to `micaoss/mdns-sd` for the
source check and the cap until a release carries them (keepsimple1/mdns-sd#532).

`access.mdns.enabled` switches it; absent, the product's `MDNS=` line decides (section 3.2), on
when the product says nothing. Off, there is no socket at all: nothing is announced and nothing
answered; drop-ins are kept, and listed as not published. resolved's mDNS stays
off on systemd (section 3.4), so one responder holds the port. The live state (`mdns`) names
whether it runs, why (`setting` or `product`), the `.local` name, every service with its source
and whether it is published, and the refused sources with the reason.

### 3.13 LAN discovery: SSDP

micad also answers UPnP discovery, so the device shows in a computer's network view: a responder
of its own on `239.255.255.250:1900`, IPv4 only, on the interfaces mDNS serves (section 3.12).
It announces one root device, type `urn:micaos:device:mica:1`, under three targets
(`upnp:rootdevice`, its UUID, its type): `ssdp:alive` twice at start, on each new address, on a
new hostname or HTTP port (after a `ssdp:byebye` for the old one, with the next `BOOTID.UPNP.ORG`)
and every 900 s with `max-age=1800`, and `ssdp:byebye` when it stops. It answers an M-SEARCH for
`ssdp:all` (three answers), `upnp:rootdevice`, its type or its UUID, unicast and at once, and only
when the searcher is in a subnet of the interface the search arrived on; anything else is
dropped, so it neither reflects nor answers a spoofed source elsewhere. It answers at most 2
searches a second from one searcher and 20 in all, each answer under 400 bytes; nothing heard on
one interface is sent on another.

`LOCATION` is `http://<the interface's address>:<httpPort>/ssdp/device.xml`, which apid serves
without a credential, on the HTTP listener even with HTTPS on: `friendlyName` the hostname,
`manufacturer` Mica, `modelName` the product, `serialNumber` and `UDN` each an HMAC-SHA256 of
its own label under the machine id (neither the id nor the device code), `presentationURL` the
console on the address asked, and no services. It is 404 while the responder does not run.

`access.ssdp.enabled` switches it; absent, the product's `SSDP=` line decides (section 3.2), on
when the product says nothing. It runs only while it is on and apid serves the network
(`access.web.mode`), and on a device with a machine id; otherwise there is no socket. `mica ssdp
status` shows the switch, its source, whether it runs and why not, and what it announces; `mica
ssdp on|off` write the switch and wait for it. The live state (`ssdp`) carries the same, and the
description's fields.

### 3.14 Cloud administrators

On a cloud product, `mica-gce-agent` makes an account for each SSH user the cloud's metadata
names (Base's `mica-accounts add-login`) and adds it to Base's group `mica-admins` with
`--admin`. The grant is not the group but its sudo rule, and micad alone renders it:
`/run/mica/sudoers.d/50-mica-admins`, `%mica-admins ALL=(ALL:ALL) NOPASSWD: ALL`, `0440`, which
Base's `/etc/sudoers.d/mica-admins` includes (`@includedir /run/mica/sudoers.d`). The switch is
`access.cloudAdmins.enabled`; absent, the product's `CLOUD_ADMINS=` line decides (section 3.2),
off when it names none. On renders the rule; off removes it, so membership grants nothing from
then on, without the agent and without emptying the group; a shell already root stays root until
it ends. `/run/mica/cloud-admins`, `on` or `off` (`0644`), says which to the agent, which passes
`--admin` only while it reads `on`; the rule is written before it says `on` and removed before it
says `off`. Both are rendered at every start, since `/run` is memory. The live state
(`cloudAdmins`) is `{enabled, source, productDefault}`, `source` being `setting` or `product`; the console shows the switch while the product grants or the setting is set. The switch is
written through `PUT /api/v1/settings/access.cloudAdmins.enabled`, and the console's Access page
shows it, read from `GET /api/v1/state/cloudAdmins`.

### 3.15 The operator's command: `mica`

`/usr/bin/mica`, a link to `micad`, is the one command for root on the device. Its verbs are full
words, with no short forms or aliases; `mica help` lists them, and `mica help <verb>` or `mica
<verb> help` gives one's usage. A verb asks where the rule it applies lives. What micad decides is
asked over the system bus, so it works whatever `access.web.mode` says. What apid decides -- the
credentials, and the settings the API writes -- is asked on apid's local socket (section 4), as
an API call: apid checks it and audits it with the source `local uid 0`. Root on the device is
asked for no device code, no current administrator password and, for the factory reset, no
administrator password. With apid off (`access.web.mode` `off`) those verbs exit 3 and say that
`mica web local` serves the local socket alone.

| Verb | Does |
| --- | --- |
| `setup [--hostname NAME] [--password-file FILE]` | `POST /api/v1/setup`: the administrator password, asked twice on the terminal; no device code |
| `password set [--password-file FILE]` | `POST /api/v1/actions/change-password` `{newPassword}`: a new administrator password, asked twice on the terminal, without the current one |
| `root-password [--password-file FILE]` | `POST /api/v1/actions/transient-root-password`, waiting for its task |
| `ssh status`, `ssh on\|off`, `ssh keys list`, `ssh keys add <file\|->`, `ssh keys remove <fingerprint>` | `access.ssh.enabled`; `/api/v1/ssh/authorized-keys` |
| `tokens list`, `tokens create <name>`, `tokens revoke <id>` | `/api/v1/tokens`; `create` prints the token, once |
| `get <path>` | `GET /api/v1/settings/<path>`, secrets redacted |
| `set <path> <value>` | `PUT /api/v1/settings/<path>`, waiting for its task. The value is typed by the setting: a string takes the argument as it is (`mica set hostname 1234` is the string `"1234"`), a switch `true` or `false` only, a number a number, a list or an object JSON; `logging.persistent`, `logging.maxSizeKiB` and `logging.remote` also take `null`. A path the API does not write is typed by its current value and refused by the API; an absent one is refused with its name |
| `hostname [NAME]` | `hostname`, read or written |
| `time`, `time zone [ZONE]`, `time zones`, `time servers [SERVER...]` | `GET /api/v1/time/status`; `time.timezone`; `GET /api/v1/time/zones`; `time.ntp.servers` |
| `network`, `network show <interface>` | `GET /api/v1/network/status`: a table of each interface's state, `INTERNET` (its reachability check's verdict: `up`, `down`, `checking`, `no route`, `blocked`, or `-` with no check) and addresses, `*` on the uplink that carries the traffic; or one in full, with its metric, its check, its counters and the last round's answers (`--json` adds the uplink's entry as `uplink`) |
| `wifi`, `wifi scan`, `wifi on\|off`, `wifi add <ssid> [--password-file FILE] [--open] [--hidden]`, `wifi remove <ssid>` | `/api/v1/wifi/client`, its scan and its networks; `wifi.client.enabled` |
| `status` | The board, the running system and the update state, uptime, the interfaces and their addresses, time synchronization and DATA's use: `GetSystemInfo`, `GetUpdateState`, `GetNetworkState`, `GetTimeStatus`, `GetStorageStatus`; one that fails is shown as unavailable |
| `update` | Section 3.7 |
| `container` | Section 3.9 |
| `unit` | Section 3.10 |
| `web` | Section 4 |
| `mdns`, `ssdp` | Sections 3.12, 3.13 |
| `reboot`, `poweroff` | `Reboot`, `PowerOff` |
| `factory-reset [--yes]` | `FactoryReset` without the password (section 3.7), once the hostname or `factory-reset` is typed, or with `--yes` |
| `doctor` | The diagnostic snapshot (section 4) |
| `help` | The verbs, or one's usage |

`mica internal device-code` and `mica internal board check` are
the build's and the factory's tools (`docs/factory-ap-key.md`, section 3.11); `mica help` does not
list them. `micad` itself runs only `micad daemon` and `micad apid`, as their units do, and
`--version`; any other word exits 2 and names the `mica` verb.

**Secrets.** A password or a network key is never an argument: it is asked for on
the terminal with the echo off (a new one twice), or read from the file a `--…-file` flag names,
`-` being standard input, its one line the secret.

**`--json`.** A verb that reads (`status`, `update status`, `container list|status`, `unit
list`, `web status`, `mdns status|list`, `ssdp status`, `ssh status`, `ssh keys list`, `tokens
list|create`, `get`, `hostname`, `time`, `time zone|zones|servers`, `network`, `wifi`, `wifi
scan`) prints its answer as JSON on stdout instead of lines; `status --json` is one object,
`system`, `update`, `network`, `time` and `storage`, a member that failed being `{"error"}`. On a
failure stdout is empty and stderr is one object, `{"error": {"code", "message"}}`, `code` being
the API's error code, the refusal's, or the bus error's last part. `--json` on a verb that reads
nothing is a misuse.

**Exit codes.** 0 done; 1 refused or failed; 2 misused (an unknown verb, a short form, a missing
or extra argument); 3 micad or apid not reached (no system bus, micad not on it, no reply, apid's
socket not answering or apid off, the API's 503 and 504); 4 a wrong or missing password, or
the backoff after one (`wrong_password`, `password_incorrect`, `password_required`,
`login_throttled`).

## 4. mica-apid

The same executable as micad, run as `mica-apid` or `micad apid`: the API and the console. It holds
no configuration of its own; every read and change goes through micad.

`access.web.mode` decides who reaches it, and `GET /meta` reports it as `webMode`:

| Mode | apid | Serves |
| --- | --- | --- |
| `network` (default) | Running | The listeners below and the local socket |
| `local` | Running | The local socket alone: root on the device |
| `off` | Not running | Nothing |

Out of `network` there is no console, no HTTP API, no setup page on the access point and no
bearer token in use; micad and what it drives (the health gate, updates, SSH, MQTT, BLE
provisioning, the `micad` commands, the user's services) are unchanged. A device may
run with no API at all, managed by its own services or its fleet. The way back is `mica web network` as
root on the device (over SSH when it is on), a provisioning document, or a reset. The console's
access page sets the mode: it asks once, naming that command, and once the write is accepted it gives way to a screen that says the API has left the network and
how to bring it back, and makes no further request.

On the device, root's commands work in every mode, over the bus to micad: `mica web status`
names the mode and the listeners, `mica web network|local|off` sets the mode and waits for it to
apply, and `mica doctor` collects the diagnostic snapshot
`POST /api/v1/diagnostics/snapshots` makes, into the same store, and prints its path.

Under `network` apid listens where `access.web` says (`GET`/`PUT /api/v1/web`, the console's
access page), read at start from `/run/mica/apid.json`: by default plain HTTP on 8080 and no HTTPS,
so it takes neither 80 nor 443 from another service. With `httpsEnabled` it serves HTTPS on
`httpsPort` (default 8443) with its self-signed identity and the HTTP port only redirects there:
every request but the SSDP description answers `308 Permanent Redirect`, whose `Location` is
`https://` the request's host (its port dropped), `:<httpsPort>` unless that is 443, and the
same path and query, so a client repeats the method and body there;
the session cookie is `Secure` exactly then. A port another enabled listener (SSH, MQTT) holds is
refused; out of `network` the ports hold none. A change restarts apid on the new listeners, or
stops it. `mica-apid --healthcheck` asks `/healthz` on the local socket, and passes without
asking when the mode is `off`.

The HTTPS identity is `identity.pem` in the state directory, the chain and its key in one 0600
file, generated self-signed (`mica`, `localhost`, `127.0.0.1`) the first time HTTPS serves.
`/api/v1/web/certificate` describes it (never the key) and replaces it with an uploaded chain and
key, which must match and be inside their validity; `.../certificate/generate` replaces it with a
fresh self-signed one for the names and days given. Either takes effect on the next connection,
with no restart. A configuration reset removes it.

| Variable | Default | Meaning |
| --- | --- | --- |
| `APID_LISTENERS_FILE` | `/run/mica/apid.json` | The rendered `access.web` |
| `APID_HTTPS_ADDR` | unset | Overrides the file: HTTPS on this address |
| `APID_HTTP_ADDR` | unset | Overrides the file: HTTP on this address |
| `APID_STATE_DIR` | `/var/lib/mica/apid` | TLS identity, session key, login backoff, audit ring |
| `APID_BUS` | `system` | The bus micad is on |
| `APID_UI_DIR` | `/usr/share/mica-apid/ui` | The built-in console served at `/_ui/` |
| `APID_LOCAL_SOCKET` | `/run/mica/apid.sock` | The API for services on the device |

`--version`, `--openapi` (the committed `crates/mica-apid/openapi.json`, which the gate holds to
the handlers) and `--healthcheck` (for the boot health gate) answer without starting a daemon.

**URL space.** `/api/v1/...` is the API; `/api/versions` lists the versions served; `/healthz` is
liveness; `/ssdp/device.xml` the UPnP description (section 3.13); `/_ui/` is the built-in console
from `mica-apid-ui` (404 without the package); `/` is the active custom console bundle or a
redirect to `/_ui/`.

**The API**, by group: session, setup and password; API tokens; settings, state and tasks;
network, Wi-Fi, containers, the user's services (`/units`, section 3.10), Bluetooth, MQTT, SSH keys and LAN discovery (`/mdns`, `/ssdp`); observation (time, storage, system
information, the integrity card at `/system/integrity` (checks derived from the system information, the
update state and the storage status, read again on each request and never verified again), telemetry, service logs at `/system/logs/{source}` (`?boot=previous` for the boot
before this one), network status, health, meta);
actions (reboot, power off, transient root password, WireGuard key rotation); updates (check,
fetch, import of an uploaded `.micaupd` or of one on external media, install, install of the newest release, confirm, reject, rollback (refused when the target is no longer the
`expectedTarget` the caller confirmed; micad records the target in `/var/lib/mica/update/rollback.json`
with the boot it was staged in, and the first update-state read of the next boot reports in
`lastRollback`, for that boot only, whether the booted deployment is the target), reboot override,
policy); provisioning status and claim; credential recovery and reset; the factory reset;
diagnostic snapshots; console bundles. `GET /meta` lists the product's features, and the console hides what is absent.
`GET /api/v1/storage/media` answers `supported` false on a device whose kernel offers no host
for external media -- no USB host controller (`usbN` in `/sys/bus/usb/devices`) and no MMC host
that is empty or holds an SD card (one holding eMMC or an SDIO radio does not count) -- as on
ssd202d: it lists none, an unmount or eject answers 404, and the console offers neither the
storage page's media nor the manual update's archives. Elsewhere it is true, and it lists the external media plugged in now, one item per volume (every
partition of each device, supported or not, grouped by `deviceId`): USB mass storage, and SD cards
(an MMC card of type `SD`; soldered eMMC is never listed). The disks under the devices mounted at
`/`, `/mnt/system`, `/mnt/data` and `/boot` (through any device-mapper mapping) are the device's
own and never listed, whatever their labels. micad reads sysfs and mountinfo on each request, so
hotplug needs no udev or mdev. `id` and `deviceId` are hashes of the boot id and the kernel's
`diskseq` for the attachment, so a device plugged again gets new ones. The filesystem (`vfat`,
`exfat`, `ext2`, `ext3`, `ext4`, `ntfs`, `unknown`) and label come from the superblock, read only;
the label is display text (control characters dropped, at most 64 characters). Each read also
reconciles micad's mounts under one lock: a supported volume (vfat, exFAT, ext2/3/4 through the
ext4 driver) that is clean and that nothing else mounts is mounted at `/run/mica/media/<id>` (on
systemd by PID 1, as the transient unit `run-mica-media-<id>.mount` bound to the device's unit,
so the mount reaches the host and every service's namespace; on OpenRC by micad) with
`ro,nosuid,nodev,noexec` (`noload` for ext, so no journal is replayed; `utf8` and root-owned files
for FAT and exFAT) and reported `mounted_readonly` with `availableBytes`; one whose superblock
says it needs repair (an ext journal to replay or recorded errors, a FAT or exFAT dirty flag) is
`failed` (`needs_repair`) and left alone, as is one whose mount fails (`mount_failed`); the
mount of a volume that is gone is detached (on systemd its unit stops with the device's). The other states are `unmounted`, `detected` with
`busy` (a mount outside `/run/mica/media`, `mounted_outside_mica`), `unsupported`
(`filesystem_unsupported`, or `filesystem_not_in_kernel` when `/proc/filesystems` lacks its
driver), `failed` (`unreadable`) and `removed` (gone since the last read, listed once).
`POST /api/v1/storage/media/{id}/unmount` unmounts that volume only, without forcing (409
`media_busy` while a file is open on it, 404 `media_not_found` for an id no volume has now), and
it stays unmounted while it is plugged in; it does not make the device safe to unplug.
`POST /api/v1/storage/media/devices/{deviceId}/eject` prepares the whole device for unplugging:
it refuses (409 `media_device_busy`, `params.items` the device's volumes with each `reason`) while
a volume or the disk is mounted outside `/run/mica/media` (`mounted_outside_mica`), mounted in
another mount namespace (`mounted_in_other_namespace`), held by a mapping (`used_by_mapping`),
open as a device node (`open_by_process`) or has a file open (`open_files`); otherwise it
unmounts MICA's mounts without forcing, checks again that no namespace keeps a copy, and reports
every volume `ejected` until the device is unplugged (404 `media_device_not_found` for a device id
no device has now). The device is not powered off. Nothing on a medium is checked or written.
The console's storage page lists the media by device, reading the list every 5 s while it is open,
with an unmount action per mounted volume and an eject action per device.
`GET /api/v1/update/media` (`?mediaId=` for one volume) lists the update archives on the volumes
micad mounted: regular `*.micaupd` files at a volume's root and in its `mica-updates/` directory,
not recursively, read through directory descriptors that never follow a symbolic link, at most
100 per volume in name order (`truncated` names a volume with more, `unreadable` one that could
not be read). Each has an opaque `id` bound to the volume, the file, its size and its change time,
its `name` for display, `sizeBytes`, and `importable` false (`archive_too_large`) above the upload
limit; nothing is opened or verified to list it. `POST /api/v1/update/media/import`
(`{mediaId, candidateId}`) opens the file again the same way, refuses one that is not the file
listed (409 `media_candidate_changed`) or a volume not mounted now (404 `media_removed`, also when
a read fails during the copy), and copies it into the update uploads with the upload's own staging:
the same size limit and magic check, then micad's `ImportUpdate`, so the signature, product and
anti-rollback checks run on the copied bytes as for an upload; every refusal removes the copy.
The file is open during the copy, so the volume cannot be unmounted or ejected meanwhile. The
answer is 202 and the import's outcome is in the update state; nothing is installed. The
console's manual update section lists the archives (every 5 s while open) with an import action.
`GET /api/v1/time/zones` lists the zones the device's tzdata offers (`UTC`, then `zone1970.tab`'s
installed zones, with the tzdata release) and whether the stored `time.timezone` is installed and
listed; the console's timezone picker searches it by city, region, IANA name or the offset the
browser computes for now, and still writes the zone as the setting.
`GET /api/v1/system/support-info` is the support summary: board, kernel, product and component
versions, the running deployment, uptime, the stored zone and synchronization, the integrity
items' states, DATA's readiness and space, and the last update failure's code. Every member is
picked by name from micad's answers, so the machine id, host name, network names and addresses,
device and claim codes, credentials, logs and settings are not in it; a section whose source
failed is `{available: false, reason}`, and text values are single lines. It is served as the
attachment `mica-support-<UTC time>.json`; the console's Information, Diagnostics and Help tabs copy it
as labelled lines or download it, and the device sends it nowhere. System → Help also carries
local troubleshooting guides (a failed update check, a failed offline import, an
unsynchronized clock, a WireGuard tunnel with a handshake and no traffic), each linking to where
the fix is made, and links the product's online documentation in the console's language when the product names it
(`DOCS_URL`, `DOCS_URL_EN`, 3.2).
`PUT /api/v1/settings/{path}` (and `PATCH /api/v1/settings`) writes `logging.persistent` (`true`,
`false`, or `null` for the product's default), `logging.maxSizeKiB` (a number of KiB or `null`)
and `logging.remote` (the collector object), each checked as micad checks it before the write.
The console's System → Diagnostics tab reads a service log of this boot or the previous one, and
its Logging section sets the three; forwarding carries the fixed warning that logs leave
unencrypted and unredacted, for a collector reached through WireGuard/VPN only, and offers TCP
only on systemd.
`PUT /api/v1/network/{iface}` takes a CAN entry like any other, and the console's network page
edits a CAN interface's bit rate, restart delay, CAN FD and data bit rate. Its routes tab shows
the main table's IPv4 routes and edits every interface's `routes` in one list (destination,
optional gateway, interface, metric), staged with the other network changes; it refuses a
`0.0.0.0/0` route, as the default route follows each interface's gateway, and an interface's own
page lists its routes read-only. An interface's page edits its reachability check (`probe`,
section 3.3) while the interface may carry the default route: switched on, it fills in
`1.1.1.1` and `8.8.8.8` by TCP on port 53, which the operator may change, remove or add
`gateway` to, and says that the device will contact them from the interface every interval;
it shows the four numbers with the time to switch over and back and the cost a day. The page
shows the check's verdict, whether the interface carries the traffic, a failover in progress
and the last round's answers; the interface cards and the overview's uplink strip show the
verdict. The Wi-Fi tab does the same for the radio's station addressing: the same editor in its
configuration, written with the addressing through `PUT /api/v1/wifi`, and the check's status
beside the radio's state. `GET /api/v1/network/status` carries `uplinks` (schema `UplinksStatus`). A network
write that
removes a WireGuard tunnel records `wireguard-delete` `accepted` in the audit ring, once per
tunnel and without its name. A write is refused `port_in_use` when a tunnel's listen port is
another tunnel's or, for a new or changed port, held by a userspace UDP socket on the device
(`/proc/net/udp`, `udp6`, read by micad when the write lands; a WireGuard device's own kernel
socket is not one). `GET
/api/v1/network/wireguard/defaults` answers the first free `wg<N>`, `10.<N>.0.1/24` (then
`172.16.<N>.1/24`) and listen port from 51821, past declared and observed names and subnets,
peers' allowed IPs, observed routes and held ports, and the held ports themselves.
A write that changes a peer (a new peer, or other allowed IPs or another endpoint, or a new tunnel
address) is held to the peers' route rules in micad, on every path that writes the network,
and refused `settings_rejected` with the rule's code first in the message:
`wireguard_default_route_unsupported` (a `/0`), `wireguard_prefix_invalid` (loopback, multicast,
link-local, unspecified, broadcast), `wireguard_address_missing` (no tunnel address of the
prefix's family), `wireguard_peer_prefix_conflict` (the same prefix on another peer of the
tunnel; a longer one is allowed), `wireguard_route_conflict` (overlapping another tunnel's
prefix, inside another entry's subnet, or equal to another entry's route) and
`wireguard_endpoint_route_loop` (a numeric endpoint a tunnel prefix would carry; a host name is
networkd's to resolve). A peer the write leaves as it is keeps running as stored, a `/0` one
included.
A tunnel's peers are listed, added, edited in place (`PUT /api/v1/network/{iface}/peers/{publicKey}`;
the key is the URL's, an absent pre-shared key keeps the stored one and `null` removes it) and
removed under `/api/v1/network/{iface}/peers`, each write applied before it answers. The
listing's `ETag` is the network version: an add or an edit names it as `baseVersion` and a
removal as `If-Match`, and a map changed since is refused `version_conflict`; a write naming no
version writes whatever is stored.
Each listed peer also carries what the kernel reports, joined by key over generic netlink:
`latestHandshake`, `rxBytes`, `txBytes`, `operationalState` (`pending_endpoint_resolution` while
a configured endpoint has no kernel endpoint, a host name networkd has not resolved;
`endpoint_route_loop` when the kernel's endpoint lies inside a prefix any of the tunnel's peers
routes; `ready` otherwise, a peer with no endpoint included), and `routesReady` with
`unroutedIps`, the allowed IPs whose network address the kernel (an `RTM_GETROUTE` per prefix,
IPv4 and IPv6) does not send out of the tunnel; all `null` when the tunnel could not be asked.
The console edits a peer in place and shows its state beside its handshake. It keeps the peer listing's `ETag` and names it on every peer write (`baseVersion` on add and edit, `If-Match` on removal); a `409` `version_conflict` is shown and the listing reloaded.

**LAN discovery** (sections 3.12 and 3.13). `GET /api/v1/mdns` answers the `mdns` live state as
`{available, state?, error?}`: the switch, its source, the `.local` name, every service with its
source and whether it is published, and the refused files and entries; `available` is false, with
the reason, while micad has reported none or its last apply failed. `GET /api/v1/ssdp` answers
the `ssdp` live state the same way, and `/ssdp/device.xml`, outside `/api`, the UPnP description.
`access.mdns.enabled` and `access.ssdp.enabled` are written through `PUT
/api/v1/settings/...`. The overview's "LAN discovery" card ("局域网发现") shows both switches,
which read the effective state, and the mDNS services, read-only.

**Authentication.** Until an admin password exists, `POST /setup` sets it. On a device with a
device code a network caller's body carries the code as `deviceCode` (dashes, spaces and case
ignored); root on the local socket is asked for none, on any product, holding the device already.
The code is
the claimer's proof of holding the device, which reaching its console is not once BLE
provisioning has put an unclaimed device on a network. The code is on the label and on the
device's own console, the login prompt (section 3.8), and `mica internal device-code` prints it. A missing one is 422
at `deviceCode`, a wrong one 403 `device_code_incorrect` and counts in the login backoff (429
`login_throttled`, at most 300 s). A device that declares a `random` code and cannot read it
is not claimed: 503 `device_code_unavailable`. A device without a code is claimed without one, and so is one whose
product says `CLAIM_DEVICE_CODE=off` (section 3.2): its claim ignores a `deviceCode` sent anyway.
`GET /api/v1/session` in setup carries `deviceCode`, `required` or `off`, and the setup page asks
for the code only when it is `required`. `apPsk`, the
user's access-point key, is written with the claim as `wifi.ap.psk`. A claimed device runs its
access point only on that key, so without it the access point stops at the claim; a caller on the
access point's subnet while it is on must send it (422 `ap_key_required`), and `GET
/api/v1/session` in setup carries `apPsk`, `required` or `optional`, while the access point is on
(`docs/factory-ap-key.md`). Neither the key nor the password reaches a log line or the audit
ring. The claim writes nothing else under `wifi`; `docs/provisioning-flow.md` follows a device
from first boot through BLE to the claim. Browsers exchange the
password for an HMAC-signed, HttpOnly session cookie and send the session's CSRF token on every
mutation; automation uses bearer tokens `mica_<id>_<secret>`, stored as digests. Passwords are
argon2id, failed logins back off persistently, and security-relevant actions go to an audit ring.
`POST /api/v1/actions/change-password` `{currentPassword, newPassword}` asks for the current
password: a missing one is 422 at `currentPassword`, a wrong one 403 `wrong_password` and counts
in the same backoff as a failed login (429 `login_throttled` while it runs), and a right one ends
the run, as a login does. Root on the local socket may leave `currentPassword` out, and sets the
new password without it (audited as `password` `changed`, source `local uid 0`); one it sends is
held to as any other.

**The factory reset** (section 3.7). `POST /api/v1/system/factory-reset` `{password}` asks for
the administrator password whatever the caller's credential, the local socket's too (root
resets without it through micad, `mica factory-reset`), and answers 202 `{applies:
"reboot"}` once micad has staged it. An empty password is 422 at `password`; a wrong one 403
`password_incorrect` at `password`, counted in the login backoff (429 `login_throttled`, micad's
own backoff the same code); micad's refusals are 409 with their code. `GET` answers `supported`,
the current `refusal` and the `last` completed reset. A session's request is recorded as the
console's, a bearer token's or the local socket's as the API's, each with its source, and the
audit ring records staged, refused and wrong-password attempts. A request for the
`full-factory` tier of `/api/v1/reset` is 422 naming this route. The console's system page shows
what is erased and kept, the last reset, and a password dialog.

**Owner certificates and driver extensions** (sections 3.7, 6.3 and 6.5). `GET
/api/v1/system/owner-certs` and `GET /api/v1/system/extensions` answer micad's
`GetOwnerCerts` and `GetExtensions`. Every change asks for the administrator password as the
factory reset does (403 `password_incorrect` at `password`, 429 `login_throttled`, 409
`not_claimed`) and answers 202 with the `drivers.apply` task's id: `POST
/api/v1/system/owner-certs` `{password, certificate}` (the PEM or DER file in base64, at most
64 KiB), `DELETE /api/v1/system/owner-certs/{sha256}` `{password}`, `POST
/api/v1/system/extensions` as `multipart/form-data` with `password` and either `archive` (the
build's `MICAUPD1` archive) or `descriptor`, `image` and `signature` (at most 256 MiB together,
written to the update uploads, which micad removes once read and apid removes on a refusal),
`DELETE /api/v1/system/extensions/{name}` `{password}` and `POST
/api/v1/system/extensions/{name}/drop` `{password, kernel}`. The audit ring records each as
`owner-cert-add`, `owner-cert-remove`, `driver-extension-install`, `driver-extension-remove` or
`driver-extension-drop`: requested, refused, throttled or wrong-password. The console's System
page has them on its Drivers tab: the certificates with their standing, the running kernel's
extensions with their boot state, a change on trial, the builds a staged update waits for (upload
one, or update without it), and a password dialog for each change, which follows its task.

**The local socket.** apid also serves the API on `/run/mica/apid.sock`, whenever it runs, for
the device itself. A caller there carries no credential: the kernel's peer credentials
name its uid, and only root may call the API, all of it, which is how a command line on the device
configures it, before the device is claimed too; any other uid is 403 `not_allowed`. The socket is
`0600`, so nobody else can connect. The forced rotation of a bootstrap claim binds a local caller
like any other.

**What leaves the device.** Settings and state pass a structural redactor, so secrets such as
password hashes are never served. A diagnostic snapshot is bounded, redacted and stored in
`/mica/diagnostics`; the lines of a service log are scrubbed the same way (a line carrying a
secret marker is replaced whole, a hardware address masked).

**Consoles.** The built-in console is React and Vite (`crates/mica-apid/ui`), built with Bun in
the base image and shipped inside the verified root. An operator can upload a `.mica-ui.zip`
bundle to `/mica/ui`; it is validated (`crates/mica-ui-bundle`), installed as a generation and
activated explicitly, and re-checked against the API at every start.

**Reaching a shell.** Claim the device, then either add a public key to `access.ssh` (SSH is off
until enabled, unless the product turns it on; keys apply to `root` and `mica`) or set a transient root password (8 to 72 bytes,
gone at the next boot). The SSH server, dropbear or OpenSSH, authenticates against `/etc/shadow`
through `crypt(3)`, without PAM (OpenSSH runs with `UsePAM no`); mica-system-base asserts that of
the packages it pins. Without a transient password root's hash is `*`, which Base's shadow
reconcile writes at boot: no password matches it and both servers still take root's keys (OpenSSH
without PAM refuses an account locked with `!` for keys too).

## 5. MQTT

MQTT carries application data only; nothing of configuration, state, credentials or updates.

The broker and the bridge are the packages `mica-mqtt-broker` and `mica-mqttd` of mica-pkgs; what
they are is `mica-pkgs:docs/mica-pkgs.md` section 2. micad's side is the contract of its section 3:

- **The broker's configuration**, `/var/lib/mica/mqtt/broker.toml` on DATA: exactly `listen_address`,
  `listen_port` and `auth_enabled`, rendered from the `mqtt` settings before the broker starts
  (3.1). Accounts are not micad's: the broker reads them from
  `/var/lib/mica/mqtt-broker-users.toml`.
- **The bridge's device id**, `/var/lib/mica/mqtt/mqttd-device.env`: the one assignment
  `MICA_MQTT_DEVICE_ID=<id>` (3.2).
- **The services** (3.3): `mica-mqtt-broker.service` and `mica-mqttd.service` on systemd,
  `mica-mqtt-broker` and `mica-mqttd` on OpenRC, started when MQTT is on and stopped when it is
  off. The packages enable neither; micad saves the enablement in `/var/lib/mica/units/enabled`
  and Base's `mica-units` starts both at boot from it, with or without micad.

A product carries MQTT when its `FEATURES` has `mqtt` and its root holds both packages.

## 6. Deployments and boot

### 6.1 Storage

| Where | Holds |
| --- | --- |
| SYSTEM (`/mnt/system`) | At most two deployments: descriptors, signatures, content-addressed objects under `kernels/` and `roots/`. At most three sets of each kind under `sets/<kind>/` (6.2) |
| SYSTEM `extensions/` | Driver extensions (6.3, 6.5): `state.json`, the confirmed build of each extension per kernel component id (`builds`) and at most one change on trial (`pending`, with the deployment it is paired with, `pair`), and `objects/<extId>/` with `ext.json`, `ext.roothash.p7s` and `ext.img` (on a `ubi` board the volume `x-<extId>`, 6.6); at most 16 per kernel |
| SYSTEM `owner-certs/` | The owner's enrolled certificates for driver extensions: `<sha256>.der`, at most 16 of at most 16 KiB, and `audit.json`, the last 64 enrolments and removals (6.3) |
| SYSTEM `factory-reset/` | A staged factory reset (3.7): `request.json` and `snapshot/`, the files of DATA's `meta/` it restores; present only from its staging to its finish |
| ESP, or the U-Boot environment on a FIT board | The boot records that select a deployment and count trial attempts |
| DATA `/mnt/data/meta` | Transaction state, catalog checkpoints, the firmware receipt, the record of the last factory reset (`factory-reset-done.json`) and the owner certificates confirmed on the console (`owner-confirmed.json`, 6.5); a factory reset restores the first three from its snapshot. A reset staged for a runkit of version 1 (`factory-reset.json`), which keeps this directory |
| DATA `/mica/updates` | Downloads and staged objects; an acquisition never writes SYSTEM, except on a `ubi` board, where the objects kept in volumes go straight into the store (6.6) |
| DATA project directories | Quotas set by the runkit: `mica` and `srv` project 100, `cache`, `tmp` and `var` project 101 (one eighth of DATA, 32 to 256 MiB, 2048 to 16384 inodes), `containers` project 102 |

SYSTEM and the boot partition are mounted read-only and made writable only inside an operation,
under the transaction lock.

**The write map.** What a running root can write, and with which options (the runkit's mounts and
Base's binds, which `mica-mounts` repeats on OpenRC):

| Path | Backing | Written | Options |
| --- | --- | --- | --- |
| `/`, `/usr`, `/etc`, `/run/mica-core/<pkg>` | the root's and the core components' squashfs on dm-verity (`/usr` and `/etc` an overlay of them) | never | `ro,nodev` |
| `/mnt/data` | DATA | yes | `rw,nosuid,nodev,noatime`, with `prjquota` when quotas are on |
| `/mica`, `/mica/containers`, `/srv`, `/var` | binds of DATA's `mica/`, `containers/`, `srv/`, `var/` | yes, under projects 100, 102, 100, 101 | `nosuid,nodev`, private |
| `/var/lib/mica`, `/root`, `/home` | binds of DATA's `state/mica`, `/mica/root`, `/mica/home` | yes | `nosuid,nodev` |
| `/etc/hostname`, `/usr/local/lib/systemd/system`, `/usr/local/etc`, and the network daemons' `/etc` directories when installed | binds of DATA's `state/` | yes | bind |
| `/run`, `/dev/shm` | tmpfs | yes, in RAM | `nosuid,nodev` |
| `/dev` | devtmpfs | kernel | `nosuid` |
| `/proc`, `/sys` | proc, sysfs | kernel | `nosuid,nodev,noexec` |

Everything else a program writes lands in one of these; the user's own disks add to it.

**The user's own disks.** A user may mount in `/srv` and below, `/var/mnt/<name>`, a home
(`/home/<user>`) and below, and exactly at an engine's root, `/mica/containers/storage` (podman)
or `/mica/containers/docker`. They declare it with a `.mount`, `.automount` or `.swap` unit
through `mica-unit` on systemd (section 3.10), or an `/usr/local/etc/fstab` line on OpenRC; Base
refuses a target outside those places and mounts the rest `nosuid,nodev`. The guide is
mica-system-base's `docs/floor-and-options.md`, *The user's own mounts*. The storage status lists
them, read only:

- `userMounts`: every mount whose target is in one of those places, but the default `/srv` bind of
  DATA, with its `target`, `source`, `filesystem` and `options` as mountinfo has them; `user` is
  true when one of the user's units (in `/usr/local/lib/systemd/system`) or fstab lines names the
  target; `totalBytes` and `usedBytes` are there for a mounted block device only, so an automount
  or a network share is never touched to be listed.
- `swaps`: every active swap in `/proc/swaps`, with its `source`, `kind`, `sizeBytes` and
  `usedBytes`; `user` as above.

The console's storage page shows both in *Your mounts*. A diagnostic snapshot carries neither.

**Moving container storage to a disk.** The engine's root moves whole; its networks and `tmp`
stay on DATA.

1. Turn containers off (`container.enabled` false, section 3.9) and wait until the engine has
   stopped.
2. Mount the new disk in a place of the user's, `/var/mnt/new` say, and copy the root with its
   owners, modes and extended attributes: `cp -a --preserve=xattr /mica/containers/storage/.
   /var/mnt/new/` (on docker `/mica/containers/docker/.`). Unmount it.
3. Empty the old root on DATA, which the mount would otherwise hide while it keeps using DATA's
   space, and declare the disk's mount at the engine's root.
4. Turn containers on.

Project 102's quota does not cover a moved root; the disk's own size is its limit.

### 6.2 Signed metadata

Strict JSON verified with Ed25519 against keys embedded in the signed kernel; unknown fields are
refused. A signed payload is its canonical form (keys sorted, no whitespace, no duplicate key),
and any other form is refused, so key order is part of the wire form. An `arch` is `amd64`,
`arm64` or `armhf` in every document that carries one (the deployment and its components, a set
and its core records, firmware, the boot policy's identity). `mica/deployment/v1` (a deployment:
its product, its kernel and its root, the system alone), `mica/kernel/v1` and `mica/rootfs/v1`
(components and their verity parameters; a root states its `interfaceLevel`, 1 or more, and may
state the packages it `provides`; a kernel may state its `features`), `mica/update-envelope/v1` and `mica/firmware/v1` (firmware, never
carried by a deployment). A deployment names no core components: those come from the device's
core set, below, and it may name the set its image carries (`coreSet`). Offline archives start with `MICAUPD1` and may carry any subset of a
descriptor's objects.

**Kernel features.** A kernel's optional `features` names what its configuration carries, as the
image producer composed it: words of 1 to 32 lowercase letters, digits and hyphens, sorted and
unique, at most 32 (the producer's are `storage-gpt`, `storage-ubi`, `init-systemd`, `netdev`,
`selinux`, `firewall`, `containers`, `wireguard`, `dm-crypt`). A word the reader does not know is
kept, not refused. Absent, the kernel makes no claim and nothing is refused for it. Present, micad
refuses a VLAN or bridge interface on a kernel without `netdev` and a WireGuard interface on one
without `wireguard`, naming the missing feature, instead of rendering configuration the kernel
cannot run. It reads them from `mica-deploy status`, which reports each deployment's
`kernelFeatures` when its kernel claims any.

**Driver extensions.** A driver extension is out-of-tree kernel modules and firmware for exactly
one kernel, in a squashfs image with a dm-verity tree appended. It is not Ed25519-signed: its
root hash carries a PKCS#7 signature the kernel checks when it maps the image, by a key that
chains to its builtin keyring or to an owner certificate enrolled on the device (the chain
carried in the PKCS#7), and the modules inside are signed the same way.
`ext.json`, `mica/driver-ext-descriptor/v1`, is canonical JSON of at most 4096 bytes: `name`
(1 to 32 lowercase letters, digits and hyphens), `version` (dotted numbers), `arch`, `kernel` (the
id of the kernel component it is built for) and `content` (the image, root hash, signature and
geometry, as a root's). The extension id is the SHA-256 of its bytes. The image holds
`manifest.json`, `mica/driver-ext/v1`, canonical as well: the descriptor's name, version, arch
and kernel, `kernelRelease`, `modules` (`.ko` paths below
`modules/<kernelRelease>/updates/mica-ext/<name>/`, at most 64, no two of one module name),
`load` (module names to load at boot), `options` (a modprobe options line per module), both
naming only the extension's own modules, and `firmware` (paths below `firmware/`, at most 256).
A module name is a path's file name without `.ko`, `-` read as `_`. Paths are relative, of plain
components, at most four deep. An extension counts only when the manifest of its mapped image
agrees with its descriptor and the kernel it is to run on has its kernel id, release and arch
(`mica_deploy::driver_ext::check`). The device installs and removes one with mica-deploy
(`extension-install`, `extension-remove`, 6.3), on trial until a boot confirms it. micad and the
API drive it (3.7, 4), and the runkit maps and loads it at boot (6.5). An extension signed by the
owner's key needs that owner's certificate enrolled first (`owner-cert-add`, 6.3), which takes
effect at the next boot.

**Sets.** `mica/set/v1`, signed with the release key in the same envelope, is the components of
one kind, channel and architecture: `kind` (lowercase letters and digits), `channel` (`general`,
or lowercase letters, digits and hyphens), `arch`, `generation` (monotonic within its kind,
channel and architecture), `version`, and `components`, one per package, sorted. Its id is the
SHA-256 of the signed payload. It is released once and taken by every device of the architecture
on the channel.

A set is the same document, the same catalog line, the same check, fetch and state for every
kind. Four things are a kind's own: what a component record is, which components a device takes,
how a set takes effect, and what makes a pending set good. `kind` is inside the signed payload,
so a set signed as one kind is never taken as another, and a reader refuses a set of a kind it
does not implement. There is one kind, **`core`**: its components are every `mica/core/v1` record
of the channel, each of the set's architecture, with every `needs` met inside the set; a device
takes them by its product's features, composes them at boot, and a set is good when that boot
reaches healthy. What follows is the core kind.

- **Every device has one.** An image carries a seed set as its first, with its components: the
  set its deployment names (`coreSet`, below). A device with no set does not boot: nothing else
  names core components.
- **Declarations.** Whether a set runs on a root is what the two declare, and only that; what
  neither declares is compatible.
  - A core component declares, in its `core/<package>.json` and so in its `mica/core/v1` record:
    `features` (the products that take it), `needs` (other core components, each with `min` and an
    optional `max` version), and two optional constraints on the root. `root` is the interface
    levels it runs on, `{min, max?}`; absent, it runs on every level. `requires` is up to 16 root
    packages, `[{package, min?, max?}]`, with Debian versions.
  - A root declares, in its `mica/rootfs/v1` record: `interfaceLevel` (6.5), and the optional
    `provides`, up to 64 of its packages and their Debian versions, `{"<package>": "<version>"}`.
    mica-build writes `provides` from the root's package database.
  - A `requires` entry holds when the root does not provide the package, or provides it at a
    version from `min` to `max` (inclusive, Debian ordering; an absent bound is no bound).
- **Selection.** A device composes the components of its core set with at least one feature among
  the `FEATURES` of its root's `product.conf`, in package order. The selection is refused when a
  selected component's `root` excludes the root's `interfaceLevel`, when one of its `requires`
  does not hold on the root, or when it needs a package that is not selected or is selected at a
  version outside its range; the refusal names the component and the constraint. Selecting
  nothing is not a refusal. One function (`core_set::select`) is the rule on the device (the
  runkit, `set-check`, `set-install` and `install`), and `set.json` `selections` holds the
  producer's port of it to the same cases.
- **A system update and the core set.** A `mica/deployment/v1` descriptor may name the set its
  image carries, `coreSet`: `{id, channel, generation, sha256, bytes}`, the last two those of the
  signed set's envelope. A release's objects and an update archive then hold that envelope and the
  set's component objects beside the deployment's: a reader takes objects beyond the deployment's
  only when it names a `coreSet`, and holds them to the set once its envelope is read. `fetch`
  and `import` bring the set's objects whenever `install` would take the image's set. `install`
  decides which set the new deployment boots with, before it writes anything:

  | The device's set | The new deployment boots with | `install` refuses when |
  | --- | --- | --- |
  | `general`, of a generation below the image's `coreSet` | The newest `general` set at hand that selects on the new root, never older than the image's: the channel's latest when it is given and selects, else the image's. It is installed with the deployment as one pair | Neither selects |
  | `general`, of the image's generation or a newer one | The device's set, unchanged: a system update never downgrades core | The device's set does not select on the new root |
  | Another channel | The device's set, unchanged: a system update never moves a device off its channel | The device's set does not select on the new root |
  | Any, and the descriptor names no `coreSet` | The device's set, unchanged | The device's set does not select on the new root |

  A latest set that is not a `general` set at or above the image's generation is passed over.
  A refusal names the set and the constraint that failed. **A pair** is on trial together. The
  set is bound to the new deployment and composed whenever that deployment boots. The
  deployment's trial is the only one counted. Confirmation makes both current, and a failed trial
  boots the previous deployment with the set it ran.
- **A core update alone.** `set-check` reads the latest set of the device's channel and selects
  it on the running root before anything is fetched. One that does not select is not offered: the
  check reports it as `waitsForSystem` (`id`, `generation`, the reason). Every check reads it
  again, so it is offered once a system update has brought a root it selects on; on `general`
  that system update may already have taken it as a pair. Every other rule is the one of a set on
  trial below.
- **Sets held.** The current set, the set on trial, and the sets bound to the other deployments
  retained: at most three. Each retained deployment boots the set it was confirmed with. When a
  set becomes current, alone or as a pair, each other retained deployment that is not bound is
  bound to the set it ran. A deployment confirmed again after booting its bound set makes that
  set current again. A binding of a deployment no longer retained is dropped, and a set the state
  does not name is released with its objects.
- **A set archive** is `MICAUPD1` with the signed set as its envelope and the set's objects.
- **State.** SYSTEM `sets/core/<id>.json` holds each signed set. `sets/core/state.json` names
  `current`, at most one `pending`, `pair`, the deployment the pending set is paired with, and
  `bound`, each other retained deployment's set by deployment id (at most two). A pending set with
  a `pair` is composed when that deployment boots, and its trial is the deployment's.
  `sets/core/objects/<component id>/` holds each component (`core.img`, `core.roothash.p7s`,
  `core.roothash`). Only the running system writes them, and a deployment's collection keeps every
  set the state names. DATA `meta/set-trial.json` (`kind`, `id`, `attemptsLeft`) counts the boots
  (three) of a pending set that is not a pair. There is one such file for every kind and for a
  driver extension change (kind `extensions`, 6.3), so one thing is on trial at a time.
  The runkit mounts DATA before it composes, then picks the set:
  - a pair's set, when the deployment it is bound to boots;
  - a deployment's `bound` set, when that deployment boots;
  - otherwise it spends one boot and tries the pending set, or composes `current`.
  It passes over a pending set it cannot authenticate or select from, or whose components are
  not all there at their signed length. A set it must compose and cannot, or none at all, stops
  the boot. It leaves `/run/mica/core.json` (`coreSetId`, `pending`, and `paired` when the set
  on trial is paired with the deployment booted) for the running system: what this boot
  composed, so `pending` stays true for the rest of the boot that committed the set.
- **Commands.**
  - `mica-deploy set-check --kind core --source <root> --channel <c>` and `set-fetch` with the
    same arguments. `--deployment <descriptor>` makes them select on that deployment's root
    rather than the running one, for the set a pair takes.
  - `set-install <set> --objects <dir>` (the kind is the one the set was signed as).
  - `install <descriptor> --objects <dir> [--core-set <set>]`, where `--core-set` is the
    channel's latest, fetched for this deployment.
  - `status` reports the sets under `sets.core`, with `paired` and `bound`.
  - A fetched set is staged as `verified/set-<kind>-<id>.json`. `import` takes either archive
    and names which (`kind` is `deployment` or `set`, with `setKind`).
  - `confirm`, which the health gate calls, makes the booted set current (with its deployment,
    for a pair), or drops a set alone whose trial is spent and a pair whose deployment is no
    longer retained. `fail-boot` with a set alone on trial retires no deployment.
  - A set alone is not installed while a deployment or a driver extension change is on trial,
    and a deployment is not installed while a set alone is pending.

The server catalog is **unsigned** and comes in three documents, each fetched only when needed.
The configured source is an **update root** ending in `/` (http or https, a host, no user info,
query or fragment, such as `https://res.micaos.dev/update/`). The reader appends the manifest
major it reads, `v1/manifest.json`:

- **The manifest**, `mica/catalog/v1`: one line per board and product, naming the current
  release's id, generation, notes and `path`. A device that is current, or whose product has no
  line, reads nothing more.
- **The release's document**, `mica/release/v1`: it must agree with its line (id, board, product,
  generation). It names the descriptor (`path`, `sha256`, `bytes`) and each object (`sha256`,
  `bytes`, `path`).
- **The signed descriptor**: it must match that digest and length, authenticate, and name the
  same board, product and generation as the line, the device's arch, and exactly those objects,
  beside the objects of the core set it names (above).

Each document's links are `baseUrl` + `path`. A `baseUrl` ends in `/`, has a host and no user
info, query or fragment, and is https unless the source is http. A `path` stays below its base.
Both unsigned documents are canonical JSON (sorted keys, no whitespace). Trust comes from the
signed descriptor, not from an address: a device takes only its own board, arch and product, only
a generation above the one it runs, and checks every byte against what the descriptor names. The
manifest revision is checkpointed as a consistency check against a confused mirror, not as a
security control; there is no expiry, so a withheld catalog reads as "nothing newer".

The manifest's optional `sets` lists, per kind, channel and architecture, the current set
release: `{kind, channel, arch, latest: {id, generation, path}}`, with `id` the release's name
(`<kind>.<channel>.<stamp>`), the same on every architecture's line. `path` names a
**`mica/set-release/v1`** document
(`{schema, baseUrl, id, kind, channel, arch, generation, set: {path, sha256, bytes}, objects}`),
read as a release's document is: it must agree with its line, the signed set with its digest, its
length and the line's kind, channel, architecture and generation, and `objects` are exactly what
the set names. A release is laid out as `mica/<kind>.<channel>/<stamp>/<arch>/` with `index.json`,
`set.json` and `objects/<sha256>`. A device whose channel has no line, or that holds the line's
generation, reads the manifest and nothing else. A line of a kind the reader does not implement
is passed over.

**Compatibility.** The version is in the path, chosen by the reader, so a device's configuration
never names a format. Within a major, documents only grow: the reader ignores fields it does not
know. A change an older reader cannot ignore gets a new major at a new path (`v2/manifest.json`),
and the server keeps writing the old major for as long as devices read it. The old major's
current release must be a stepping stone whose reader takes both majors. The signed descriptor
refuses unknown fields, so a change to it follows the same rule: first ship a reader that takes
the new schema, then publish it.

The operator
document `/mica/config/updates.json` is `mica/update-config/v1` and the baked defaults are
`mica/meta/v1` in the root (`product`; `update` is `source`, `policy`, `checkIntervalMinutes` and
the optional `channels`, the channel followed for each kind of set as `{"core": "lts"}`, a kind
not named following `general`; `http.credentialHosts`; `fleet`). The operator's document
overrides `policy`, `checkIntervalMinutes`, `source.url` and `channels`, and alone carries
`checkAt`, `source.maxBytes` (the fetch budget, 500 MB by default), `network` (`mode` `online`,
`metered` or `offline`, and `meteredAllowsFetch`), `maintenance.windows` (UTC; each names its
days, `mon`..`sun`, at least one; an end at or before the start continues into the next day and an
equal one is 24 hours; no two windows overlap, a window ending where another begins is allowed), `rebootPolicy` and
`rebootGate`. `/mica/config/fleet.json` is `mica/fleet-config/v1` (`enabled`, `reporting`, `url`)
over the baked `fleet`; the provisioning status reports it, and nothing on the device acts on it
yet.

The shared fixtures in `crates/mica-deploy/tests/component-contracts/` (the documents, the
catalog, the refused schemas and cases, the chunker vector and the broken indexes, and the driver
extension pair with its refused cases) are generated
by the `component-contract-fixtures` example, signed with test-only keys, and copied by mica-build.

### 6.3 mica-deploy

`/usr/bin/mica-deploy <command>` prints JSON, exits non-zero on failure and bounds every read by
a budget (`--max-bytes`): `status`, `check`, `fetch`, `import`, `install`, `set-check`,
`set-fetch`, `set-install`, `booted`, `confirm`, `reject`, `rollback`, `fail-boot`,
`trial-deadline`, `probe`, `discard`, `gc`, `firmware-readback`, `extension-install`,
`extension-remove`. micad names the source, the channel and the budget; left
out, they are the device's, resolved as micad resolves them (section 6.2): `source.url` of
`/mica/config/updates.json` over the image's `update.source`, the channel each names for the
kind of set, else `general`, and `source.maxBytes`, else 500 MB.

`mica-deploy update [--source <url>] [--channel <channel>] [--reboot]` is micad's install run by
hand, for a device without micad or with micad broken: the core line first, then the product's
system with the channel's latest set for its new root on `general`, installed and reported in a
line of text; `--reboot` reboots into it, as `rollback --reboot` does. `update --archive <file>`
installs what an offline archive carries, a system or a set, in one step. `update --auto` is
what Base's daily `mica-update.timer` runs on a systemd device without micad: the online update
when the update policy (`policy` of `updates.json` over the image's `update.policy`) is `auto`,
and nothing otherwise; it never reboots, so what it installs runs from the next boot, and it
keeps none of micad's interval, maintenance window or reboot gate. `factory-reset [--reboot]`
stages the reset micad's `FactoryReset` stages (section 3.7), without its password, for the
root on the device; micad passes its requester and source (`--by console|api|cli --source
<text>`). `factory-reset --cancel` removes a staged reset (`{"cancelled": bool}`), and
`factory-reset --finish` finishes the one the runkit carried out at this boot (`{"finished",
"formatted", "removed"}`, or `{"finished": false}`); every other locked command finishes it
first. While a reset is staged, `update`, `check`, `fetch`, `import`, `install`, the set
commands, the extension commands, `rollback`, `reject` and a recording `firmware-readback` are
refused, and `status`
names it in `factoryReset` (`state`: `staged`, `formatted` once the runkit made DATA again,
`degraded` when it erased it in place; `deployment`, `requested`). `mica-deploy help` lists the
commands.
**Driver extensions.** `extension-install <descriptor> --objects <dir>` installs the driver
extension a `mica/driver-ext-descriptor/v1` descriptor names, with `ext.img` and
`ext.roothash.p7s` from `<dir>`, replacing its kernel's build of the same name
(`{"extensionId"}`); `extension-remove <name> [--kernel <id>]` stops installing one
(`{"removed", "removedExtensions"}`). Either is a change on trial: `extensions/state.json`
keeps the confirmed `builds` and at most one `pending` change, the whole `builds` it proposes.
A change is for the running kernel, alone, with a trial of its own in DATA
`meta/set-trial.json` (kind `extensions`, the SHA-256 of `pending` as its id, three boots); or,
while a deployment is on trial, for that deployment's kernel, paired with it (`pair`) and on its
trial, its id the SHA-256 of `pending` and `pair`. A change for any other kernel, a kernel only the fallback runs included, is refused, and
so is any change while the deployment on trial is the one running. Repeating a change keeps its
trial. One thing is on trial at a time: no change is made while a core set is on trial alone,
and no set or deployment is installed while a change is. The kernel must be of the same
architecture, with `driver-ext` in its `features`; the objects are held to the descriptor's
sizes and digests. Their root hash signature is the kernel's to check, when the image is mapped
(6.5); mica-deploy does not check it. `confirm` commits the change this boot mapped (`trial` in
`/run/mica/extensions.json`), without kernels no retained deployment runs; it drops a change
alone whose trial is spent, and a pair whose deployment booted without it or is no longer
retained. `fail-boot` with a change alone on trial retires no deployment (`{"retired": false,
"setTrial": "extensions"}`).

**A new kernel waits for its extensions.** `install` of a deployment whose kernel is not the
running one is refused while an extension the running kernel's confirmed builds name has no
build for the new kernel; the error begins `waitsForExtension:` and names them. `install ...
--extension <descriptor>` (repeatable) brings a build for the new kernel, its objects by digest
in the install's `--objects`, and `--drop-extension <name>` (repeatable) lets the new kernel run
without one. Either makes a change paired with the new deployment, named before its entry
exists, as a paired set is. The running kernel's builds stay for a rollback, and go with their
kernel. `check` and `fetch` report `waitsForExtension` (`[{name, kernel}]`) for the system they
select: the extensions with no build for its kernel, installed or staged by an archive.

The extension commands and `gc` then collect the builds neither `builds` nor `pending` names and
this boot did not map, stop installing confirmed builds for kernels no retained deployment runs,
and drop a pair whose deployment is not retained; a change alone keeps its kernels, whose digest
is its trial's id. `status` reports `extensions`: `installed` (the confirmed builds), `pending`,
`pair`, `attemptsLeft` (of a change alone), `pendingVerification` (the builds named that no
boot has mapped yet, whose signature the kernel checks at the next boot that maps them),
`waitsForExtension` (for the system the last `check` or `fetch` selected, recorded in DATA
`meta/selected-system.json`, until it is installed), `boot` (`/run/mica/extensions.json`) and
`trust` (`/run/mica/trust.json`).

An owner's build comes in an archive: `MICAUPD1` with its `ext.json` where a system's signed
envelope would be, and the image and root hash signature as the objects. `import` stages it in
the workspace (`verified/ext-<extId>.json`, the objects by digest; `kind` `extension`).
`extension-import <archive>` and `update --archive` install it as a change, unless it is for the
kernel of the system the last check selected, when it stays staged; `extension-import` answers
`{"extension", "staged", "extensionId"}`. `extension-drop <name> --kernel <id>` stages the
decision that the system with that kernel runs without the extension (`verified/ext-drop-<kernel>-<name>`).
A system update, `install` included, takes the builds staged for its kernel as if each were
given with `--extension`, its objects read from the workspace whatever `--objects` names, and
the drops as if given with `--drop-extension` where no build of the extension is taken; `waitsForExtension` leaves out both, and `discard` removes them.

**Owner certificates.** `owner-cert-add <certificate> [--clock-synced] [--by <console|api|cli>]
[--source <text>]` enrols a PEM or DER certificate for the next boot (`{"sha256", "applies":
"next-boot"}`): one X.509 v3 certificate of at most 16 KiB with an RSA key of at least 2048 bits
or an ECDSA key on P-256 or P-384, at most 16, none twice, and with `--clock-synced`, within its
validity period by the device's clock. `owner-cert-remove <sha256>` removes one for the next boot
(`{"removed", "applies"}`). Each change is first recorded in SYSTEM `owner-certs/audit.json`
(`at`, `change` `add` or `remove`, `sha256`, `subject`, `by`, `source`; the last 64). Both are
refused while a reset is staged, and the reset's finish removes the certificates with the
record. `owner-certs`, and `status` as `ownerCerts`, lists each enrolled certificate (`sha256`,
`subject`, `issuer`, `notBefore`, `notAfter`, `key`) with where it stands against this boot:
`loaded` or `rejected` (with `reason`) by the runkit, `pending-next-boot` when enrolled since,
`pending-confirmation` where the product requires a confirmation on the console that no boot
has had (6.5), and `removed-next-boot` for one this boot loaded that is removed since. Without
`--clock-synced` the record carries a `warning` that the validity period was not checked.

**The system's signatures.** Where the runkit sealed an owner keyring (`/run/mica/trust.json`,
6.5), `install`, `set-install` and every update hold the root hash signature of each root, kernel
support image and core component they install to the form mica signs in, which an owner's
signature does not take: one signer, named by issuer and serial number, no certificates carried
(a key the kernel trusts only through an enrolled certificate authority has to carry its chain),
and not one of the certificates enrolled on SYSTEM. A key rotation keeps that form, so a system
signed with the next key installs. Without the record, from a runkit that enrols nothing, the
kernel trusts no owner's key, and nothing is held. This is defence in depth, and a known
residual: a key the running root added to `.secondary_trusted_keys` itself is not told apart by
the form. The boot order (6.5) is the guarantee: at boot, roots and core components map before
any owner certificate is in. Exact holding, to the issuer and serial number of the builtin verity
certificates carried in the signed boot policy, needs mica-build and the core together and comes
after owner enrolment.

Installation, of a deployment, of a driver extension or of both paired, is a durable file transaction, proven by
a fault suite that interrupts it before and after every observed IO. `fetch` takes the objects smallest first, so a power cut is most
likely to cost the last and largest; on a `ubi` board it costs exactly the object in flight
(6.6), and `--max-bytes` counts the objects written into the store with the workspace.

**Delta transfer.** `fetch` first assembles a missing object from chunks the device already holds
(the objects of its deployments, the components of every core set its state names that
authenticates, and what earlier acquisitions left; one that cannot be read is passed over, and
they are cut once per fetch) by a content-defined cut both sides perform
(`GEAR[b] = sha256("mica-chunker/v1" || b)[0..8]`, cut when the top 14 bits of the rolling hash
are zero after 4096 bytes, or at 65536), fetching the rest from `chunks/<digest>` beside the object's directory (`<store>/objects/<sha256>` and
`<store>/chunks/<digest>`) by the object's `<path>.index` (`MICAIDX1`). Nothing in that
path is trusted: the result is verified like a whole download, and any failure falls back to the
whole object. An origin that publishes no index is still conforming.

**Confirm** means the slot can still be reached and changed: the boot health gate (mica-system's
`mica-health`) checks what `/etc/mica/health.conf` requires, then confirms. Base's default is the
init up and not in `maintenance` or `stopping`, and micad answering on the bus where the image
carries it (`if-installed=micad`), so a device without micad confirms on the init alone and
`mica-deploy update` keeps it updatable. Failed units are reported, never fatal.

**The trial deadline.** A trial boot has `board.watchdog.confirmS` seconds of uptime (6.4) to be
confirmed. A boot is on trial while it tries something a confirm has not settled: its deployment
on a counted entry or record, the core set it composed while that set is pending, or the
extension change it mapped. `mica-deploy trial-deadline`, started first in userspace by the
mica-deploy package's `mica-trial-deadline` unit (systemd) or sysinit script (OpenRC, beside
`mica-watchdog` and before the boot runlevel's DATA work, so a hang there meets the deadline too),
prints `{"trial": false}` and exits at once on any other boot. It tells a trial boot from what
the loader and the runkit left, so it needs no mount the init makes (on OpenRC the ESP is mounted
in the boot runlevel): the core set on trial (`pending` in `/run/mica/core.json`), the extension
change mapped (`/run/mica/extensions.json`), and the deployment on a counted entry. On UEFI the
last is systemd-boot's `LoaderBootCountPath` variable, which the loader sets for the boot exactly
when it counted the entry it boots (`LoaderEntrySelected` names the entry without its counter);
on FIT and UBI boards it is the records, on the raw boot partition or in UBI volumes, which the
runkit's SYSTEM and DATA mounts make reachable before the init. On a trial boot it waits until
`confirmS`, only then opens the store (SYSTEM, DATA and the ESP), takes its lock (waiting up to
600 s for a confirm that holds it) and looks again: confirmed by then, it prints `{"trial":
false, "confirmed": true}`. Otherwise it does what `fail-boot` does, lets go of the store and its
lock, and reboots, which spends one
of the trial's tries, so a trial that never reaches the health gate falls back as a failed one
does. A fallback it cannot record powers the device off, as the health gate's failure path does.
A store it cannot reach, DATA or an ESP that a boot hung before mounting, is not written: it
reboots, because every try is spent before the root starts (the loader's counter for a
deployment: systemd-boot's `+N` entry on UEFI, micaboot's record attempts on FIT boards; the
runkit's `meta/set-trial.json` for a set or an extension change), so the trial still runs out and
falls back. A confirmed boot is never failed for being slow. It reboots or powers off through the
init and, if the init has not stopped it within 300 s, through the kernel after a sync.
openrc-init takes a request only between runlevels, so a boot hung inside one never acts on
`openrc-shutdown`: an OpenRC whose `/run/openrc/softlevel` does not turn to `shutdown` within
15 s (OpenRC writes it before it stops anything) has not begun, and the kernel reboots at once;
one that has begun keeps the 300 s for an orderly shutdown, however slow. Its own lines (the trial,
the failure and its record, the reboot) it writes itself to the kernel log as notices tagged
`mica-trial-deadline:`, so each is on the console before the reboot it announces is asked for; through
the journal one could still be on its way when the shutdown begins. On OpenRC the script forwards the
rest of its output (the other results, an error) to the kernel log too, which exists before any syslogd
and reaches the system log through `mica-klogd`; an error and a failed exit are logged at error level,
so they reach the console too. mica-deploy reboots and powers off
through the root's init (`systemctl reboot|poweroff`, or `openrc-shutdown --reboot|--poweroff
now` when `product.conf` says `INIT=openrc`), for the deadline and for every `--reboot`.

### 6.4 The board, from the signed policy

Nothing here knows a board by name. The `board` section of the signed boot policy
(`/etc/mica/boot.json` in the initramfs, `/run/mica/boot-policy.json` after boot) states it:
`boot` (`uefi` or `uboot-fit`), `kernel` (`uki` or `fit`), `partitions` (the GPT numbers of the
boot partition, SYSTEM and DATA), `firmware` (the target a firmware receipt carries: `efi`,
`disk-range` or an eMMC boot area), `records` (the FIT record geometry), and optionally
`watchdog` (below), `reserves` (free space kept on SYSTEM, the ESP and DATA, 1 MiB to 1 GiB) and
`dataQuotas` (`false` mounts DATA without project quotas), `bootTrust` and `storage` (below).
The section is validated before use, and the disk is held to the stated geometry before anything
is written. The policy is read by field name, in any order; its producer writes it as canonical
JSON, as it writes every document.

`bootTrust`, in the `board` section, says what the boot path proves: `fit` (the default, and
never written) when the loader verifies the FIT's signature, `none` when it only checks the FIT's
hashes. `none` is valid only with `uboot-fit`. The runkit reports the boot as verified
(`bootVerified` in `/run/mica/boot.json`) on UEFI with Secure Boot and on a FIT board whose trust
is `fit`, and as unverified on a FIT board whose trust is `none`; mica-deploy holds every receipt
to that rule. Nothing else changes with
it: the runkit still requires signed dm-verity root hashes, and every deployment, set and
firmware manifest is authenticated against the policy's keys before anything is written. What
`none` gives up is the chain from the loader: someone who can write the flash can replace the
kernel, its initramfs and the keys in it together. Such a board has no verified boot.

`storage`, in the `board` section, is `gpt` (the default, and never written), the block layout
above, or `ubi`, raw NAND (6.6).

`watchdog`, in the `board` section, has three optional fields:
- `identity`: the watchdog the runkit arms, by the exact `identity` its driver reports in
  `/sys/class/watchdog/watchdog<N>/identity` (1 to 32 printable ASCII characters). Exactly one
  watchdog must match. Absent, it is `watchdog0`.
- `handoverS`: the timeout the runkit sets at the handover to the root's init, 30 to 600 s,
  default 120 (6.5).
- `confirmS`: how long a trial boot has to be confirmed, in seconds of uptime, 120 to 7200,
  default 900 (6.3).

A value outside its bounds, or another field, refuses the policy.

`dataFormat`, only on a `gpt` board, is how a factory reset makes DATA again (3.7): `features`
(`mke2fs -O`, which must include `project` and `quota` while quotas are on), `bytesPerInode`
(`mke2fs -i`, a power of two from 4 KiB to 1 MiB) and `secureErase` (`true` discards the whole
partition with `BLKSECDISCARD` first; a device that cannot is formatted all the same, and it is
still no certified wipe). Absent, it is the format the image's DATA is made with:
`project,quota,^orphan_file,^metadata_csum_seed` and an inode per 16 KiB, or
`^orphan_file,^metadata_csum_seed` with the default inode ratio when the board turns quotas
off. Every `gpt` case of `cases.json` `boardPolicies` (fit-rockchip, s905x5m, uefi-arm64, uefi-x64)
states the default, as mica-build writes it on every `gpt` board, so the assembly and the device
read one format.

### 6.5 mica-runkit and lifecycle-sys

`mica-runkit` is one static executable selected by the name it runs as:

- **`init`**, PID 1 of the signed initramfs: requires dm-verity signature enforcement, arms the
  watchdog, reads the policy, authenticates the selected deployment, opens root and support as
  signed dm-verity mappings, composes the core components (below), opens DATA as the product's
  `dataEncryption` says (below) and mounts it (with `prjquota` and the project directories unless the
  board turns quotas off), carries out a staged factory reset, seals the owner keyring, maps the
  driver extensions and composes or binds modules and firmware (below), seeds the persistent
  machine identity, and hands over to the root's init. No network and no shell exist at this stage.
  The watchdog is held close-on-exec and its NOWAYOUT is required, so the exec into the root's
  init closes it unstopped: the kernel's `watchdog: watchdog<N>: watchdog did not stop!`
  (KERN_CRIT, shown by `dmesg` and `journalctl -b -p err`) is printed by design at every boot,
  and the timer keeps running until the root feeds it (systemd's `RuntimeWatchdogSec`, or the
  `mica-watchdog` service on OpenRC). Until the handover the driver's own timeout serves. At the
  handover the runkit names the armed watchdog to the root's init, so the root feeds that one
  and no other: `/run/systemd/system.conf.d/50-mica-watchdog.conf` (`[Manager]`,
  `WatchdogDevice=/dev/watchdog<N>`) for systemd, and `/run/mica/watchdog.env`
  (`WATCHDOG_DEVICE=/dev/watchdog<N>`) for Base's OpenRC feeder. It then sets the timeout to the
  policy's `handoverS`, within the driver's `min_timeout` and `max_timeout`, logs
  `mica-init: watchdog<N> handed over with a <set>s timeout (policy <p>s, asked <a>s)`, and feeds
  it once more. A driver that cannot set a timeout keeps its own, and the log says so. The root's
  init so has the board's handover window, from the exec, to start feeding.
  A factory reset staged on SYSTEM (3.7) is carried out at a boot of the deployment it names;
  one for another deployment, or one that cannot be read, waits and resets nothing. Before DATA
  is mounted the runkit makes it again: on a `gpt` board, once the partition is held to the
  authenticated disk, with the verified root's own `mke2fs`, run under the root's dynamic loader
  with the root's libraries and every link resolved inside the root, within 600 s; on a `ubi`
  board by emptying the `data` volume (6.6). After the mount it restores the snapshot and writes
  `/run/mica/factory-reset.json` (`{v, requested, formatted, unremoved}`) for the root to finish
  the reset; a DATA it could not make again is erased in place first, as below. A request of
  version 1 in `meta/` is erased in place: everything on DATA but `meta/` goes, without
  following symlinks or crossing mounts, feeding the watchdog as it goes, and the factory layout
  (`state`, `cache`, `tmp`, `var`, `mica`, `srv`) is recreated before the project directories.
  That request stays until the erase is done, so an interrupted one starts again at the next
  boot; an entry it cannot remove is counted in its record and the boot goes on, and an
  unreadable request is set aside as `factory-reset.json.invalid` without erasing. The runkit
  writes `/run/mica/runkit.json` (`{"factoryReset": true, "factoryResetVersion": 2, "dataEncrypted": false}`) to say it
  carries the reset out, and of which version; a reader that knows only `factoryReset` sees it
  as before. On a `gpt` board an ext4 on DATA smaller than its partition, as a grow the root
  started (`systemd-growfs`) leaves when a power cut stops it, is mounted and unmounted once
  before the mount the root is given, so its journal is replayed there: the kernel's online
  resize run in the mount that replayed a partial grow hits a kernel BUG
  (`ext4_flex_group_add`). A failure of that mount is logged and the regular mount decides.
- **`shutdown`**, PID 1 of a memory-only exit ramdisk that systemd execs at the end of its
  shutdown: releases loops and device-mapper mappings in dependency order within a bounded budget,
  and releases storage only once nothing is mounted, mapped or looped and no page is left to
  write (the dirty count read after folding every CPU's vm statistics, `stat_refresh`). A boot
  the runkit refuses takes the same path. Each step is a `MICA_SHUTDOWN stage=…` line on the
  console, written whole: a slow console (a cloud's serial log, which stalls for seconds once it
  backs up) is waited for up to 5 s a line, the watchdog fed meanwhile, never past a second before
  the shutdown's cleanup deadline. A console that does not take a line by then is given up for the
  rest of the shutdown: that line and every later one are critical kernel records (`/dev/kmsg`)
  only. The console is diagnostics, so losing it never stops the release or the terminal action.
  A poweroff or halt whose release fails after `quiesced` is forced instead: once a fresh
  observation still finds no userspace holder, the error is recorded
  (`stage=storage-not-released`), one bounded `sync` runs, and the action follows as
  `MICA_SHUTDOWN stage=forced-action action=…`, never a graceful completion. Nothing left can write,
  so the watchdog's reset would be no cleaner for storage; it would only turn a stop into a
  restart. Any other shutdown that fails (a reboot, a failure before `quiesced`, unreaped work, or
  a forced action refused) ends with `MICA_SHUTDOWN stage=failed watchdogArmed=… error=…`, also
  written as a critical kernel record (`/dev/kmsg`) so it stays whole on a console whose lines
  interleave, and waits for the armed watchdog's reset.
  An OpenRC root gets no exit ramdisk: `openrc-init` reboots by itself once the shutdown runlevel
  has left DATA read-only. The exit ramdisk exists on x86-64 and aarch64 only, so a 32-bit
  board runs an OpenRC root.

**DATA encryption.** The signed boot policy's top-level `dataEncryption` (beside `identity` and
`board`; absent is off) is `{"mode": "on", "keyProviders": ["tpm2"], "noProvider": "refuse" |
"plain", "cipher": "aes-xts-plain64" | "xchacha12,aes-adiantum-plain64", "recoveryMemoryKib":
65536..1048576}`, every field required, valid only on a `gpt` board. `cases.json`
`dataEncryption` holds values the device accepts and values it refuses; the assembly checks what it
writes against them. On a `gpt` board the runkit opens DATA in one startup worker before it mounts
it, whatever the policy says:

- A LUKS2 header (either copy) is always honoured. The tokens of the listed providers are tried in
  their order, and the first secret that opens a keyslot gives the volume key. The key goes into
  the worker's keyring as the `logon` key `mica:data`, the writable dm-crypt mapping `mica-data`
  is loaded with it (`:<size>:logon:mica:data`, `allow_discards`, 4096-byte sectors, the payload
  at 16 MiB), and the key is invalidated once the table holds it. DATA is then mounted from
  `/dev/mapper/mica-data`. A header that no provider unlocks, encryption off included, refuses
  the boot (`DATA is locked`); it is never formatted again. The running system's `mica-deploy`
  reads the same policy type as the runkit, and holds `/mnt/data` to the one partition under
  `mica-data` when the policy has `dataEncryption`, to the mounted partition itself when not.
- With encryption on, no header and a fresh DATA (neither a LUKS2 header nor an ext4 superblock),
  the runkit first checks that the kernel maps the cipher: a table with a throwaway key is loaded
  and discarded unresumed. Then every listed provider that is ready enrols a keyslot with its
  token, a recovery passphrase (8 groups of 5 base32 characters) enrols an argon2id keyslot (time
cost 4, one lane, `recoveryMemoryKib` of memory), the
  header is written, and DATA is mapped, formatted inside the mapping and given the factory
  layout. When no provider enrols, `noProvider` decides: `refuse` leaves DATA untouched and
  refuses the boot, `plain` formats plain DATA. A kernel without the cipher refuses, whatever
  `noProvider` says.
- Otherwise DATA is plain, as before.

Every listed provider is then sealed off, on every path, and a failure to do so is logged. The
console gets `MICA_DATA stage=on|off|locked formatted=… [reason=…] [cipher=…] tpm2=…`. After the
mount the runkit copies SYSTEM's `firmware.json` into DATA's `meta/` when it has none, and keeps a
first format's recovery passphrase in `meta/data-recovery-key` (mode 0600); the passphrase is
never written to the console or a log. An encrypted DATA has no factory reset yet: its boot
writes `"factoryReset": false, "dataEncrypted": true` to `/run/mica/runkit.json` and leaves a
staged reset unapplied; micad refuses a reset there with `data_encrypted`.
The exit ramdisk owns `mica-data` as it owns the verity mappings, and removes it once DATA is
unmounted. The root's own mount of DATA is the one the runkit made: an encrypted product's
`/etc/fstab` names no DATA line, since the root has no device-mapper udev rules and systemd keeps
a `dm-*` device without a name unready, so a line on `/dev/mapper/mica-data` would wait on, or be
stopped with, a device that never appears; the root runs no check on DATA either. The mapping
covers the whole partition at each boot (the segment size is `dynamic`), so a partition grown by
`systemd-repart`, or by `mica-grow-data` on OpenRC, is mapped whole at the next boot, and the
runkit grows the ext4 inside it online (`EXT4_IOC_RESIZE_FS`) once it has mounted it, after the
mount of its own that replays an interrupted grow; a grow that fails is logged and the boot goes
on. The volume is standard LUKS2: `cryptsetup open` with the recovery passphrase opens it.
A keyslot and token another tool adds (`clevis luks bind`, say) stay in the header untouched; the
runkit tries only its providers' token types.

The `tpm2` provider seals 32 random bytes under the TPM's ECC P-256 storage key (recreated from
the standard SRK template at every boot) to PCR 7 and PCR 15 = 0. The session is salted to that
key, with parameter encryption both ways; every response HMAC is checked before the response is
used, and the storage key's name is checked against the token's `mica-srk-name` before a session
is salted to it. The keyslot passphrase is the secret's base64, and the token is a `systemd-tpm2`
one (`tpm2-blob`, `tpm2-pcrs` [7, 15], `tpm2-pcr-bank`, `tpm2-primary-alg` `ecc`,
`tpm2-policy-hash`, `mica-srk-name`). Sealing off extends PCR 15 with the SHA-256 of
`mica-data-unsealed`, so the booted system cannot unseal again.

**Core components at boot.** Each component the device selects from its core set is opened like
the root, a
signed dm-verity mapping `mica-core-<package>` mounted at `/run/mica-core/<package>`, before
anything binds into the root's trees. The runkit then refuses a composition that would shadow a
file (a component path that is not a directory where the root or another component has it, or
anything outside `/usr` and `/etc`), and mounts `/usr` and `/etc` each as a read-only overlay of
the components' trees, in package order, over the root's own, with no upper layer. The files
appear at the paths a package would have used (`/usr/bin/micad`, `/etc/init.d/apid`, the units
and their enablement links). Shutdown releases the component mappings with the root's.

**Trust, and driver extensions at boot.** The kernel checks every root hash signature against
its secondary keyring: its builtin keys and, with mica-linux `CONFIG_MICA_OWNER_KEYRING`, the
owner keyring `.mica_owner`, empty and open until the runkit seals it. The runkit maps the
support image, the root and every core component first, while only the builtin keys are
trusted, and holds their signatures to the system's form as well (6.3). It then adds the certificates enrolled on SYSTEM (`owner-certs/`, in name order;
none at a factory reset boot) with `add_key("asymmetric")` and seals the keyring with
`KEYCTL_RESTRICT_KEYRING`, whether or not one was added; a keyring sealed already counts, and
one it cannot seal stops the boot. A kernel without the keyring trusts its builtin keys alone.
Where the signed boot policy's product section says `ownerEnrolment.requirePhysicalConfirmation`
(absent, nothing is asked), a certificate is added only once it was confirmed on the device's
console: for each one not confirmed at an earlier boot, the runkit prints its SHA-256 and subject
there and waits up to 30 s for Enter, feeding the watchdog. A confirmed one is recorded in DATA
`meta/owner-confirmed.json` and not asked again; one that is not stays out of the keyring
(`unconfirmed`) and is asked again at the next boot. The keyring is sealed after this step as
always. Only then are extensions mapped. The order is in the types (`boot::trust`): a `BuiltinTrust`
admits the system's mappings and is spent by the seal, a process takes only one, and only the
`Sealed` the seal answers admits an extension. The runkit records `/run/mica/trust.json`:
`ownerKeyring` (`sealed` or `absent`) and `ownerCerts`, each with its `sha256`, `state` (`loaded`, `unconfirmed` or
`rejected`) and `reason`.

The runkit picks the builds for the booted kernel: the pending change's when it is paired with
the deployment booting; the pending change's when it is alone, changes this kernel's builds and
a boot of its trial is spent first; else the confirmed ones. Each, in name order, is held to its
descriptor and opened like a core component, a signed dm-verity mapping `mica-ext-<name>`
mounted at `/run/mica-ext/<name>`. Its `manifest.json` is held to the descriptor and to the
kernel's id, release and architecture, and its trees to the manifest: exactly the files it
lists, and nothing but files and directories. A module name or firmware path an earlier
extension carries is refused. One that does not map is `refused`; one that maps and does not
hold is `unused`, and its mapping is released at shutdown; the boot goes on either way. The
modules of those that hold are composed over the support image's in a tmpfs at
`/run/mica-modules` and indexed there by the root's own `depmod`, run as `mke2fs` is above
(`-b` the composition, `-o` the index, search order `updates built-in`, so an extension's module
comes before the support image's of the same name). `/usr/lib/modules` is then a read-only
overlay of the index, the extensions' `modules` trees and the support image's, and
`/usr/lib/firmware` one of the extensions' `firmware` trees over the support image's. A root
without kmod's `depmod`, or an index that fails, composes no extension (all `unused`); with
nothing to compose, the support image's trees are bound as before. Module options and boot loads
go to `/run/modprobe.d/mica-ext-<name>.conf` and `/run/modules-load.d/mica-ext-<name>.conf`. The
record is `/run/mica/extensions.json`: `skipped` when none was mapped at all, `trial` (`paired`
and the change's `id`) when the builds are the pending change's, and per extension its `name`,
`id`, `version`, `state` (`mapped`, `unused` or `refused`) and `reason`. A boot that fails before
the root runs, with a change alone on trial, is that change's, as a core set's is: the deployment
is kept.

**The root interface level.** A `mica/rootfs/v1` root states an `interfaceLevel`, and each core
component the levels it runs on (`root: { min, max }`); a core set whose selection does not run
on a root is not composed over it, and a deployment is not installed with a set that does not
select on its root (6.2). The level moves only when something a core component
relies on from the root changes, so an ordinary root update keeps it. Level 1 is:

- glibc and the libraries `micad` links against (`ldd /usr/bin/micad`), from the Base release;
- the init and its service contract: systemd with `multi-user.target`, or OpenRC with
  `supervise-daemon` and the `default` runlevel, and the services of section 3.8 by name;
- `mica-system`, the D-Bus system bus and `/usr/share/dbus-1/system.d`;
- the root's mount points and runtime directories (`/run/mica`, `/var/lib/mica`, `/mica`);
- the packages built into the root from this repository, at interfaces micad calls:
  `mica-deploy` (its command line and JSON);
- the MQTT packages of mica-pkgs, where the product carries them, at the contract of
  `mica-pkgs:docs/mica-pkgs.md` section 3.

mica-build raises the level whenever one of these changes incompatibly, and a core component
raises its `root.min` when it needs the change. A dependency on a root package outside level 1 is
the component's `requires` (6.2), held only on a root that carries that package.

`crates/lifecycle-sys` is the only crate allowed `unsafe`: typed, bounded wrappers for the
watchdog, loop devices, device-mapper, ext4 project ids and quotas (`FS_IOC_FSSETXATTR`,
`quotactl_fd`), the clock's synchronized bit, `FITRIM`, `BLKSECDISCARD` and the owner keyring
(`add_key`, `KEYCTL_RESTRICT_KEYRING`). The boot/shutdown gate proves every structure
and request number against the kernel headers for x86-64 and aarch64
(`scripts/gate/boot-shutdown/uapi.c`).

### 6.6 NAND boards: the UBI object store

A board whose policy says `storage: "ubi"` keeps its deployments on raw NAND under UBI. The store
is the one of 6.1 and 6.2 (content-addressed, at most two deployments and two core sets, objects
shared between them, the same transactions, records, trials and delta transfer); only where the
large objects live changes, from files on SYSTEM to static UBI volumes. Bad blocks and wear are
UBI's. A reader that does not know `storage` refuses a `ubi` policy rather than misreading it,
because the policy's unknown fields are refused.

**The policy.** On `ubi`, `board` carries `ubi: { "mtd": <name> }`, the MTD partition that holds
the UBI device (1 to 63 of `A-Z a-z 0-9 . _ -`), optionally `ubi.storeReserve`, the bytes DATA's
growth leaves to the store (from `reserves.system` to 4 GiB; below), and neither `partitions` nor `records`; the
policy carries no `systemPartUuid` or `dataPartUuid`. `boot` is `uboot-fit`, `dataQuotas` is
`false` (UBIFS has no project quotas), `reserves.esp` is refused (there is no ESP), and the board
declares its other `reserves` (the defaults are sized for disks). Its `firmware` target is
`mtd-loader`:

```json
{ "format": "mtd-loader", "partition": "<MTD partition name>", "maxBytes": <1 to 64 MiB> }
```

mica-deploy admits a firmware receipt for it and reads it back from the start of the partition,
passing over bad erase blocks, and never writes it: a loader on NAND is replaced by the recovery
package. Every other MTD region the board's first-stage loader fixes is the image producer's;
the device knows only the UBI partition.

**Volumes.** The names are fixed; an id is the lowercase hexadecimal SHA-256 id of its signed
document (6.2).

| Volume | Kind | Holds |
| --- | --- | --- |
| `system` | dynamic, UBIFS | SYSTEM's small files: `deployments/<id>.json`, `roots/<rootId>/rootfs.roothash{,.p7s}`, `kernels/<kernelId>/support.roothash{,.p7s}`, `sets/core/` (the signed sets, `state.json`, `objects/<componentId>/core.roothash{,.p7s}`), `extensions/` (`state.json`, `objects/<extId>/ext.json` and `ext.roothash.p7s`), `owner-certs/` |
| `data` | dynamic, UBIFS | DATA; empty in the factory image, grown once at the first boot (below) |
| `records-a`, `records-b` | dynamic, one LEB each | The two boot record copies |
| `k-<kernelId>` | static | The kernel's `boot.itb` |
| `s-<kernelId>` | static | The kernel's `support.img` |
| `r-<rootId>` | static | The root's `rootfs.img` |
| `c-<componentId>` | static | A core component's `core.img` |
| `x-<extId>` | static | A driver extension's `ext.img` |
| `p.<name>` | static | The object `<name>` while it is written |

A static volume's data size is exactly the signed length of its object. An object is written
under the transaction lock as a file is (6.3): a leftover `p.<name>` is removed, `p.<name>` is
created static at that size, filled through the volume update (`UBI_IOCVOLUP`), read back whole
through its character device and checked against the signed digest, then renamed to `<name>` in
one volume-table update. An existing `<name>` is reused only when it is static, neither corrupted
nor marked mid-update, of the signed size and of the signed digest. Collection and `gc` remove
volumes (`UBI_IOCRMVOL`) as they remove files, after the records stop naming them: every `p.*`,
and every `k-`, `s-`, `r-` or `c-` volume no retained deployment or set names; an `x-` volume
goes with its driver extension (6.3). No other volume is touched. An object costs its size rounded up to whole LEBs; installation keeps `reserves.system`
free in the UBI device's available LEBs, and a download keeps `reserves.data` on DATA. Delta
transfer reads its seeds from the object volumes' character devices.

**Acquisition into the store.** `fetch`, `set-fetch` and `import` write each object the store
keeps in a static volume (`r-`, `s-`, `k-`, `c-`) straight into it, the same way, as it arrives:
a whole download, a delta assembled chunk by chunk, or the archive's bytes, through `p.<name>`,
read back against the signed digest before the rename. DATA holds only the descriptors, the
small objects SYSTEM keeps as files (signatures, a set's envelope, the components an archive
carries beside its deployment) and at most one chunk. A `p.<name>` that fails is removed with
its erase blocks; one a power cut leaves marked mid-update is removed by the next write, so a
power cut loses only the object in flight, and the objects already renamed are reused. Before
writing, an acquisition holds the objects to installation's rule (the UBI device keeps
`reserves.system` free after them); a `fetch` or deployment `import` that does not fit first
retires the fallback and collects what only it held, as installing would (SYSTEM writable for
that step), and is refused if it still does not fit. The running deployment is never touched;
an explicit `rollback` is lost from that fetch rather than from the installation. Collection
and `gc` keep the objects of the descriptors staged in `verified/`, and the sets' collection
keeps their components; `discard` removes the staged descriptors, then every object volume
nothing holds.

**DATA growth.** UBIFS fixes its largest size when it formats a volume, and it formats an empty
one at its first mount, so DATA is sized once, before that mount. When the policy carries
`ubi.storeReserve`, the runkit, before it mounts DATA, has a supervised startup worker look at
`data`: it must be a sound dynamic volume; if any of its LEBs is mapped (`UBI_IOCEBISMAP`), it
is formatted and keeps its size; otherwise it is resized (`UBI_IOCRSVOL`) to its LEBs plus the
device's available LEBs less `storeReserve` rounded up to whole LEBs, when that adds at least one.
The growth only adds, and a formatted DATA is left as it is; a power cut before the
mount repeats it, with nothing left to add. A failure is logged, and DATA mounts at the size it
has. The available LEBs at the first boot already exclude the factory deployment and core set,
so `storeReserve` covers what the store has not yet written: the next deployment and core set
and `reserves.system`. Without `storeReserve`, DATA keeps the size the image gives it.
`mica-deploy status` on a `ubi` board reports `ubi`: `lebBytes`, `availableLebs`, `dataLebs`,
`systemReserveLebs` and, when the policy carries it, `storeReserveLebs`.

**DATA at a factory reset.** Before the growth, a boot that carries out a factory reset (3.7)
empties `data` with a volume update of no bytes, which unmaps every LEB and keeps the volume's
size; UBIFS formats the empty volume at the mount, and the growth after it finds an empty volume
with nothing left to add. An update a power cut interrupts leaves its marker, and the next boot
empties the volume again. A volume that is absent or static is not emptied, and DATA is erased
in place once mounted.

**Records.** The format is the FIT one, unchanged: a copy is 65536 bytes, the CRC-32 of bytes 5
onward in bytes 0 to 3, a flag in byte 4, then `mica_entries=v1|...` and zeros, and the active
copy is chosen by U-Boot's redundant-environment rule. Copy A is the first 65536 bytes of
`records-a`, copy B of `records-b`. For every reader, a copy whose volume cannot be read whole
(corrupted, or marked mid-update) is an invalid copy, as one whose CRC fails, so the other copy
holds. Every writer changes LEB 0 of the inactive copy's volume atomically with 65536 bytes:
mica-deploy with the atomic LEB change (`UBI_IOCEBCH`), micaboot with U-Boot's `ubi_leb_change`,
which has the same semantics. Neither uses a volume update, which unmaps every LEB first. An
interrupted write leaves the old copy or the new one; mica-deploy reads a copy back before it
counts.

**Boot.** The kernel's built-in command line carries `ubi.mtd=<name>`, the policy's `ubi.mtd`
(and `mtdparts=` when the partitions are not in the device tree), and the kernel attaches UBI
before init; a FIT board's kernel forces its built-in command line, and the loader adds nothing.
The runkit attaches nothing: it takes the UBI device whose MTD partition is the policy's, mounts
`ubiN:system` read-only and `ubiN:data` read-write without quotas, and opens the root, the
support image and each selected core component as a `ubiblock` of its static volume (checked
static, sound and of its signed size) under a signed dm-verity mapping, as it opens a loop device
on a disk board. A UBI board gets no exit ramdisk whatever its init: there is no loop device or
disk to release, and the root's own shutdown leaves UBIFS read-only before it reboots; the
shutdown helper accepts a `ubiblock` under a MICA mapping as it accepts a loop device. A
confirmed deployment that failed is retired in the records volumes. mica-deploy requires
`/mnt/system` and `/mnt/data` to be the UBIFS mounts of `ubiN:system` and `ubiN:data` of that UBI
device, and remounts SYSTEM writable only inside an operation, as on a disk. micad reports the
`system` and `data` tiers as those volumes, of role `ubifs` and without partition sizes.

**micaboot over UBI.** The loader arms the watchdog; attaches the UBI partition; reads
`records-a` and `records-b` (`ubi read`), chooses the active copy and the next deployment by the
same rules as on a disk board; when the chosen record is on trial, decrements its attempts and
writes the result to the inactive copy (`ubi_leb_change`, above) before launching anything,
launching nothing if that write fails; reads `k-<kernelId>` whole (`ubi read`, at most its FIT
limit); checks the FIT's hashes (`verify=yes`) and, with `bootTrust` `fit`, its signature; sets
`/chosen/mica,deployment-id` to the deployment's id; and boots it. A confirmed deployment that
fails to launch is retired in the records as on a disk board.

**Kernel options.** A UBI board's kernel carries MTD with its SPI-NAND (or NAND) controller and
`MTD_SPI_NAND`, `MTD_UBI`, `MTD_UBI_BLOCK`, `UBIFS_FS`, `SQUASHFS` with the compressors of the
images it opens, `BLK_DEV_DM`, `DM_VERITY` with `DM_VERITY_VERIFY_ROOTHASH_SIG` and the
system trusted keyring holding the root-hash signing key, and a watchdog driver; all built in,
since nothing is loaded before the root.

## 7. Building, checking and releasing

The host needs docker with buildx, bash, git, make, curl and jq: every compile, pack and gate runs
in the images of `locks/mica-build-env.lock`. `make help` lists the targets.

```sh
make deps                  # every lock and pin, verified against its release
make check                 # lint, UI contract, Rust gate, boot/shutdown, IO faults
make deb MICA_ARCH=amd64   # the archives and core components, in _out/debs/<arch>/pool
make package-gate          # the package rules over both pools
```

### 7.1 Conventions

- Rust edition 2024, `rust-version` equal to the locked rustc (1.99; the gate holds them equal).
  `[workspace.lints]` makes every warning an error, forbids `unsafe` everywhere except
  `lifecycle-sys`, and denies `unwrap`, `expect` and `panic!` outside tests; an invariant the
  types cannot state is `expect("INVARIANT: ...")` with a local allow.
- No source file over about 600 lines: a module splits by responsibility into `foo/`, its tests
  into `foo/tests.rs`; an integration test that splits becomes `tests/<name>/main.rs`.
- One implementation per job: `mica-fs` for durable files (atomic replace, directory sync,
  bounded reads), `micad-settings` for the rules apid and micad share, aws-lc-rs as the only
  crypto library (rustls, digests, HMAC, random, Ed25519, X25519). The password hashes are their
  own crates: argon2id for the admin password and the device credential, bcrypt for the transient root password, the hash
  `/etc/shadow` and the SSH server's `crypt(3)` read.
- AWS-LC seeds from the kernel's `getrandom` alone: `.cargo/config.toml` builds it with
  `AWS_LC_SYS_NO_JITTER_ENTROPY=1`, because its default CPU-jitter seed fails its health test on
  coarse counters (the RK3576's 24 MHz) and AWS-LC then aborts the process on its first draw.
  `micad-settings` checks it.
- `Cargo.lock` is committed and every build is `--locked`. Release builds are stripped,
  whole-program LTO in one codegen unit, optimized for size.
- Shell is bash with `set -euo pipefail`, and never an early-exiting reader on the right of a
  pipe.

### 7.2 Gates

| Gate | Checks |
| --- | --- |
| `make lint` | The shell rule above |
| `make apid-ui-build-contract-test` | The console builds as production assets; its lint, types and tests |
| `make rust-gate` | Each producer's upstream version is its binaries' crate version (or that crate is fixed at 0.0.0) and `mica-inputs` names their cargo closure; `rust-version` is the locked rustc; fmt, clippy, nextest, doctests, cargo-deny, cargo-shear, typos; the committed OpenAPI document is what `mica-apid --openapi` prints |
| `make boot-shutdown-test` | The boot and shutdown suites and the UAPI proof (`--arm-abi` adds aarch64) |
| `make file-transaction-faults` | mica-deploy's transactions interrupted at every IO |
| `make dbus-policy-test` | The micad bus policy against a real bus (root, host `dbus-daemon`) |
| `make pool-guard` | Before a push: a fresh amd64 pool against the latest release (`mica-tools pool guard`, as CI's gate does), so a producer whose inputs changed since its version was published is caught until its version is bumped; amd64 alone, for the local arm64 build is a cross build |
| `make package-gate` | Pool rules (names, architecture, no commit stamp, no path in two packages, copyright, no conffiles, POSIX maintainer scripts); the declared packages and core components at their versions and no other item, each core record an unsigned `mica/core/v1` naming its own image, exact dependency versions, enablement links, nothing outside `/usr` and `/etc` in a component, component hash trees that verify, and one producer per pool rebuilt on an empty-cache builder to the same bytes (the core components' on the first pool) |

### 7.3 Producers and versions

A producer is a directory of `pkgs/`: `mica-inputs` (its packages and the tracked paths that
decide their bytes: the crates of its binaries, the workspace manifest and lock, the packing
scripts, less tests and examples), `producer.env` (`ENABLEMENT`, the enablement links each
package ships; `CONTEXTS`, extra build contexts such as `crates/*/dist`), `prepare.sh`, a
`Dockerfile` and, per package, one `control/<package>.control` for a Debian package or one
`core/<package>.json` for a core component (package, version, `sourceDateEpoch`, features, needs,
root interface range); `pkgs/copyright` is shared.

| Producer | Binaries | Packages |
| --- | --- | --- |
| `micad` | `micad` | core components `micad`, `mica-apid-ui` |
| `deploy` | `mica-deploy` | `mica-deploy` |
| `lifecycle` | `mica-runkit` (static) | `mica-lifecycle` |

`scripts/deb/build.sh` builds one producer for one architecture: its `prepare.sh` compiles the
binaries with `scripts/build/build-deb.sh` in the rust image of the host architecture (native on
an arm64 runner, cross-compiled otherwise, never emulated), into a target directory of its own,
and its `Dockerfile` packs them with `mica-tools deb pack` in the base image of the target
architecture, so `${shlibs:Depends}` is resolved against the target's libraries. A core component is staged and
packed by `scripts/deb/core-image.sh` in the pinned alpine image on the build platform: squashfs
(zstd, one processor, root ownership, no xattrs) and its dm-verity hash tree, salted with the
squashfs's own sha256, and the canonical record. Every mtime is `SOURCE_DATE_EPOCH` and no field
names a commit.

A Debian package's version is `<major>.<minor>.<patch>-<revision>` and a core component's
`<major>.<minor>.<patch>`; the upstream part is the crate version of its binaries, and the whole
version is printed by `--version`. The `mica-deploy` crate is the exception: it is fixed at
0.0.0, because rustc folds a crate's version into its symbol hashes, so a version bump alone
would move the bytes of the static `mica-runkit` built from it, and with them every product's
kernel object. Its producers' versions (`deploy`, `lifecycle`) are their control files' alone,
and `mica-deploy --version` prints the upstream part of the package version the build compiles
in (`MICA_PACKAGE_VERSION`). The runkit's bytes move only with its source, the crates and lock
entries it is built from, or the toolchain. A source change bumps the upstream part and resets
the revision to 1; a packaging-only change bumps the revision. Because the workspace manifest and
lock are every producer's input, a version bump moves every producer's version. `mica-tools pool guard` compares each archive with the newest release: at a released
version the inputs and bytes must be identical, a higher version is new, a lower one is refused.
A locally cross-built arm64 archive differs from the native one a release carries, so the arm64
half is the CI's to judge.

### 7.4 CI and releases

`ci.yml` runs on every push to `main` and every pull request: `make deps`, `make check` and
`make dbus-policy-test`, then a native amd64 and arm64 build, pack and package gate with its
rebuild, then both pools gated together without a rebuild and every archive put to
`mica-tools pool guard`. It publishes nothing.

A release is named by its UTC minute, `YYYYMMDD-HHMM`, and cut on a commit of `main` with
`gh release create <YYYYMMDD-HHMM> --target <commit>`. `release.yml` builds and gates the tag,
then `scripts/build/release.sh` pushes the pools as `ghcr.io/micaoss/mica-core:pool.<arch>.<tag>`
(one layer per archive and two per core component, its image and its record, each annotated
with its producer's inputs hash; a component's layers are `application/vnd.mica.item.core.img`
and `application/vnd.mica.item.core.json`) and attaches:

| Asset | Content |
| --- | --- |
| `mica-core.lock` | `mica-lock v1`: the `release` row, a `pool` row per architecture by digest, a `package` row per package and architecture (version and sha256), and per core component and architecture an `item core.img` row (version and the image's sha256) and an `item core.json` row (version and the record's sha256) |
| `SHA256SUMS` | The sha256 of `mica-core.lock` |

A consumer commits `mica-core.lock` unchanged with a pin naming the release and the sha256 of its
`SHA256SUMS`, and takes each archive from its pool by the package row's digest and each core
component's record and image by their item rows' digests; the record names the same image digest.

### 7.5 Moving an input

Replace `locks/<repository>.lock` with the release's lock and `locks/pins/<repository>.pin` with
the release and the sha256 of its `SHA256SUMS`, together and nothing else; `make deps` must pass.
`bin/mica-tools` is a copy of the pinned mica-build-tools bootstrap, which checks the pinned
commit out into the ignored `repos/`.

### 7.6 Running the daemons locally

Never against the host's bus or files. Start a private `dbus-daemon --session`, and run micad
with `MICAD_BUS=session MICAD_DRY_RUN=1` and settings and config paths in a temporary directory;
apid joins with `APID_BUS=session` and its own listeners and state directory. The e2e suite
(`crates/mica-apid/tests/e2e`) does exactly this. The console develops with `bun run dev:bare`
under `crates/mica-apid/ui`; the shipped build is always `crates/mica-apid/ui/build.sh` in the
base image.
