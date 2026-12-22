# Deploying uckprint on the Pi (192.168.23.78)

uckprint replaces the `ender5` and `a350` OctoPrint containers in the Pi's compose project (`/home/ruckc/compose.yaml`).
rprox serves it at `/print`; uckslice (enzarb, `slice.ruck.io`) reaches it at `http://192.168.23.78/print/api/v1`
through the one egress hole it already has (TCP 80 to the Pi).

Deployed 2026-12-22 (image 55b20a3, both printers released to OctoPrint). Backup of the previous compose file:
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
    # 55b20a3; pin by digest
    image: ghcr.io/ruckc/uckprint@sha256:97a341f04f72c412fad5885b7f5585daf38beb223bcf9409352daab3864b430b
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

## Data

The volume is `ruckc_uckprint` (compose project prefix). `ender5-cam` needs `docker compose up -d --build ender5-cam`
the first time (and to pick up a newer ustreamer); uckprint itself is pulled.

`/data` holds `uckprint.db` (SQLite: jobs, readiness, tokens), `files/` (G-code, content-addressed by SHA-256) and
`previews/`. Back up the volume like the other Pi volumes.
