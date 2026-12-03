# chrono to time

Status: decided by the user (chrono-20261203), in progress on the 0.0.10 line. `deny.toml` ignores RUSTSEC-2026-0543 (chrono unmaintained, every version, no fixed release) until chrono has left the lock.

## 1. Choice

`time` 0.3, not jiff. Both print every byte format below identically, and neither needs a time-zone database, since every time here is UTC. micad and mica-apid already link `time`, through x509-parser and rcgen, with the `std`, `formatting`, `parsing` and `macros` features already enabled. So the move adds no crate to an image, while jiff would add two crates and about 200 KB to micad. The advisory lists both as the alternatives.

## 2. One module

`micad_settings::stamp` holds the wall clock and every text form of a time that leaves micad or mica-apid. Every call site goes through it, so the swap of the library is contained in that module and in `configuration/window.rs`, which does the calendar arithmetic.

| Function | Bytes | Used by |
| --- | --- | --- |
| `rfc3339_secs` | `2026-11-17T14:04:18Z`, fraction truncated | the audit ring's `ts`; every API `date-time` member in whole seconds: uplink `since`/`lastChange.at`, `checkedAt`, `collectedAt`, integrity `checkedAt`, the update snapshot's `since`/`at`/`until`, the boot time, the certificate's `notBefore`/`notAfter` |
| `rfc3339_millis` | `2026-11-17T14:04:18.403Z`, always three digits, truncated | task `createdAt`/`startedAt`/`finishedAt` |
| `http_date` | `Tue, 17 Nov 2026 14:04:18 GMT` | the SSDP `DATE` header |
| `basic` | `20261117T140418Z` | the support archive's file name |
| `parse_rfc3339` | any RFC 3339 offset, `T`/`t`/space, `Z`/`z`, a fraction | integrity staleness, the archive name, tests |
| `from_unix`, `unix`, `unix_micros`, `whole_seconds`, `clock_face` | numbers, `HH:MM` | certificate validity, the provisioning label, the apply queue's boot id, `waitedSeconds`, tests |

## 3. Tests that pin the bytes

They were written first and run green on chrono, then unchanged on `time`:

- `stamp::tests`: each format at 0 ns, 1 ms, 400 ms and 999 999 999 ns (never rounded up). One-digit fields are padded, and every day and month name is English. Parsing covers every accepted spelling, and a refusal list covers what is not RFC 3339. A leap second (`:60`) is left out: no writer of ours makes one, and chrono, time and jiff each treat it differently.
- `configuration::tests`:
  - Window decisions at their edges: a window over midnight, over the week's end, from the week's first minute, start equal to end (24 hours), over the leap day 2028-02-29, and over a year end. Every day name is matched to its weekday.
  - The last crossing of a check anchor across a month end, a leap day and a year end.
- mica-apid: integrity staleness exact to the second (offsets count), and the archive name of an offset time and of one that does not parse.

## 4. Commits, each gated

1. Every producer 0.0.10.
2. `stamp` and the tests above on chrono, with every call site moved onto it.
3. `stamp` and `window.rs` on `time`, and chrono out of the three `Cargo.toml` files and the workspace.
4. The `deny.toml` ignore removed, and crypto-bigint off its yanked 0.7.6.

No stored file holds a chrono-specific format, so no device data migrates.
