# `scootie-cli`

The on-device bus CLI client (applet `cli` in `/usr/bin/scootie`, invoked via
`/usr/bin/scootie-cli`). Every command is also summarized by `scootie-cli help`
and `scootie-cli help <command>` (or `<command> --help`).

Pass `--socket PATH` before the command to talk to a bus socket other than the
default (`/run/scootie/bus.sock`). Exit codes: `0` on success, `1` on runtime
or broker error, `2` on usage error.

## Operational commands

```sh
scootie-cli status                          # vehicle, motor, batteries, cellular, GPS, faults
scootie-cli battery [status] [0|1|aux|cb …] # pack charge, electrical readings, faults (alias: batteries)
scootie-cli version [status]                # MDB/DBC, nRF, ECU, battery, and OTA versions
scootie-cli lock | unlock | open            # guarded vehicle/seatbox commands (Origin::Local)
scootie-cli vehicle [status|lock|unlock|open]
scootie-cli modem [status|enable|disable]   # cellular status or enable/disable request
scootie-cli modem apn [get|set <APN>]       # read or set cellular.apn ("" clears override)
scootie-cli gps [status]                    # receiver state, fix, satellites, coordinates
scootie-cli faults [GROUP …]                # active faults (default: all 10 fault groups)
scootie-cli fault [list [GROUP …]]
scootie-cli fault raise <GROUP> <CODE>      # raise a fault in GROUP
scootie-cli fault clear <GROUP> <CODE>      # clear a fault in GROUP
scootie-cli settings [list]                 # list all settings (k=v lines)
scootie-cli settings get [KEY …]            # bare value for one key; k=v lines for multiple/all
scootie-cli settings set <KEY> <VALUE>      # write validated setting to broker
scootie-cli diag battery|version|modem|gps|faults […]
```

- `lock`, `unlock`, and `open` send untagged local commands on `scooter:state`
  (`lock`/`unlock`) or `scooter:seatbox` (`open`). Because the connection is on
  the local bus socket (`Origin::Local`), `scootie-vehicle` authorizes them
  with local owner authority without requiring an active BLE session.
- Default fault groups queried by `faults`: `vehicle`, `engine-ecu`,
  `battery:0`, `battery:1`, `aux-battery`, `cb-battery`, `internet`,
  `keycard`, `ble`, `system`.

## Low-level bus and bench commands

```sh
scootie-cli broker [status]                 # prints settings-ready=<bool> seeded-fields=<n>
scootie-cli keys                            # list all StateKey wire names and owners (offline)
scootie-cli get <STATE_KEY>                 # print raw state hash (k=v lines)
scootie-cli push <STATE_KEY> k=v [k=v …]    # push fields to a state key
scootie-cli seed <STATE_KEY> k=v [k=v …]    # seed fields only if absent
scootie-cli watch <STATE_KEY> [FIELD]       # stream state changes until interrupted
scootie-cli queue send <QUEUE> <PAYLOAD>    # push payload onto a bus queue
scootie-cli queue recv <QUEUE> [WAIT_MS]    # pop payload from a bus queue
scootie-cli rpc call <METHOD> [PAYLOAD]     # call a broker/service RPC (5000 ms deadline)
scootie-cli button <press|release|tap|double-tap> <brakeleft|brakeright|brakes>
```

- `button` also accepts joined forms such as `button double-tap-brakeleft`; it
  injects dashboard input state and `buttons` topic edges atomically for bench
  testing (not hardware GPIOs).

## OTA updates

```sh
scootie-cli ota install <source> [--component mdb|dbc] [--swu PATH]
```

Queues `ota-install:<source>` (or `ota-install:<source>\n<swu>` when `--swu` is
supplied) on `scooter:update:<component>` (`--component` defaults to `mdb`).

- `<source>` may be a local path, a `file://` URL, or an `http(s)://` URL:
  - **Local `.zck`:** served in place through `scootie-update`'s loopback range
    server; requires its paired delta `.swu` beside it with the same stem or
    named via `--swu PATH`.
  - **Local `.swu`:** installed in place (a sibling `.img.zck` of the same stem
    is used as the delta body when present).
  - **Remote `http(s)://` `.swu`:** online delta install (remote `.zck` is
    refused).
- Optional `#sha256=<64 hex>` (or `:sha256:<64 hex>`) suffix attaches an
  expected digest. Local file digests are checked by the CLI before queuing;
  remote digests are verified by `scootie-update` after fetch
  (`ota` → `error:<component>` = `checksum-mismatch` on failure).
- On acceptance the CLI prints `ota install accepted` (`component`, `source`)
  and exits `0`; monitor `ota` → `status:<component>` for completion.

## nRF52 firmware

```sh
scootie-cli firmware status                 # update status + reported nRF version
scootie-cli firmware update                 # flash the newest shipped zip pair
scootie-cli firmware force-install <path>   # flash exactly the zip you name
```

All three speak to the bluetooth service on the `scooter:bluetooth` queue.

### `firmware status`

Prints `firmware-update-status` (from the `ble` state key) and the nRF version
the service reports (`system` → `nrf-fw-version`). Both print `unknown` until
the service has published them.

Status values: `idle`, `checking`, `updating`, `recovering`, `success`,
`error`, `failed:manifest`, `failed:nrfupdate`, `failed:dfu`,
`failed:reconnect`, and `failed:file` (see below).

### `firmware update`

Queues `firmware-update`. The service flashes the newest zip pair in its
firmware directory (`/usr/share/nrf-fw`) **without comparing versions** — use
it to reflash a device that is already up to date, or when migrating older
`v1.12.x` / `v2.x-ls` / earlier `v1.0.x-sct` firmware to `v1.0.2-sct`. It does not let you
pick a file; use `force-install` for that.

### `firmware force-install <path>`

Queues `firmware-update-file:<absolute path>` for the zip the user names. This
is the explicit, no-questions path: **no version is ever compared**, and the
named file is what gets flashed. The service replays the payload verbatim.

Before anything is queued the CLI checks the path and refuses locally when it
is:

- missing (no such file),
- not a regular file (a directory, a device, `std::fs::metadata` says so),
- not a `.zip`,
- unreadable (`File::open` fails).

A refusal prints the reason, exits non-zero, and sends nothing. An empty
argument or more than one argument is a usage error, also non-zero.

On acceptance the command prints exactly what it queued: the queue, the
payload (with the path resolved to an absolute path), and whether the service
will flash one zip or a pair. If both `<prefix>-bl-<version>.zip` and
`<prefix>-app-<version>.zip` exist beside the named file, the service treats it
as a shipped pair and flashes both halves through its staged flow; the CLI
reports the pair and the two paths. A lone half is flashed as a single zip.

The service re-checks the path before running the DFU tool. A path that is
missing, non-regular or unreadable at that point sets `firmware-update-status`
to `failed:file`; the tool is not run, no power inhibitor is taken, and the
reason is logged.
