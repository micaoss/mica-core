# Device code and default access point

A device's code names it by its hardware. It is printed on the device's label, shown on the
device's own console (the login prompt, `docs/mica-core.md` section 3.8)
and survives reflashing. The code also gives the access point's default SSID, so a label tool
prints both from the code alone. micad implements both derivations in
`crates/micad/src/device_code.rs`.

The access point's default key is not derived from anything: it is a random key each device draws
at first boot (section "The key"). No image carries a secret shared by the devices of a product.

## Where the code comes from

Each board declares one source in `/usr/share/mica/device-code.conf`, as one line
`source=<name>`. There is no fallback list: a source that appeared after a reflash would change
the code, and the printed label would no longer match.

| Source | Value read | Not a value |
| --- | --- | --- |
| `emmc-cid` | `/sys/block/mmcblkN/device/cid` of the lowest-numbered block device whose `device/type` is `MMC` (SD cards are `SD`) | absent; all `0` |
| `dt-serial` | `/sys/firmware/devicetree/base/serial-number`, without NULs | empty; all `0` |
| `dmi-serial` | `/sys/class/dmi/id/product_serial` | "To be filled by O.E.M.", "Default string", "System Serial Number", "Not Specified", "None", "0" (any case); all `0`; all `F` |
| `dmi-uuid` | `/sys/class/dmi/id/product_uuid` | `03000200-0400-0500-0006-000700080009` (AMI); all `0`; all `F` |
| `mac` | The address of the Ethernet link (`type` 1) whose `device` path sorts lowest, among links that are permanent (`addr_assign_type` 0), not wireless, not under USB, and not locally administered | no such link |
| `random` | `/mnt/data/meta/device-code`: 64 lower-case hex characters, a seed micad draws once from the kernel's CSPRNG | absent; anything else; a file not owned by micad's user or readable by group or others |

The raw value is the text read, with surrounding whitespace and NULs removed. It is not otherwise
changed. A missing file, an unknown source or no value means the device has no code.

`random` is for a board whose hardware holds no secret, such as a cloud VM, where a DMI UUID is
readable by whoever runs it. When the board declares it and DATA holds no seed, micad draws 32
bytes at startup, before anything reads the code, and writes their hex root-only (0600, staged,
synced, renamed, `meta/` synced). A seed already there is never replaced, even an unreadable one.
The seed survives reboots and updates. A factory reset that formats DATA removes it, so the next
boot draws a new code. A `random` code is not logged and not put on the login prompt, which a
cloud copies to its serial output: the prompt says to run `sudo mica internal device-code` after login.
A device that declares `random` and cannot read its code is not claimed: `GetDeviceCode` answers
the gate `unavailable`, and `POST /api/v1/setup` answers 503 `device_code_unavailable`.

## The code

1. `d = SHA-256("mica-device-code-v1" || 0x00 || source || 0x00 || raw value)`, where `source`
   is the name from the table.
2. The first 50 bits of `d`, read most significant bit first, become 10 characters of the
   alphabet `23456789ABCDEFGHJKLMNPQRSTUVWXYZ`, 5 bits each.
3. A Luhn mod 32 check character over those 10 characters follows. Walking from the last data
   character to the first, the factor alternates 2, 1, 2, …. Each product `factor × index` adds
   `product / 32 + product % 32` to the sum. The check character is the one at index
   `(32 − sum % 32) % 32`. It catches every single wrong character and every swap of two
   neighbours.

The canonical code has 11 characters. The printed form groups them 4-4-3: `DFN4-L34C-T8N`.
Readers drop dashes and spaces, upper-case the rest, and verify the check character.

## The SSID

1. `s = SHA-256("mica-ssid-v1" || 0x00 || canonical code)`.
2. The first 20 bits of `s` become 4 characters of the same alphabet, as in the code.

The default SSID is `mica-` followed by those 4 characters: `mica-789Z`. It repeats none of the
code's characters, and the code alone still gives it, so a label tool needs nothing else.

What the SSID reveals: it is a public function of the code, so it keeps about 2^30 of the 2^50
codes consistent with it. It says nothing about the key, which is not derived from the code.

## The key

The default key is 16 characters of the code's alphabet (80 bits) that micad draws from the
kernel's CSPRNG at first boot and keeps root-only on STATE (`secrets/ap-psk` beside the settings).
It is the device's own: nothing derives it, and no image or label carries it. A factory reset makes
a new STATE, so the next boot draws a new key.

## When the key is used

The access point's key is, in order:

1. `wifi.ap.psk`, the user's key, when it is set (`pskSource: "settings"`);
2. while the device is unclaimed, the key drawn at first boot (`"generated"`).

A claimed device runs its access point only on the user's key. Claimed with `wifi.ap.psk` unset,
the access point is stopped and `wifi.ap.mode` is kept; the live state reports `accessPoint`
`stopped` with `reason` `key_required`, and setting a key brings the access point back with no
other step. An open access point (`security` `open`) is the user's choice and uses no key, claimed
or not; `pskSource` is then `null`.

`POST /api/v1/setup` takes the user's key as `apPsk` and writes it with the claim
(`docs/mica-core.md` section 4). Without it the access point stops at the claim, so a caller
whose address is on the access point's subnet while the access point is on must send it, or the
claim answers 422 `ap_key_required`: the claim never cuts its own connection. `GET
/api/v1/session` tells the setup page in advance (`apPsk` `required` or `optional`).

Before the claim, whoever has the device in hand learns the generated key two ways:

- the login prompt on the device's console shows `Wi-Fi: <SSID>` and `Wi-Fi key: <key>` beside the
  device code, while the access point runs on that key; the lines go within seconds of the claim,
  without a reboot. The prompt file is root's alone;
- BLE provisioning's `getStatus` sends it to the phone in the unclaimed window
  (`docs/ble-provisioning.md`), so the phone can join the access point.

Nothing else serves it: no API route, no log line of micad's or apid's and no audit record carries
it. A configuration reset keeps the administrator and `wifi.ap.psk`. The default SSID is the code's
whenever `wifi.ap.ssid` is unset; without a code, it comes from the device identifier. A board
that declares a source whose value is unusable is logged by micad.

## Security

`wifi.ap.security` is `wpa2-wpa3` by default: WPA2-PSK and WPA3-SAE side by side, with management
frames protected when the client can (`ieee80211w=1`). A WPA2-only client joins with the same key;
a WPA3 client uses SAE, which resists offline guessing from a captured handshake.

The mix needs SAE in access-point mode and the management-frame cipher, which micad reads from
`iw phy <phy> info` at each apply, and a passphrase rather than a raw PMK. Without them the access
point runs as `wpa2-psk`, and the live state reports `security` `wpa2-psk` with `securityReason`
`no_sae` (the radio lacks SAE or the cipher), `sae_unknown` (the radio could not be asked) or
`raw_pmk` (the key is a 64-digit hex PMK). An explicit `wpa2-psk` or `open` is kept as it is.

## Tools

- `mica internal device-code` prints this device's code and its source: `DFN4-L34C-T8N (emmc-cid)`.
- A label tool needs only the code: the SSID is a function of it (section "The SSID"). The label
  carries no key.

## Test vectors

The raw values are invented.

| Source | Raw value | Code | SSID |
| --- | --- | --- | --- |
| `emmc-cid` | `150100444a54443452a1b2c3d4e5f600` | `DFN4-L34C-T8N` | `mica-789Z` |
| `dt-serial` | `a5f2c3d4e5f60718` | `LSZJ-2L3T-WFG` | `mica-95SV` |
| `dmi-serial` | `MXQ1234567` | `Y9E3-49ET-BKD` | `mica-XE9C` |
| `dmi-uuid` | `4c4c4544-0042-3510-8051-b4c04f4e3332` | `LVVA-BBQD-8Y4` | `mica-2Y83` |
| `mac` | `00:1a:2b:3c:4d:5e` | `RYP7-3EEM-S8X` | `mica-VST3` |
| `random` | `000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` | `WU2B-TGPN-XDR` | `mica-W95C` |

`device_code::tests::the_documented_vectors_hold` checks this table.
