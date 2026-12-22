# uckprint

Printer host for the owner's 3D printers (an OctoPrint replacement). It drives the printers over USB serial,
keeps a per-printer job queue gated on human-declared readiness, and serves an API that
[uckslice](https://github.com/ruckc/uckslice) uses to queue jobs, monitor printers and view cameras.

* API proposal: [docs/api.md](docs/api.md), spec [docs/openapi.yaml](docs/openapi.yaml)
* Printers: Creality Ender 5 (Marlin 2, `/dev/ttyACM0`, camera `/dev/video0`), Snapmaker 2.0 A350 (`/dev/ttyUSB0`)
* Runs on the Pi (192.168.23.78) behind rprox at `/print`; Rust (axum, tokio-serial)
