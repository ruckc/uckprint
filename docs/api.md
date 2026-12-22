# uckprint API v1 (proposal)

Status: **draft for review by uckslice**. The machine-readable spec is [`openapi.yaml`](openapi.yaml);
this page explains the model and the decisions behind it.

## Decisions (owner, 2026-12-22)

| Topic | Decision |
|---|---|
| Where | One uckprint container on the Pi (192.168.23.78) owns both USB serial ports and the camera, replacing the `ender5` and `a350` OctoPrint containers. rprox serves it at `/print`. OctoPrint stays available as rollback during cutover. |
| Stack | Rust: axum, tokio, tokio-serial. Single static arm64/amd64 binary. SQLite for jobs, readiness and tokens. |
| Who starts prints | **uckprint owns the queue and readiness.** A queued job starts only when a human has confirmed the bed is clear and the declared filament and nozzle match the job. uckslice's readiness logic moves here. |
| Remote access | uckprint stays LAN-only. uckslice (Google OIDC at slice.ruck.io) proxies status, events and camera to the browser. |

## Printers known today (from uckslice)

| id | Printer | Firmware | Port | Bed (mm) | Camera |
|---|---|---|---|---|---|
| `ender5` | Creality Ender 5, Microswiss NG direct drive, SKR Mini E3 v3 + CR Touch | Marlin 2 (bugfix-2.1.x) | `/dev/ttyACM0` | 230 x 225 x 300 | `/dev/video0`, MJPEG 1280x720 @ 15 fps |
| `a350` | Snapmaker 2.0 A350 | Snapmaker (Marlin-based) | `/dev/ttyUSB0` | 320 x 350 x 325 | none |

Printer ids are the same as uckslice's printer ids so that a job sliced for `ender5` targets `ender5`.

## Base URL and transport

* Base: `http://192.168.23.78/print/api/v1` (through rprox; uckslice's cluster egress already allows TCP 80 to the Pi).
* JSON everywhere except uploads (`multipart/form-data`), camera (`image/jpeg`, `multipart/x-mixed-replace`) and
  events (`text/event-stream`).
* Errors are RFC 9457 `application/problem+json` with a stable `code` field (e.g. `printer_not_ready`,
  `requirements_mismatch`, `printer_busy`, `not_found`, `invalid_gcode`).
* Times are RFC 3339 UTC; durations are integer seconds with an `_s` suffix; temperatures in °C.

## Authentication

Bearer tokens: `Authorization: Bearer upk_<random>`. Tokens are created on the Pi with
`uckprint token create --name uckslice --scope ...`, shown once and stored hashed. Scopes:

| Scope | Allows |
|---|---|
| `printers:read` | printers, status, events, job list/detail |
| `camera:read` | snapshots and streams |
| `jobs:write` | submit, reorder, hold/release, cancel *queued* jobs |
| `printers:operate` | readiness (bed clear, filament/nozzle loaded), pause/resume/cancel the running job |
| `printers:control` | connect/disconnect, home, set temperatures, emergency stop |
| `printers:gcode` | raw G-code console (not granted to uckslice by default) |
| `admin` | token and printer configuration |

uckslice gets one token with `printers:read camera:read jobs:write printers:operate printers:control`.
Because uckslice acts for signed-in humans, it sends `X-Uckprint-Actor: <email or MCP client name>` on writes;
uckprint records it in the job and readiness history (audit only, not authorization).

Writes that create things accept `Idempotency-Key` (uckslice sends `uckslice-job-<id>-<attempt>`), so a retried
upload never queues the same print twice.

## Core model

### Printer

```
connection:  disconnected | connecting | connected | error
state:       offline | idle | printing | paused | pausing | cancelling | error
readiness:   ready | needs_reset         (+ declared filament, nozzle, confirmed_by, confirmed_at)
```

`readiness` is human-declared and conservative: unknown is `needs_reset`. Any print start or end sets
`needs_reset`. Only a human (`PUT .../readiness` with `state=ready`) sets `ready`.

### Job lifecycle

```
            submit
              │
              ▼
  held ◄──► queued ──(printer idle, ready, requirements match, first in queue)──► starting ─► printing ◄─► paused
              │                                                                     │           │
              └── cancel ──► cancelled ◄────────────────────── cancel ──────────────┴───────────┘
                                                                printing ─► completed | failed
```

* `queued`: waiting its turn. `blocked_reason` explains why it is not starting yet
  (`printer_busy`, `needs_reset`, `filament_mismatch`, `nozzle_mismatch`, `printer_offline`, `queue_paused`).
* `held`: in the queue but never auto-started until released (uckslice's old "upload, don't print" behaviour is
  `hold=true` at submit).
* Terminal: `completed`, `failed` (with `error`), `cancelled`.
* The queue is per printer and ordered by `position`; `PATCH /jobs/{id}` moves a job.

### Requirements (start gate)

uckslice sends what the G-code was sliced for:

```json
{"printer": "ender5", "nozzle": "0.4", "filament": "pla-generic", "bed_temp_c": 60}
```

A job starts only when `printer.readiness.state == "ready"` and the declared `nozzle` and `filament` equal the job's.
There is no override flag; a human changes readiness instead. On submit uckprint also rejects G-code whose header
says it was sliced for another printer, and G-code whose moves exceed the printer's build volume
(`422 requirements_mismatch`).

### G-code metadata

uckprint parses the OrcaSlicer header and footer (estimated time, filament used, layer count, max Z, thumbnails
`; thumbnail begin WxH`), so uckslice needs to send only the file and requirements. Values uckslice sends in
`metadata` win over parsed ones.

## Endpoints (summary)

| Method | Path | Scope | Purpose |
|---|---|---|---|
| GET | `/health` | none | liveness |
| GET | `/info` | `printers:read` | server version, API version, features |
| GET | `/printers` | `printers:read` | list with live status |
| GET | `/printers/{id}` | `printers:read` | one printer, live status, current job, queue summary |
| GET/PUT | `/printers/{id}/readiness` | read / `printers:operate` | bed clear + loaded filament/nozzle |
| POST | `/printers/{id}/queue/pause`, `/queue/resume` | `printers:operate` | stop/allow auto-start on this printer |
| POST | `/printers/{id}/actions` | `printers:control` | `connect`, `disconnect`, `home`, `set_temperature`, `cooldown`, `emergency_stop` |
| POST | `/printers/{id}/gcode` | `printers:gcode` | send raw lines |
| GET | `/printers/{id}/temperatures` | `printers:read` | recent temperature history (for charts) |
| POST | `/jobs` | `jobs:write` | submit G-code + requirements (multipart) |
| GET | `/jobs` | `printers:read` | filter by `printer`, `state`, `source_ref`; paged |
| GET | `/jobs/{id}` | `printers:read` | detail, progress, history |
| PATCH | `/jobs/{id}` | `jobs:write` | `position`, `hold`, `name` |
| POST | `/jobs/{id}/actions` | `jobs:write` / `printers:operate` | `cancel` (queued: jobs:write; running: operate), `pause`, `resume` |
| DELETE | `/jobs/{id}` | `jobs:write` | remove a terminal or queued job and its file |
| GET | `/jobs/{id}/gcode` | `printers:read` | the stored file |
| GET | `/jobs/{id}/thumbnail` | `printers:read` | largest embedded thumbnail (PNG) |
| GET | `/cameras` | `camera:read` | cameras and their printer |
| GET | `/cameras/{id}/snapshot` | `camera:read` | one JPEG |
| GET | `/cameras/{id}/stream` | `camera:read` | MJPEG, `?fps=` throttle (default 5, max native) |
| GET | `/events` | `printers:read` | Server-Sent Events, resumable with `Last-Event-ID` |

## Events (SSE)

`GET /events?printer=ender5&types=job.*,printer.state` streams:

```
id: 18342
event: job.state
data: {"job_id":"j_01JF...","printer":"ender5","from":"queued","to":"printing","at":"2026-12-22T14:03:11Z","source_ref":"uckslice:412"}
```

| Event | When |
|---|---|
| `printer.state` | connection/state change |
| `printer.status` | at most once every 2 s while printing (temps, progress, z, layer); every 30 s idle |
| `printer.readiness` | readiness change (who, filament, nozzle) |
| `job.created`, `job.state`, `job.progress` | job lifecycle; progress at most every 5 s or 1 % |
| `queue.changed` | reorder / hold / release / queue pause |
| `heartbeat` | every 15 s (keeps proxies from closing the stream) |

Events are kept in a ring buffer (default 10 000) so a reconnect with `Last-Event-ID` replays what was missed;
if the id is too old the server sends `event: resync` and the client re-reads state with `GET`.

This replaces uckslice's OctoPrint poller: one long-lived SSE connection from uckslice's api drives its push
notifications (`print_started`, `print_finished`, `needs_reset`, ...) and can be fanned out to browsers.

## How uckslice uses it

1. **Send job** (replaces `POST /api/files/local` with `select=true, print=false`):
   `POST /jobs` with `file`, `printer`, `requirements`, `source={"system":"uckslice","ref":"412","url":"https://slice.ruck.io/jobs/412"}`,
   `hold` per user choice, header `Idempotency-Key`. Response `201` with the job (or `200` with the existing job on a
   repeated key).
2. **Status card**: `GET /printers/{id}`; live updates from `/events`.
3. **Operator**: "bed is clear, PLA 0.4 loaded" → `PUT /printers/{id}/readiness`. The next matching queued job starts.
4. **MCP `start_print`** becomes "release this held job" (`PATCH /jobs/{id} {"hold": false}`): the readiness gate still
   applies, now enforced by uckprint.
5. **Camera**: uckslice proxies `GET /cameras/{id}/snapshot` and `/stream?fps=2` behind its own login.

## Out of scope for v1

Timelapse, multi-material/AMS, plugins, firmware flashing, print-failure detection. The API leaves room for them
(`features` in `/info`).
