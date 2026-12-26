# uckprint

Printer host for the owner's 3D printers, replacing OctoPrint. It drives the printers over USB serial (Marlin
protocol: numbered lines, checksums, resends), keeps a per-printer job queue gated on human-declared readiness, relays
cameras, and serves the API that [uckslice](https://github.com/ruckc/uckslice) uses to queue jobs and monitor printers.

| Printer | id | Port | Camera |
|---|---|---|---|
| Creality Ender 5, Microswiss NG DD, SKR Mini E3 v3 + CR Touch (Marlin 2) | `ender5` | `/dev/ttyACM0` | `/dev/video0` via ustreamer |
| Snapmaker 2.0 A350 | `a350` | `/dev/ttyUSB0` | none |

* API: [docs/api.md](docs/api.md) (model and decisions), [docs/openapi.yaml](docs/openapi.yaml) (spec)
* Deployment on the Pi, cutover from OctoPrint and rollback: [docs/deploy-pi.md](docs/deploy-pi.md)

## How it works

* **Queue and readiness.** A job starts only when the printer is connected and idle, its queue is not paused, a human
  has declared the bed clear (`PUT /printers/{id}/readiness`), and the declared filament and nozzle match the job's
  requirements. Starting or finishing a print sets the printer back to `needs_reset`. Jobs that cannot start carry a
  `blocked_reason`.
* **Uploads** are checked against the slicer header (`; printer_model`, nozzle, filament type) and the build volume,
  stored content-addressed (reprints reuse the file) and deduplicated by `Idempotency-Key`.
* **Events**: one SSE stream (`/api/v1/events`) with `Last-Event-ID` replay.
* **Cameras**: pulled from an MJPEG source only while someone watches; snapshot and throttled MJPEG stream.
* **Auth**: bearer tokens with scopes, created on the host with `uckprint token create`.

## Code

Rust (axum, tokio, tokio-serial, rusqlite). `src/printer.rs` is the per-printer actor (serial I/O, streaming,
pause/resume/cancel, auto-start); `src/api.rs` the HTTP API; `src/sim.rs` a simulated Marlin printer.

```sh
cargo test                     # unit tests + end-to-end API tests against simulated printers
cargo run -- -c config.sim.toml serve
cargo run -- -c config.sim.toml token create --name dev --scope "printers:read camera:read jobs:write printers:operate printers:control"
```

`config.sim.toml` mirrors the real printers with `port = "sim"` and a test-pattern camera, for integrating uckslice
without hardware (`docker run -p 8080:8080 -v $PWD/config.sim.toml:/etc/uckprint/config.toml ghcr.io/ruckc/uckprint`).

CI runs on the enzarb runner: `docker build --target test .`, then amd64 and arm64 images (cross-compiled),
pushed to `ghcr.io/ruckc/uckprint` from `main`.

## Status

Verified: unit tests, end-to-end tests over HTTP against the simulator (upload validation, readiness gate, print to
completion, pause/resume/cancel, resend recovery with a printer that rejects every 7th line, reprint, idempotency,
SSE replay, camera snapshot/stream, emergency stop), and the container image on amd64 (healthcheck, sim printers); the arm64 image cross-compiles.
**Not yet verified: any real printer, the real camera, running the arm64 image, the Pi deployment.** The cancel G-code
defaults are generic; review `cancel_gcode`/`pause_gcode` per printer before the first real print.

## Versions

Every push to `main` is a release. CI works out the version from the [Conventional Commit](https://www.conventionalcommits.org)
messages since the last `v*` tag (`scripts/next-version.sh`): a `feat:` commit bumps the minor version, a breaking
change (`feat!:` or a `BREAKING CHANGE:` footer) the major version (the minor one while the major is 0), and anything
else the patch. The image is tagged `X.Y.Z`, `X.Y`, the commit sha and `latest`; the commit gets the git tag `vX.Y.Z`.
`uckprint --version` and `GET /api/v1/info` report it; local builds report `<Cargo.toml version>-dev`.
