# Deploying uckprint on the Pi (192.168.23.78)

uckprint replaces the `ender5` and `a350` OctoPrint containers in the Pi's compose project (`/home/ruckc/compose.yaml`).
rprox serves it at `/print`; uckslice (enzarb, `slice.ruck.io`) reaches it at `http://192.168.23.78/print/api/v1`
through the one egress hole it already has (TCP 80 to the Pi).

Nothing here has been applied to the Pi yet.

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
    image: ghcr.io/ruckc/uckprint:latest   # pin a sha once deployed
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
      - dialout        # serial devices are root:dialout on Raspberry Pi OS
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
      enabled = false   # true once the ender5 OctoPrint container is stopped
      name = "Creality Ender 5"
      model = "Creality Ender 5, Microswiss NG direct drive, SKR Mini E3 v3 + CR Touch (Marlin 2)"
      port = "/dev/ttyACM0"
      build_volume = { x = 230, y = 225, z = 300 }
      nozzles = ["0.2", "0.4", "0.6", "0.8"]
      sliced_for = ["uckslice Ender 5 (Microswiss NG DD)"]
      [[printers]]
      id = "a350"
      enabled = false   # true once the a350 OctoPrint container is stopped
      name = "Snapmaker 2.0 A350"
      port = "/dev/ttyUSB0"
      build_volume = { x = 320, y = 350, z = 325 }
      nozzles = ["0.4"]
      sliced_for = ["uckslice Snapmaker 2.0 A350"]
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
Pi). If `dialout` is not resolvable inside the container, use its numeric gid from `getent group dialout`.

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

## Cutover, one printer at a time

uckprint opens its serial ports exclusively (`TIOCEXCL` + `flock`), but OctoPrint (pyserial) does not lock, so
uckprint **could open a port OctoPrint is using**. Never enable a printer in uckprint while its OctoPrint container
runs. Printers start with `enabled = false`; a disabled printer's port is never opened.

1. Start uckprint and the camera with both printers disabled
   (`docker compose --profile uckprint up -d uckprint ender5-cam`). Check `/print/api/v1/health` and the camera
   snapshot (`ender5-cam` takes `/dev/video0`, so first remove `ENABLE_MJPG_STREAMER` from the ender5 OctoPrint
   service, or stop it).
2. When the Ender 5 is idle: `docker compose stop ender5`, set `enabled = true` for ender5, and
   `docker compose up -d uckprint`. `GET /print/api/v1/printers/ender5` should show `connected`, the firmware name
   and temperatures within a few seconds.
3. Test: declare readiness, queue a small calibration print from uckslice (or `curl`), watch it, pause/resume and
   cancel once.
4. Repeat for the A350 (`docker compose stop a350`, enable, recreate).
5. When both are proven, remove the `ender5`/`a350` services and their rprox routes.

**Rollback**: `docker compose stop uckprint` (any running print fails), set the printer back to `enabled = false`,
then `docker compose start ender5` (or `a350`).

## Data

`/data` holds `uckprint.db` (SQLite: jobs, readiness, tokens), `files/` (G-code, content-addressed by SHA-256) and
`previews/`. Back up the volume like the other Pi volumes.
