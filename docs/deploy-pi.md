# Deploying uckprint on the Pi (192.168.23.78)

uckprint replaces the `ender5` and `a350` OctoPrint containers in the Pi's compose project (`/home/ruckc/compose.yaml`).
rprox serves it at `/print`; uckslice (enzarb, `slice.ruck.io`) reaches it at `http://192.168.23.78/print/api/v1`
through the one egress hole it already has (TCP 80 to the Pi).

Deployed 2026-12-22 (image 55b20a3, both printers released to OctoPrint); 0.2.0 with the Ender 5 on Klipper since 2026-12-26; 0.4.0 (controls, timelapse) since 2026-12-27; 0.6.0 (CNC on the A350, `[printers.cnc]` added) and then 0.7.0 (filament swaps; FILAMENT_SWAP/M600 macros added to the Ender 5 printer.cfg) on 2026-12-30. Backup of the previous compose file:
`~/compose.yaml.bak-pre-uckprint-2026-12-22`. The switch script is installed as `~/printer-switch.sh`.

## Image

`ghcr.io/ruckc/uckprint:<commit sha>` (also `:latest`), public, multi-arch (amd64, arm64). `.github/workflows/ci.yml`
builds it on the enzarb runner (arm64 is cross-compiled, no emulation) and pushes on commits to `main`. The runtime
image is distroless (no shell); `uckprint health` is its healthcheck.

The camera sidecar is a separate tiny image built on the Pi itself (Debian's `ustreamer` package), like rprox.

## Compose services

Add to `/home/ruckc/compose.yaml` (profile `uckprint`):

```yaml
services:
  uckprint:
    # 0.7.0 (8f4fd63); pin by digest
    image: ghcr.io/ruckc/uckprint@sha256:411b087c74900f1e31880be4949ad7cb9df35e5c520027f561fc37797dab114b
    container_name: uckprint
    restart: unless-stopped
    profiles: [uckprint]
    # Hot-plug safe (a printer that is off at container start is picked up later), like the OctoPrint containers.
    volumes:
      - /dev:/dev
      - uckprint:/data
    device_cgroup_rules:
      - c 166:* rmw   # ttyACM* (ender5)
      - c 188:* rmw   # ttyUSB* (a350)
    group_add:
      - "20"           # dialout's gid on Raspberry Pi OS (check: getent group dialout). Must be numeric: the
                       # distroless image has no dialout entry in its /etc/group, so a name fails at start.
    configs:
      - source: uckprint
        target: /etc/uckprint/config.toml
    networks: [octoprint]

  ender5-cam:
    image: ustreamer:local
    build:
      context: .
      dockerfile_inline: |
        FROM debian:bookworm-slim
        RUN apt-get update && apt-get install -y --no-install-recommends ustreamer && rm -rf /var/lib/apt/lists/*
        ENTRYPOINT ["ustreamer"]
    pull_policy: build
    container_name: ender5-cam
    restart: unless-stopped
    profiles: [uckprint]
    command: ["--device=/dev/video0", "--format=MJPEG", "--encoder=HW", "--resolution=1280x720",
              "--desired-fps=15", "--host=0.0.0.0", "--port=8080", "--drop-same-frames=30"]
    devices:
      - /dev/video0:/dev/video0
    group_add:
      - video
    networks: [octoprint]

volumes:
  uckprint:

configs:
  uckprint:
    content: |
      listen = "0.0.0.0:8080"
      data_dir = "/data"
      [[printers]]
      id = "ender5"
      start_released = true   # OctoPrint keeps it until claimed (deploy/pi/printer-switch.sh)
      name = "Creality Ender 5"
      model = "Creality Ender 5, Microswiss NG direct drive, SKR Mini E3 v3 + CR Touch (Marlin 2)"
      port = "/dev/ttyACM0"
      build_volume = { x = 230, y = 225, z = 300 }
      nozzles = ["0.2", "0.4", "0.6", "0.8"]
      sliced_for = ["uckslice Ender 5 (Microswiss NG DD)"]
      [[printers]]
      id = "a350"
      start_released = true
      name = "Snapmaker 2.0 A350"
      port = "/dev/ttyUSB0"
      build_volume = { x = 320, y = 350, z = 325 }
      nozzles = ["0.4"]
      sliced_for = ["uckslice Snapmaker 2.0 A350"]
      detect_toolhead = true
      enclosure = true
      laser = {}
      [[cameras]]
      id = "ender5-cam"
      name = "Ender 5"
      printer = "ender5"
      source = { type = "mjpeg_url", url = "http://ender5-cam:8080/stream" }
      width = 1280
      height = 720
      max_fps = 15
```

Prefer stable `/dev/serial/by-id/...` paths over `ttyACM0`/`ttyUSB0` once known (`ls -l /dev/serial/by-id` on the
Pi).

rprox route (before the `/` catch-all; longest prefix wins anyway):

```toml
[[routes]]
name = "uckprint"
path = "/print"
strip_prefix = true
preserve_host = true
upstream = "http://uckprint:8080"
```

The camera stream and SSE are long-lived; rprox's 15 min `idle` timeout only closes idle connections, and uckprint
sends an SSE `: ping` every 15 s and camera frames continuously.

## Token for uckslice

```sh
docker exec uckprint uckprint token create --name uckslice \
  --scope "printers:read camera:read jobs:write printers:operate printers:control"
```

It prints the token once; it goes into enzarb Secret `uckslice-secrets` (key name to be agreed with uckslice).
`uckprint token list` / `uckprint token revoke uckslice` manage it.

## Camera

`ender5-cam` (ustreamer) owns `/dev/video0` permanently, whichever host drives the printer. Remove
`ENABLE_MJPG_STREAMER`/`CAMERA_V4L2_OPTIONS` from the `ender5` OctoPrint service, add an rprox route for the stream,
and point OctoPrint's webcam settings at it (Stream URL `/ender5-cam/stream`, Snapshot URL
`http://ender5-cam:8080/snapshot`):

```toml
[[routes]]
name = "ender5-cam"
path = "/ender5-cam"
strip_prefix = true
upstream = "http://ender5-cam:8080"
```

## Switching printers between uckprint and OctoPrint

Both stay installed; each printer is driven by exactly one of them at a time, switched at runtime without restarting
either service (a print on the other printer is unaffected):

```sh
deploy/pi/printer-switch.sh ender5 uckprint    # stop the ender5 OctoPrint container, uckprint claims the port
deploy/pi/printer-switch.sh ender5 octoprint   # uckprint releases the port (refused while printing), OctoPrint starts
deploy/pi/printer-switch.sh ender5 status
```

The same switch is available remotely as `POST /print/api/v1/printers/{id}/actions` with `{"action":"release"}` /
`{"action":"claim"}` (scope `printers:control`); starting/stopping the OctoPrint container still happens on the Pi.

Why the order matters: uckprint opens ports exclusively (`TIOCEXCL` + `flock`), but OctoPrint (pyserial) does not
lock, so **OctoPrint must be stopped before uckprint claims a port**, and uckprint must release it before OctoPrint
starts. The released/claimed state is stored in uckprint's database and survives restarts; `start_released = true`
in the config means "released" until the first claim. While a printer is released, uckprint shows
`connection: "released"` and queued jobs wait with `blocked_reason: printer_offline`.

First deployment (only while the Ender 5 is idle: recreating the ender5 OctoPrint container kills a running print,
because OctoPrint streams the G-code line by line from the container):

1. Remove `ENABLE_MJPG_STREAMER`/`CAMERA_V4L2_OPTIONS` from the `ender5` service and recreate it (frees
   `/dev/video0`). Add the `/print` and `/ender5-cam` rprox routes and recreate rprox.
2. Deploy uckprint and `ender5-cam` with both printers `start_released = true` (OctoPrint keeps driving both). In
   OctoPrint (ender5) set the webcam Stream URL to `/ender5-cam/stream` and Snapshot URL to
   `http://ender5-cam:8080/snapshot`. Check `/print/api/v1/health` and `/print/api/v1/cameras/ender5-cam/snapshot`.
3. Later, when the owner is ready and the Ender 5 is idle: `printer-switch.sh ender5 uckprint`. `GET /print/api/v1/printers/ender5` should show
   `connected`, the firmware name and temperatures within a few seconds.
4. Test: declare readiness, queue a small calibration print, pause/resume and cancel once.
5. Same for the A350.

Keep the `ender5`/`a350` OctoPrint services and their rprox routes for as long as switching back should stay possible.

## Ender 5 on Klipper

The Ender 5 moves from Marlin to Klipper (v0.14.0). uckprint drives it through klippy's API socket
(`driver = "klipper"`); no Moonraker and no web UI. The Ender 5 OctoPrint container goes, and with it the
switch-back for this printer: going back to Marlin means flashing Marlin again. The A350 stays on Marlin and keeps
its switch.

Files in this repository:

- `deploy/klipper/firmware/ender5-skr-mini-e3-v3.config`: MCU firmware build config (SKR Mini E3 v3: STM32G0B1, 8 KiB
  bootloader, 8 MHz crystal, USB). Built into the uckprint image and served by
  `GET /print/api/v1/firmware/ender5-skr-mini-e3-v3/firmware.bin` (no token needed; `X-Sha256` header).
- `deploy/klipper/klippy.Dockerfile`: the klippy host, same Klipper commit as the firmware (they must match). CI builds it
  for amd64 and arm64 and pushes `ghcr.io/ruckc/uckprint:klippy-<Klipper ref>` (and `:klippy-<sha>`).
- `deploy/klipper/ender5/printer.cfg`: the printer config. Values marked `PLACEHOLDER` come from the Marlin settings.

### Before flashing: read the Marlin settings

While the printer still runs Marlin under uckprint, send `M503` through the console and read the replies from the
`printer.console` SSE events (or `docker logs`). Fill into printer.cfg (done 2026-12-26: the values are in the file):

| Marlin (M503)          | printer.cfg                                                   |
| ---------------------- | ------------------------------------------------------------- |
| `M92 X Y Z E`          | `rotation_distance` = 3200 / value (16 microsteps, 1.8° motors) |
| `M851 X Y Z`           | not needed: the probe gets new offsets on its new bracket      |
| `M301 P I D`           | `[extruder] pid_Kp/Ki/Kd`                                       |
| `M304 P I D`           | `[heater_bed] pid_Kp/Ki/Kd`                                     |

### Compose

```yaml
services:
  klippy-ender5:
    # klippy-v0.14.0, built by CI (deploy/klipper/klippy.Dockerfile); pin by digest
    image: ghcr.io/ruckc/uckprint@sha256:ee2932c0d76052ff6645d53de63552da2ea9575069aebc0d1191bdcd5339970f
    container_name: klippy-ender5
    restart: unless-stopped
    profiles: [uckprint]
    volumes:
      - /dev:/dev                              # the MCU re-enumerates on FIRMWARE_RESTART
      - /home/ruckc/klipper/ender5:/printer_data/config   # printer.cfg; chown 10001 (SAVE_CONFIG rewrites it)
      - klipper-ender5-gcodes:/printer_data/gcodes
      - klipper-ender5-run:/run/klipper
    device_cgroup_rules:
      - c 166:* rmw   # ttyACM*
    group_add:
      - "20"          # dialout

  uckprint:
    # as above, plus:
    volumes:
      - klipper-ender5-gcodes:/klipper/ender5/gcodes
      - klipper-ender5-run:/run/klipper/ender5

volumes:
  klipper-ender5-gcodes:
  klipper-ender5-run:
```

Both images run as uid 10001, so uckprint can connect to klippy's socket and write into its G-code directory.
uckprint copies each job's file there as `uckprint-<job id>.gcode`, starts it with `SDCARD_PRINT_FILE`, and removes it
when the job ends.

The `ender5` printer in uckprint's config becomes:

```toml
[[printers]]
id = "ender5"
name = "Creality Ender 5"
model = "Creality Ender 5, Microswiss NG direct drive, SKR Mini E3 v3 (Klipper)"
driver = "klipper"
klipper_socket = "/run/klipper/ender5/klippy.sock"
klipper_gcode_dir = "/klipper/ender5/gcodes"
build_volume = { x = 230, y = 225, z = 300 }
nozzles = ["0.2", "0.4", "0.6", "0.8"]
sliced_for = ["uckslice Ender 5 (Microswiss NG DD)"]
cancel_gcode = ["TURN_OFF_HEATERS", "M107", "G91", "G1 Z10 F600", "G90", "G1 X0 Y220 F3000", "M84"]
```

(no `port`, no `start_released`). `release` disconnects uckprint from klippy and `claim` reconnects; the state is kept
in uckprint's database, so a printer released before the switch to Klipper must be claimed again
(`docker exec uckprint uckprint printer claim ender5`).

### Cutover (Ender 5 idle)

1. Read M503 (above) and fill printer.cfg into `/home/ruckc/klipper/ender5/printer.cfg` (`chown -R 10001:10001`).
2. Stop and remove the `ender5` OctoPrint service and its rprox route.
3. Flash: download `firmware.bin`, check its SHA-256 against `X-Sha256`, copy it to the root of a FAT32 SD card,
   put the card in the SKR Mini E3 v3 and power-cycle the printer. When it worked, the file on the card is renamed
   `FIRMWARE.CUR`.
4. `ls -l /dev/serial/by-id/` on the Pi: set `[mcu] serial` in printer.cfg to the `usb-Klipper_stm32g0b1xx_...`
   path.
5. Switch uckprint's `ender5` config to the Klipper one above, and `docker compose up -d klippy-ender5
   uckprint`. `GET /print/api/v1/printers/ender5` shows `connected` once klippy is ready; until then `error` carries
   klippy's own message.

### First start on Klipper

The CR Touch is not mounted yet (its bracket gets printed first), so Z homes on the stock limit switch on the Z-STOP
header, and the bed is levelled by hand. Check that the switch is plugged in before the first `G28`.

Before printing, check each axis (Klipper's Config_checks): `QUERY_ENDSTOPS` (press the Z switch by hand: it must
read `TRIGGERED`), `STEPPER_BUZZ STEPPER=stepper_x` (and y, z, extruder) to confirm directions, then `G28`. Then
`BED_SCREWS_ADJUST` (paper test at each screw; `ACCEPT`/`ADJUSTED`), `PID_CALIBRATE HEATER=extruder TARGET=220`
and `PID_CALIBRATE HEATER=heater_bed TARGET=60`, with `SAVE_CONFIG` after each. Commands go through
`POST /print/api/v1/printers/ender5/gcode`; replies arrive as `printer.console` events.

The slicer's start G-code may need changes for Klipper: drop Marlin's `M420`/`G29` mesh commands while there is no
probe. Tell uckslice before the cutover.

### Mounting the CR Touch later

No reflash: Klipper's MCU firmware has no probe-specific code, so this is a printer.cfg change only. Once the
bracket is printed and the probe is wired to the probe header:

1. In printer.cfg, uncomment `[bltouch]`, `[safe_z_home]` and `[bed_mesh]`. In `[stepper_z]`, set
   `endstop_pin: probe:z_virtual_endstop`, remove `position_endstop` and add `position_min: -3`. Measure the probe's
   X/Y offset from the nozzle on the new bracket for `x_offset`/`y_offset`.
2. `FIRMWARE_RESTART`, then `BLTOUCH_DEBUG COMMAND=pin_down`/`pin_up`, `G28`, `PROBE_CALIBRATE` (z_offset),
   `BED_MESH_CALIBRATE`, `SAVE_CONFIG`.
3. Add `BED_MESH_PROFILE LOAD=default` (or `BED_MESH_CALIBRATE`) to the slicer's start G-code.

### Timelapse macro

`[gcode_macro TIMELAPSE_FRAME]` (end of printer.cfg) must be in the Pi's printer.cfg before uckslice sends
timelapse jobs: uckprint refuses them otherwise (it reads the macro list when Klipper becomes ready). Append the
section from the repo's copy (keep the Pi's `[mcu] serial`), then, with the printer idle, send `RESTART` (a host
restart that re-reads the config, no firmware restart needed). Check `firmware.capabilities.timelapse_macro` is
`true` on `/print/api/v1/printers/ender5`. The park point (`variable_park_x`/`park_y`) assumes the camera at the
front facing back; change it there if the camera moves.

## Data

The volume is `ruckc_uckprint` (compose project prefix). `ender5-cam` needs `docker compose up -d --build ender5-cam`
the first time (and to pick up a newer ustreamer); uckprint itself is pulled.

`/data` holds `uckprint.db` (SQLite: jobs, readiness, tokens), `files/` (G-code, content-addressed by SHA-256) and
`previews/`. Back up the volume like the other Pi volumes.
