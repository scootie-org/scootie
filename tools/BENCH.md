# BENCH — scootie board bring-up and hardware checks

Hardware bench runbook. It pairs with `tools/bench-check.sh` (the executable,
read-only probe set covering 18 observation rows). No row here should be
reported as passing unless it was **observed on the board**.

## Safety and prerequisites

- **Nothing in this file or in `bench-check.sh` flashes, reboots, writes or
  reconfigures a board.** Board access is `ssh` + `scootie-cli get`/`status`.
  Flashing is destructive and requires explicit operator confirmation.
- Workstation -> board: `root@192.168.7.2` (DBC) / `root@192.168.7.1` (MDB).
  The script passes `-F /dev/null` to `ssh`.
- The board needs `/usr/bin/scootie-cli` for rows 2/3/4/5 and the bus socket
  `/run/scootie/bus.sock`.
- Run: `tools/bench-check.sh --board dbc|mdb`, or `--ip ADDR`. `--self-test`
  touches nothing and prints all 18 rows **NOT-RUN**; exit codes are 0 (all
  executed rows pass, SKIP allowed), 1 (a probe failed) and 2 (board
  unreachable, every row printed NOT-RUN).

## Bring-up order and expected observables

Do these in order; each section lists what to run and what a healthy board
shows.

### 0. Flash and first boot

- A/B slot model: each slot is an ext4 partition carrying kernel, DTB,
  initramfs and `os.squashfs`; SWUpdate writes the inactive slot and
  `scootie-update` flips `mender_boot_part`; the previous slot is the rollback.
- U-Boot guards a missing load: on failure it prints
  `scootie: NOT booting: <what> did not load (slot N)` and stops
  (`meta-scootie/recipes-bsp/u-boot/u-boot-imx/common/0005-add-ramdisk-load-to-mender-bootcmd.patch`).
  That string is pre-boot — only the serial console can show it.

### 1. Pre-userspace -> userspace hand-over

- `/init` writes two `/dev/kmsg` markers: `scootie: /init entered` and
  `scootie: /init handing over to switch_root`
  (`meta-scootie/recipes-core/scootie-ramdisk-init/files/init`).
- `dmesg | grep 'scootie:'` must show both, plus the grow-data lines.
- Probe: row 13.

### 2. Supervisor and the bus

- `rc.init` builds the supervision tree in `/run/service` from
  `/etc/s6-rc/compiled` and brings up the `default` bundle
  (`meta-scootie/recipes-core/scootie-supervisor/files/s6-linux-init/skel/rc.init`).
  No systemd/journald exists in the distro (`meta-scootie/conf/distro/scootie.conf`).
- Healthy: every `/run/service/*` reports `up`; no service is down/restarting
  (probe 1).
- The bus longrun owns `/run/scootie/bus.sock`
  (`meta-scootie/recipes-core/scootie-supervisor/files/s6-rc/source/scootie-bus/run`).
- `scootie-cli status` must print `settings-ready=true` and a seeded field count;
  the broker binds only after seeding (probe 2).
- Wire names used by later probes: `vehicle`, `engine-ecu`, `dashboard`,
  `battery:0`, `modem`, `ble`, `alarm`, `ota`, `power-manager`
  (`scootie/schema/state-keys.capnp`).

### 3. Vehicle service and live state

- Cold boot: `vehicle:state = stand-by`.
- `scootie-cli get vehicle` returns a non-empty hash with `state=`
  (probe 3). Lock transitions through `shutting-down` -> `stand-by`.
- Key timings (`scootie/crates/scootie-vehicle/src/consts.rs`): park debounce
  1 s, shutdown 5 s, waiting-seatbox 30 s, seatbox pulse 200 ms, blinker cycle
  800 ms.

### 4. Canbus / ECU

- `can0` exists and is up; `scootie-cli get engine-ecu` returns decoded fields
  (probe 4). The ECU state key is `engine-ecu`.
- Expected status is `engine-ecu:status`; a bus that answers but never updates
  means the CAN backend is down, not the service.

### 5. Dashboard UI

- The cluster is rendered on the **first frame** with no intermediate splash
  (`scootie/crates/scootie-ui/src/service.rs`).
- The UI logs `scootie-ui: first frame after <N> ms (since exec)` to stderr ->
  `/run/log/scootie-ui/current` (`scootie/crates/scootie-ui/src/bin/scootie-ui.rs`).
- `dashboard.ready=true` is published after boot.
- Probe 12 parses the first-frame line and checks live `VmRSS` (< 234 468 kB).

### 6. Power: suspend, hibernate, wake

- FSM states/events (`scootie/crates/scootie-pm/src/fsm.rs`): `pre-suspend`,
  `inhibitor-wait-timeout`, `pre-suspend-timeout`.
- Expected observables: `power-manager:state` walks `pre-suspend` ->
  `suspending-imminent` -> `waiting-inhibitors` -> suspend, and
  `power-manager:wakeup-source` is published on resume; hibernate ends in a
  platform poweroff (a failed platform call returns to `running`).
- No board-side probe is scripted for suspend/resume in `bench-check.sh`: it
  costs a real sleep/wake cycle. Do it manually and record the state labels
  from `scootie-cli watch power-manager`.

### 7. Connectivity: modem, DNS, nRF52

- NetworkManager is absent; MDB ships minimal ModemManager + `dbus-system`
  under s6, and `scootie-modem` talks to `org.freedesktop.ModemManager1` over
  system D-Bus while owning policy, GPIO, SIM/APN, SMS, usage, host IP/routes/DNS
  and GPS. Expect `modem:modem-state=connected`, `internet:status=connected`
  after the ping check.
- DNS lives in `/run` on a read-only root: `/etc/resolv.conf` ->
  `/run/resolv.conf`; the modem writes it. Check `cat /etc/resolv.conf` and
  `cat /run/resolv.conf` — both must exist and name the bearer's resolvers.
- nRF52 check-in: 120 s deadline (`scootie/crates/scootie-bluetooth/src/consts.rs`);
  a missing check-in lets the board power-cycle. Probe 5 waits for uptime >= 120 s
  and then requires a published BLE link state (`scootie-cli get ble`:
  `link-baud`/`service-health`).
- Both boards reachable: probe 7.

### 8. Lock, lights, alarm

- Action lines are real GPIO/PWM: handlebar-lock pulse from the vehicle
  (`scootie/crates/scootie-vehicle/src/device.rs`), LED cues shipped by
  `meta-scootie/recipes-core/led-curves/` (26 cue/fade files).
- Alarm observable fields: `alarm:status`, `alarm:alarm-active`,
  `alarm:trigger:source`, `alarm:trigger:timestamp`. Arm 5 s delay, hazard/horn
  escalation, disarm on unlock.
- Manual: verify the handlebar lock does **not** engage while riding, then
  lock/unlock and confirm the pulses are audible and the LEDs play cues.
- Backlight/panel: `ls /sys/class/backlight/` is non-empty and dmesg shows the
  AUO panel (`meta-scootie/recipes-kernel/linux/files/config-panel-a045.cfg`;
  probe 15). The panel visibly lighting is a human check.

### 9. OTA (two boots)

Documented, **not executed** by the script (it would reboot the board):

1. Confirm the device boots slot A and `scootie-cli get version:dbc`/`version:mdb`
   is the expected release tag (`/etc/os-release` `VERSION_ID`).
2. Put a valid `.swu` in front of `scootie-update` (a `.mender`/`.delta` is
   refused) and watch `ota:status:<c>` go `downloading` -> `installing` ->
   `pending-reboot`, with `reused`/`fetched`/`total`/`source`/`update-method`
   published.
3. Reboot/flip to the inactive slot (`mender_boot_part` flips after exit 0; the
   previous slot is the rollback).
4. Boot B, confirm the same identity and a working bus/UI; let the commit gate
   commit after its probes (`scootie/crates/scootie-update/src/gate.rs`).
5. Force a probe failure/pending update and confirm the gate rolls back to A on
   the next boot (SWUpdate is the updater; `mender-update` is absent).

### 10. Data partition and maps

- `/data` must be grown to the rest of the eMMC (~9 GiB unallocated at image
  time; the script is idempotent by measuring free space —
  `meta-scootie/recipes-core/scootie-supervisor/files/bin/scootie-grow-data`).
  Probe 16 requires > 3.4 GiB; re-check after a second boot for idempotency.
- Machine identity: `hostname` matches `unu-dbc-<hex>` / `unu-mdb-<hex>` from
  the SoC fuse (`meta-scootie/conf/machine/scootie-dbc.conf`,
  `scootie-mdb.conf`; probe 17).
- Offline map: `/data/maps/map.mbtiles`, ~135 MB, is read by MapLibre through
  `SCOOTIE_MAP_MBTILES` (`meta-scootie/recipes-core/scootie-ui/files/s6-rc/scootie-ui/run`);
  probe 18 checks presence/size. **The map screen rendering it is visual** —
  open navigation and confirm tiles draw.

### 11. Soak (not scripted)

- 30-60 min in `stand-by`, then 30-60 min parked: no service restarts
  (`s6-svstat` stays `up`), UI `VmRSS` stable, no unexpected wake cycles,
  `/data` free space not collapsing, `dmesg` free of new faults.
- Then a second cold boot and re-run rows 1-3, 8-11, 16-18; the check-in row 5
  needs >= 120 s uptime each time.

## The 18 rows

| # | check | `bench-check.sh` probe | PASS rule | source |
|---|---|---|---|---|
| 1 | boot to multi-user, no failed/restarted service | `s6-svstat /run/service/*` | no `DOWN` line | `.../s6-linux-init/skel/rc.init` |
| 2 | every expected service up/reachable on the bus | `scootie-cli status` | `settings-ready=true` | `scootie-bus/src/lib.rs` |
| 3 | live vehicle state via bus client | `scootie-cli get vehicle` | `state=` present | `scootie-vehicle` |
| 4 | CAN traffic decoded by ECU | `ip ... can0 && scootie-cli get engine-ecu` | non-empty hash | `scootie-ecu/src/bus.rs` |
| 5 | nRF52 check-in keeps board alive past 2 min | uptime + `scootie-cli get ble` | SKIP < 120 s; else `link-baud`/`service-health` | `scootie-bluetooth/src/consts.rs` |
| 6 | OTA round-trip installs a `.swu` | checks absence of `.mender`/`.delta`/mender binaries + presence of `swupdate` | static checks pass; two-boot OTA round-trip remains manual | `scootie-update` |
| 7 | both boards reachable | ping/ssh `.1` and `.2` | both up | `scootie-link` |
| 8 | no systemd/journald in rootfs | `command -v` + `ls /lib/systemd` | nothing found | `conf/distro/scootie.conf` |
| 9 | no valkey/redis process or binary | `ps`, `command -v` | nothing found | `scootie-bus` |
| 10 | no NM; MDB ships minimal MM + `dbus-system` under s6 (`scootie-modem` owns policy/DNS) | `ps`, `command -v` | no NetworkManager | `scootie-modem` |
| 11 | no trip-service | `ps`, `ls /usr/bin/scootie-trip` | nothing found | `scootie-vehicle` |
| 12 | first-frame + RSS budget | UI log + `/proc/<pid>/status` | line present, RSS < 234 468 kB | `scootie-ui/src/bin/scootie-ui.rs` |
| 13 | pre-userspace/userspace split | `dmesg \| grep scootie:` | `/init entered` (and `switch_root`) | `scootie-ramdisk-init/files/init` |
| 14 | boot failure diagnosable | `/proc/device-tree/model` | a unu DTB; u-boot string needs serial | `scootie-dbc.dts`, u-boot patch |
| 15 | panel probes + backlight | `ls /sys/class/backlight`, dmesg | non-empty class + panel line | `config-panel-a045.cfg` |
| 16 | `/data` grows to fill the eMMC | `df -k /data` | > 3.4 GiB; second boot idempotent | `scootie-grow-data` |
| 17 | machine identity convention | `hostname` | `^unu-(dbc\|mdb)-[0-9a-fA-F]+$` | `scootie-dbc.conf`, `scootie-mdb.conf` |
| 18 | offline map data fits | `wc -c /data/maps/map.mbtiles` | > 100 MB; render visual | `scootie-ui/files/s6-rc/scootie-ui/run` |

## Failure triage

- **Black screen / no first frame**: serial console first (u-boot + `/init`
  markers), then `dmesg | grep scootie:`, then `/run/log/scootie-ui/current` for
  the first-frame line; check the DTB model (row 14) — a Sabre DTB means the
  image was built for the wrong board.
- **Bus down**: `s6-svstat /run/service/scootie-bus`; is `/run/scootie/bus.sock`
  present; `scootie-cli status`; check `/data/settings.toml` (a malformed file
  must be moved aside, not fatal).
- **Service restart loop**: its `s6-svstat` state + `/run/log/<service>/current`;
  the run wrapper enforces the memory cap (`meta-scootie/recipes-core/scootie-supervisor/files/bin/scootie-run-limits`).
- **No internet**: `scootie-cli get modem`, `internet`, then check
  `/run/resolv.conf`; missing DNS is the read-only-root regression class.
- **`/data` small**: `scootie-grow-data` output in dmesg/log; check
  `/etc/default/scootie-grow-data` and that the boot ran `scootie-early`.
- **OTA stuck**: `ota:status:*`/`error:*`, then the commit-gate marker and
  `mender_boot_part`; roll back by refusing the commit.

## What this runbook does not do

No flashing, no reboot, no writes on the board, and no Yocto build. On a host
with no bench, `bench-check.sh --self-test` prints the all-NOT-RUN state.
