# uckprint API v1 (proposal)

Status: **draft 3**, revised after uckslice's review on 2026-12-22, and implemented (see the README for what is
verified). The machine-readable spec is [`openapi.yaml`](openapi.yaml);
this page explains the model and the decisions behind it.

## Decisions (owner, 2026-12-22)

| Topic | Decision |
|---|---|
| Where | One uckprint container on the Pi (192.168.23.78) owns both USB serial ports and the camera, replacing the `ender5` and `a350` OctoPrint containers. rprox serves it at `/print`. OctoPrint stays available as rollback during cutover. |
| Stack | Rust: axum, tokio, tokio-serial. Single static arm64/amd64 binary. SQLite for jobs, readiness and tokens. |
| Who starts prints | **uckprint owns the queue and readiness.** A queued job starts only when a human has confirmed the bed is clear and the declared filament and nozzle match the job. uckslice's readiness logic moves here. |
| Remote access | uckprint stays LAN-only. uckslice (Google OIDC at slice.ruck.io, enzarb env-uckslice) proxies status, events and camera to the browser. Its api pod may reach only `192.168.23.78:80`, so uckprint must be served through rprox on port 80. |

## Printers known today (from uckslice)

| id | Printer | Firmware | Port | Bed (mm) | Camera |
|---|---|---|---|---|---|
| `ender5` | Creality Ender 5, Microswiss NG direct drive, SKR Mini E3 v3 + CR Touch | Marlin 2 (bugfix-2.1.x) | `/dev/ttyACM0` | 230 x 225 x 300 | `/dev/video0`, MJPEG 1280x720 @ 15 fps |
| `a350` | Snapmaker 2.0 A350 | Snapmaker (Marlin-based) | `/dev/ttyUSB0` | 320 x 350 x 325 | none |

Shared vocabulary with uckslice, used verbatim: printer ids `ender5`, `a350`; filament ids `pla`, `petg`, `abs`, `asa`;
nozzles `"0.2"`, `"0.4"`, `"0.6"`, `"0.8"` (strings).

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
uckprint records it in the job and readiness history (audit only, not authorization) and keeps it out of logs.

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
{"printer": "ender5", "nozzle": "0.4", "filament": "pla", "bed_temp_c": 60}
```

A job starts only when `printer.readiness.state == "ready"` and the declared `nozzle` and `filament` equal the job's.
There is no override flag; a human changes readiness instead. A job that cannot start yet is still queued, with
`blocked_reason`. With `require_ready: true` (submit, PATCH release, reprint) the call instead fails with `409`
and the problem body carries `code` and `blocked_reason`.

The `requirements` in the job JSON are authoritative; the G-code header is a cross-check. On submit uckprint
rejects (`422 requirements_mismatch`) G-code whose `; printer_model = ` is not in the printer's `sliced_for` list
(`uckslice Ender 5 (Microswiss NG DD)`, `uckslice Snapmaker 2.0 A350`), whose `; nozzle_diameter` or
`; filament_type` (case-insensitive) disagree with `requirements`, and (`422 out_of_bounds`) G-code whose extrusion
moves leave the build volume.

### Laser and CNC jobs (Snapmaker A350)

`requirements.tool` is `fdm` (default), `laser` or `cnc`. Laser/CNC jobs carry no nozzle or filament; a laser job
may give `laser_w` (the module power the G-code was made for: 1.6, 10, 20, 40). Printers without a `laser`/`cnc`
config section refuse such jobs with `422 unsupported_tool`. `GET /printers/{id}` lists `tools`.

- **Detection:** with `detect_toolhead = true` uckprint sends Snapmaker `M1006` after connecting and after every
  laser/CNC job, and exposes the reply as `printer.toolhead` (`{"tool": "laser", "name": "10W LASER", "laser_w":
  10, "output_on": false, "focus_height_mm": 12.0}`). A human declares the tool in readiness
  (`{"state": "ready", "tool": "laser"}`; nozzle/filament only for fdm). Declaring a tool that contradicts the
  detected head is a `422`.
- **Start gate:** `tool_mismatch` when the job's tool or `laser_w` differs from the declared or detected head;
  `door_open` for laser/CNC jobs while the enclosure door is open.
- **Upload checks:** a `;tool:` header must equal `requirements.tool`. FDM G-code that contains `M3`/`M4`, and
  laser/CNC G-code that extrudes, are refused (`422 requirements_mismatch`). For laser/CNC, the extent of moves made
  while the output is on (`metadata.work_bounds_mm`) must fit the tool's `work_area`. Laser coordinates are
  relative to the work origin set on the machine, so only the size is checked, not the position.
- **Safety:** uckprint sends `M5` before the tool's pause G-code and before its cancel G-code. It also sends `M5`
  first when a laser/CNC job starts and after it ends in any state. On resume it repeats the last `M3`/`M4` the job
  sent. With `enclosure = true` it polls `M1010` every 5 s (idle, or during a laser/CNC job) and enables the
  firmware's own door check (`M1010 S1`) when a laser/CNC job starts. It pauses the job if the door is reported
  open. The firmware sends nothing over serial when the door opens, so detection depends on that poll.
- **Not covered:** focus height is set on the machine's touchscreen; Snapmaker has no serial command for it. If
  the serial link drops mid-job, uckprint cannot send `M5`; the firmware's own behaviour then applies.

#### CNC

CNC G-code is relative to a work origin set on the machine, with **Z0 = the stock top**. uckprint never homes
during or between CNC jobs. Homing clears Marlin's work offset, so the origin would be lost.

- **Job:** `requirements = {"tool": "cnc", "bit": {"type": "flat"|"ball"|"v", "diameter_mm": 3.175, "flutes": 2,
  "angle_deg": 30}, "sequence": {...}}`. `bit` is required. `metadata.cnc = {spindle_rpm, stock_mm: {x, y, z},
  origin, material, ...}` is kept as sent (extra keys too). Submit with `hold: true`; a person releases it.
- **Readiness:** `{"state": "ready", "tool": "cnc", "bit": {"type": ..., "diameter_mm": ...}}`. A job whose bit
  differs in type or diameter from the declared one is blocked with `tool_mismatch`. Readiness resets after every
  job, so each part needs a fresh declaration.
- **Upload checks** (`422 requirements_mismatch`, naming the line):
  - no `G28` and no `G53`;
  - an X/Y move only after a move to a known Z (lift to a safe Z first, e.g. `G0 Z5`);
  - spindle on as `M3 P<percent>`, because `S` alone is ignored by the 50 W module;
  - a `G4` dwell between the `M3` that starts the spindle and the first move below Z0;
  - no move below Z0 with the spindle off;
  - at least one `M3`.

  The following give `422 out_of_bounds`:
  - the deepest cut is below `-metadata.cnc.stock_mm.z`;
  - the deepest cut is below `-cnc.max_depth_mm`;
  - the Z span exceeds the machine's Z travel.

  uckprint records `metadata.work_bounds_z_mm = [deepest Z, highest Z]`. The highest Z is the job's clearance
  height.
- **Pause:** uckprint stops streaming and lifts to the clearance height, or stays put if already higher. It does
  this before `M5`, so the bit leaves the cut while still spinning, then sends the tool's `pause_gcode`.
- **Resume:** `G90`, the tool's `resume_gcode`, then the last `M3`. Then `G4 P<spinup_ms>`, because the firmware
  returns from `M3` at once and has no speed feedback. Then `G1` down to the paused Z at `plunge_feed_mm_min`,
  then the job's feed and `G91` if it was in relative mode.
- **Cancel and every other end:** the same lift, then `M5`, then `cancel_gcode`.
- Jog and home are refused while any job is running or paused.
- **Multi-file jobs** (e.g. roughing, then finishing after a bit change) are one job per file, each with
  `requirements.sequence = {group, index (0-based), count, label}`:
  - Part *k* > 0 starts only if part *k−1* of the same group was the last job to end on the printer and it
    completed. Otherwise it is blocked with `sequence_order`.
  - While a group is part-way through (its next part is pending), every other job is blocked with
    `sequence_in_progress`. Cancelling or deleting the remaining parts frees the printer.
- **Bit change:** XY must not move. After mounting the new bit, jog it down to touch the stock top and send
  `{"action": "set_work_origin", "axes": ["z"]}`. That sends `G92 Z0`: it needs a `cnc` config section and is
  refused while a job runs. Without `axes` it zeroes X, Y and Z.
- **Config** (`[printers.cnc]`): `work_area` (X/Y), `max_depth_mm`, `spinup_ms` (default 4000),
  `plunge_feed_mm_min` (default 150), and `pause_gcode` / `resume_gcode` / `cancel_gcode`.

Firmware facts come from Snapmaker2-Controller (`M1005_1007.cpp`, `M3-M5.cpp`, `M1010.cpp`, `enclosure.cpp`,
`toolhead_cnc.cpp`, `system.cpp`). They have not yet been checked on the owner's A350.

### G-code metadata

uckprint parses the OrcaSlicer header and footer (`; estimated printing time (normal mode)`,
`; total filament used [g]`, layer count, max Z, and `; thumbnail begin WxH` blocks if present), so uckslice
needs to send only the file and requirements. Values uckslice sends in `metadata` win over parsed ones.
Headless Orca emits no thumbnails, so a submit may carry an optional `preview` part (PNG/JPEG) served at
`/jobs/{id}/thumbnail`.

### Timelapse (layer-parked)

A G-code file that calls `TIMELAPSE_FRAME` (uckslice adds it to Orca's `layer_change_gcode` when the user asks for
a timelapse) is a timelapse job: `metadata.timelapse_frames` counts the calls, and uckprint keeps the printer's
camera streaming for the whole print. `TIMELAPSE_FRAME` is a Klipper macro (`deploy/klipper/ender5/printer.cfg`)
that lifts Z 0.4 mm, parks the head out of the camera's view, waits for the moves (`M400`), prints
`uckprint timelapse_frame` on the console, dwells 400 ms, and returns. On that line uckprint saves the first camera
frame received 150 ms or more after it. The macro does not retract unless asked (`RETRACT=`, clamped to 0-0.5 mm and
undone exactly), because the slicer has already retracted for the layer change.

- Submitting such a file to a printer that cannot run it is refused with 422 `unsupported_command`: a Marlin
  printer, a printer no camera films, or a Klipper printer whose config has no `TIMELAPSE_FRAME` macro (reported as
  `firmware.capabilities.timelapse_macro`). An unknown command would stop the print. If the macro disappears after
  submit, the job fails at start instead.
- The job's `timelapse` is `{frames, url}` (null for other jobs), and each saved frame sends `job.timelapse_frame`
  (`data.n`).
- Frames stay on the Pi until `DELETE /jobs/{id}/timelapse` (after the client has stored its video), until the job
  is deleted, or for 14 days after the job ends. Rendering the video is the client's job (uckslice runs ffmpeg).

### Filament swaps (overprinting)

A job can pause itself for a filament change, so several colours print in **one** job with the Z reference kept.
Nothing re-homes or probes over the part. The G-code parks the head above the part first, then gives:

- `FILAMENT_SWAP COLOR=<name>`. The name is `[A-Za-z0-9_-]`, with no spaces; it is shown to the person.
- or `M600`, with no colour.

uckprint counts them at upload (`metadata.filament_swaps`). They are refused with `422 unsupported_command` for
laser/CNC jobs, and on a Klipper printer whose config lacks the `FILAMENT_SWAP` macro (or `M600`, if used).

- **Ender 5 (Klipper):**
  - The `FILAMENT_SWAP` macro in printer.cfg raises `idle_timeout` to 2 h, so heaters and steppers stay on.
  - It prints `uckprint filament_swap <color>` and calls `PAUSE`.
  - `RESUME` and `CANCEL_PRINT` set the idle timeout back to 30 min.
  - `M600` calls `FILAMENT_SWAP`.
  - pause_resume restores the position and G-code state on resume.
- **A350 (Marlin):** Snapmaker's firmware has no `M600`, because `ADVANCED_PAUSE_FEATURE` is off. uckprint does not
  send the line: it pauses the stream there itself and runs `pause_gcode`. On resume it runs `resume_gcode`. Then it
  restores the job's E mode (`M82`/`M83`), its E position (`G92 E`) and its feed, so hand extrusion during the pause
  doesn't change the next move.
- While paused:
  - the job is `paused`, with history actor `printer` and reason `filament swap: <color>`;
  - `job.filament_swap` is `{"color": "water-blue" | null, "index": 1, "count": 2}`. It is null at other times;
  - a `job.filament_swap` event carries the same object and `job_id`;
  - the `extrude` printer action works, to load and purge filament. Moves and homing stay refused;
  - resume the job as usual.

## Endpoints (summary)

| Method | Path | Scope | Purpose |
|---|---|---|---|
| GET | `/health` | none | liveness |
| GET | `/info` | `printers:read` | server version, API version, features |
| GET | `/printers` | `printers:read` | list with live status |
| GET | `/printers/{id}` | `printers:read` | one printer, live status, current job, queue summary |
| GET/PUT | `/printers/{id}/readiness` | read / `printers:operate` | bed clear + loaded filament/nozzle |
| POST | `/printers/{id}/queue/pause`, `/queue/resume` | `printers:operate` | stop/allow auto-start on this printer |
| POST | `/printers/{id}/actions` | `printers:control` | `connect`, `disconnect`, `home`, `move` (relative jog), `extrude` (negative: retract), `fan`, `motors_off`, `light` (on, brightness 0-1, color #rrggbb; printers with a Klipper `[neopixel case_light]`), `set_temperature`, `cooldown`, `emergency_stop`, `release`/`claim` (hand the port to OctoPrint and back). Motion is refused while printing (409); temperatures, fan and light are allowed. 202 means queued to the printer: a command the firmware rejects (e.g. Klipper `Must home axis first`, a cold extruder) shows up as a `printer.console` event (`!! ...` on Klipper, `Error:`/`echo:` on Marlin) |
| POST | `/printers/{id}/gcode` | `printers:gcode` | send raw lines |
| POST | `/jobs` | `jobs:write` | submit G-code + requirements (multipart) |
| GET | `/jobs` | `printers:read` | filter by `printer`, `state`, `source_system`, `source_ref`, `updated_since`; paged |
| GET | `/jobs/{id}` | `printers:read` | detail, progress, history |
| PATCH | `/jobs/{id}` | `jobs:write` | `position`, `hold`, `name` |
| POST | `/jobs/{id}/actions` | `jobs:write` / `printers:operate` | `cancel` (queued: jobs:write; running: operate), `pause`, `resume` |
| POST | `/jobs/{id}/reprint` | `jobs:write` | new job reusing the stored file (no re-upload) |
| DELETE | `/jobs/{id}` | `jobs:write` | remove a terminal or queued job and its file |
| GET | `/jobs/{id}/gcode` | `printers:read` | the stored file |
| GET | `/jobs/{id}/thumbnail` | `printers:read` | largest embedded thumbnail (PNG) |
| GET | `/jobs/{id}/timelapse/frames` | `camera:read` | timelapse frames: `{n, at, url}` each, plus `expected` and `tar_url` |
| GET | `/jobs/{id}/timelapse/frames/{n}` | `camera:read` | frame n (1-based), JPEG |
| GET | `/jobs/{id}/timelapse.tar` | `camera:read` | all frames as an uncompressed tar (`00001.jpg`, ...), streamed |
| DELETE | `/jobs/{id}/timelapse` | `jobs:write` | delete the frames (409 while the job runs) |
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
| `printer.console` | printer output that is not protocol traffic (`data.line`): replies to `POST /printers/{id}/gcode` such as M503, `echo:` messages, Klipper G-code responses |
| `job.created`, `job.state`, `job.progress` | job lifecycle; progress at most every 5 s or 1 % |
| `job.timelapse_frame` | a timelapse frame was saved: `data.job_id`, `data.n`, `data.frame_at` |
| `job.filament_swap` | the job paused at a filament swap: `data.job_id`, `data.filament_swap` (`{color, index, count}`) |
| `queue.changed` | reorder / hold / release / queue pause |

A `: ping` comment line is sent every 15 s so proxies keep the stream open.

Events are kept in a ring buffer (default 10 000) so a reconnect with `Last-Event-ID` replays what was missed;
if the id is too old the server sends `event: resync` and the client re-reads state with
`GET /jobs?source_system=uckslice&updated_since=<last seen>` and `GET /printers`. uckslice's api is a single
replica with strategy Recreate, so it reconnects on every deploy.

Cancelled jobs carry `ended_by` (token name and actor) and `end_reason` (the reason given with the cancel action).

This replaces uckslice's OctoPrint poller: one long-lived SSE connection from uckslice's api drives its push
notifications (`print_started`, `print_finished`, `needs_reset`, ...) and can be fanned out to browsers.

## How uckslice uses it

1. **Send job** (replaces `POST /api/files/local` with `select=true, print=false`):
   `POST /jobs` with `file`, `printer`, `requirements`, `source={"system":"uckslice","ref":"412","url":"https://slice.ruck.io/jobs/412"}`,
   `hold` per user choice, optional `preview`, header `Idempotency-Key`. Response `201` with the job (or `200` with the existing job on a
   repeated key).
2. **Status card**: `GET /printers/{id}`; live updates from `/events`.
3. **Operator**: "bed is clear, PLA 0.4 loaded" → `PUT /printers/{id}/readiness`. The next matching queued job starts.
4. **MCP `start_print`** becomes "release this held job" (`PATCH /jobs/{id} {"hold": false}`): the readiness gate still
   applies, now enforced by uckprint.
5. **Reprint**: `POST /jobs/{id}/reprint` instead of uploading the same G-code again.
6. **Camera**: uckslice proxies `GET /cameras/{id}/snapshot` and `/stream?fps=2` behind its own login.

## Out of scope for v1

Temperature history, gzip uploads, timelapse, multi-material/AMS, plugins, firmware flashing, print-failure detection. The API leaves room for them
(`features` in `/info`).
