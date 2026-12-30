//! HTTP API v1 (docs/openapi.yaml).
use std::{collections::BTreeMap, convert::Infallible, path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequestParts, Multipart, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
    routing::{get, post},
};
use base64::Engine;
use futures::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::{
    camera::{self, Camera},
    core::Core,
    db::{JobFilter, NewJob},
    events::{Replay, kind_matches},
    gcode,
    model::*,
    printer::{ActErr, Cmd, Control, JobAction, PrinterHandle},
    queue, timelapse,
};

#[derive(Clone)]
pub struct AppState {
    pub core: Arc<Core>,
    pub printers: Arc<BTreeMap<String, PrinterHandle>>,
    pub cameras: Arc<BTreeMap<String, Arc<Camera>>>,
}

pub fn router(st: AppState) -> Router {
    let upload_limit = (st.core.cfg.max_upload_mb as usize) * 1024 * 1024 + 16 * 1024 * 1024;
    let v1 = Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/info", get(info))
        .route("/printers", get(list_printers))
        .route("/printers/{id}", get(get_printer))
        .route("/printers/{id}/readiness", get(get_readiness).put(put_readiness))
        .route("/printers/{id}/queue/pause", post(queue_pause))
        .route("/printers/{id}/queue/resume", post(queue_resume))
        .route("/printers/{id}/actions", post(printer_action))
        .route("/printers/{id}/gcode", post(printer_gcode))
        .route("/jobs", get(list_jobs).post(submit_job).layer(DefaultBodyLimit::max(upload_limit)))
        .route("/jobs/{id}", get(get_job).patch(patch_job).delete(delete_job))
        .route("/jobs/{id}/actions", post(job_action))
        .route("/jobs/{id}/reprint", post(reprint_job))
        .route("/jobs/{id}/gcode", get(job_gcode))
        .route("/jobs/{id}/thumbnail", get(job_thumbnail))
        .route("/jobs/{id}/timelapse", axum::routing::delete(delete_timelapse))
        .route("/jobs/{id}/timelapse/frames", get(timelapse_frames))
        .route("/jobs/{id}/timelapse/frames/{n}", get(timelapse_frame))
        .route("/jobs/{id}/timelapse.tar", get(timelapse_tar))
        .route("/cameras", get(list_cameras))
        .route("/cameras/{id}/snapshot", get(camera_snapshot))
        .route("/cameras/{id}/stream", get(camera_stream))
        .route("/firmware", get(list_firmware))
        .route("/firmware/{name}/{file}", get(firmware_file))
        .route("/events", get(events));
    Router::new()
        .nest("/api/v1", v1)
        .route("/", get(|| async { "uckprint: see /api/v1/info\n" }))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(st)
        .layer(tower_http::trace::TraceLayer::new_for_http())
}

// ---- errors -------------------------------------------------------------------------------------

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    detail: String,
    blocked_reason: Option<String>,
}

impl ApiError {
    pub fn new(status: u16, code: &'static str, detail: impl Into<String>) -> Self {
        Self { status: StatusCode::from_u16(status).unwrap(), code, detail: detail.into(), blocked_reason: None }
    }
    fn not_found(what: &str) -> Self {
        Self::new(404, "not_found", format!("{what} not found"))
    }
    fn invalid(detail: impl Into<String>) -> Self {
        Self::new(422, "invalid_request", detail)
    }
    fn blocked(reason: &str) -> Self {
        let code = if matches!(reason, "nozzle_mismatch" | "filament_mismatch" | "tool_mismatch") {
            "requirements_mismatch"
        } else {
            "printer_not_ready"
        };
        let mut e = Self::new(409, code, format!("the job cannot start now: {reason}"));
        e.blocked_reason = Some(reason.into());
        e
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!("internal error: {e:#}");
        Self::new(500, "internal", "internal error")
    }
}

impl From<ActErr> for ApiError {
    fn from(e: ActErr) -> Self {
        Self::new(e.status, e.code, e.detail)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({
            "type": format!("https://github.com/ruckc/uckprint/blob/main/docs/api.md#{}", self.code),
            "title": self.status.canonical_reason().unwrap_or("error"),
            "status": self.status.as_u16(),
            "code": self.code,
            "detail": self.detail,
        });
        if let Some(b) = self.blocked_reason {
            body["blocked_reason"] = json!(b);
        }
        let mut r = (self.status, Json(body)).into_response();
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/problem+json"));
        r
    }
}

type R<T> = Result<T, ApiError>;

// ---- auth ---------------------------------------------------------------------------------------

pub fn hash_token(t: &str) -> String {
    hex::encode(Sha256::digest(t.as_bytes()))
}

pub struct Principal {
    pub token: String,
    pub scopes: Vec<String>,
    pub actor: Option<String>,
}

impl Principal {
    fn require(&self, scope: &str) -> R<()> {
        if self.scopes.iter().any(|s| s == scope || s == "admin") {
            Ok(())
        } else {
            Err(ApiError::new(403, "forbidden", format!("this token lacks the {scope} scope")))
        }
    }
    /// `token (actor)` for audit fields.
    fn who(&self) -> String {
        match &self.actor {
            Some(a) => format!("{} ({a})", self.token),
            None => self.token.clone(),
        }
    }
}

impl FromRequestParts<AppState> for Principal {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> R<Self> {
        let unauth = || ApiError::new(401, "unauthorized", "missing or invalid bearer token");
        let h = parts.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).ok_or_else(unauth)?;
        let tok = h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")).ok_or_else(unauth)?.trim();
        let t = st.core.db.token_lookup(&hash_token(tok))?.ok_or_else(unauth)?;
        let actor = parts
            .headers
            .get("x-uckprint-actor")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.chars().take(200).collect::<String>())
            .filter(|s| !s.is_empty());
        Ok(Principal { token: t.name, scopes: t.scopes, actor })
    }
}

// ---- helpers ------------------------------------------------------------------------------------

fn printer(st: &AppState, id: &str) -> R<PrinterHandle> {
    st.printers.get(id).cloned().ok_or_else(|| ApiError::not_found("printer"))
}

fn gate(st: &AppState, id: &str) -> R<queue::Gate> {
    let h = printer(st, id)?;
    let paused = st.core.db.queue_paused(id)?;
    Ok(h.live.borrow().gate(paused))
}

/// Fill `position` and `blocked_reason` for pending jobs, and live progress for running ones.
type QueueInfo = BTreeMap<String, (Option<i64>, Option<String>)>;

fn decorate(st: &AppState, jobs: &mut [Job]) -> R<()> {
    for j in jobs.iter_mut().filter(|j| timelapse::is_timelapse(j)) {
        j.timelapse = Some(TimelapseInfo {
            frames: timelapse::frames(&st.core.cfg.data_dir, &j.id).len() as u32,
            url: format!("/api/v1/jobs/{}/timelapse/frames", j.id),
        });
    }
    for j in jobs.iter_mut().filter(|j| j.state.is_running()) {
        if let Some(h) = st.printers.get(&j.printer) {
            let live = h.live.borrow();
            if live.current_job.as_deref() == Some(j.id.as_str()) {
                if let Some(p) = &live.progress {
                    j.progress = p.clone();
                }
                j.filament_swap = live.filament_swap.clone();
            }
        }
    }
    let mut cache: BTreeMap<String, QueueInfo> = BTreeMap::new();
    for j in jobs.iter_mut().filter(|j| j.state.is_pending()) {
        if !cache.contains_key(&j.printer) {
            let mut pending = st.core.db.pending_jobs(&j.printer)?;
            let r = st.core.db.readiness(&j.printer)?;
            let last = st.core.db.last_ended_job(&j.printer)?;
            if let Ok(g) = gate(st, &j.printer) {
                queue::annotate(&mut pending, g, &r, last.as_ref());
            }
            cache.insert(
                j.printer.clone(),
                pending.into_iter().map(|p| (p.id, (p.position, p.blocked_reason))).collect(),
            );
        }
        if let Some((pos, br)) = cache[&j.printer].get(&j.id) {
            j.position = *pos;
            j.blocked_reason = br.clone();
        }
    }
    Ok(())
}

fn load_job(st: &AppState, id: &str) -> R<Job> {
    let mut j = st.core.db.job(id)?.ok_or_else(|| ApiError::not_found("job"))?;
    decorate(st, std::slice::from_mut(&mut j))?;
    Ok(j)
}

fn printer_json(st: &AppState, id: &str) -> R<Value> {
    let h = printer(st, id)?;
    let cfg = st.core.cfg.printer(id).unwrap();
    let live = h.live.borrow().clone();
    let readiness = st.core.db.readiness(id)?;
    let paused = st.core.db.queue_paused(id)?;
    let mut pending = st.core.db.pending_jobs(id)?;
    let last = st.core.db.last_ended_job(id)?;
    queue::annotate(&mut pending, live.gate(paused), &readiness, last.as_ref());
    let next =
        queue::next_startable(&pending, live.gate(paused), &readiness, last.as_ref()).map(|i| pending[i].id.clone());
    let blocked = pending.iter().find(|j| j.state == JobState::Queued).and_then(|j| j.blocked_reason.clone());
    let current = match &live.current_job {
        Some(jid) => st.core.db.job(jid)?.map(|mut j| {
            j.history = None;
            if let Some(p) = &live.progress {
                j.progress = p.clone();
            }
            j.filament_swap = live.filament_swap.clone();
            j
        }),
        None => None,
    };
    let tools: Vec<Tool> = [Tool::Fdm, Tool::Laser, Tool::Cnc].into_iter().filter(|t| cfg.supports(*t)).collect();
    let cameras: Vec<&str> =
        st.core.cfg.cameras.iter().filter(|c| c.printer.as_deref() == Some(id)).map(|c| c.id.as_str()).collect();
    Ok(json!({
        "id": cfg.id,
        "name": cfg.name,
        "model": cfg.model,
        "firmware": {"name": live.firmware_name, "capabilities": live.capabilities},
        "build_volume": cfg.build_volume,
        "nozzles": cfg.nozzles,
        "tools": tools,
        "toolhead": live.toolhead,
        "enclosure": cfg.enclosure.then(|| json!({ "door_open": live.door_open })),
        "light": live.light.map(|[r, g, b]| {
            let hex = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            let level = r.max(g).max(b);
            let n = |v: f64| if level > 0.0 { v / level } else { 1.0 };
            json!({"on": level > 0.0, "brightness": level, "color": format!("#{:02x}{:02x}{:02x}", hex(n(r)), hex(n(g)), hex(n(b)))})
        }),
        "connection": live.connection,
        "state": live.state,
        "error": live.error,
        "heaters": live.heaters,
        "readiness": readiness,
        "queue": {
            "paused": paused,
            "length": pending.len(),
            "next_job_id": next,
            "blocked_reason": blocked,
        },
        "current_job": current,
        "camera_ids": cameras,
    }))
}

// ---- server -------------------------------------------------------------------------------------

async fn info(p: Principal) -> R<Json<Value>> {
    p.require("printers:read")?;
    Ok(Json(json!({
        "version": crate::VERSION,
        "api_version": "1",
        "features": ["cameras", "readiness", "idempotency", "thumbnails", "reprint", "events", "tools"],
    })))
}

// ---- printers -----------------------------------------------------------------------------------

async fn list_printers(State(st): State<AppState>, p: Principal) -> R<Json<Value>> {
    p.require("printers:read")?;
    let list = st.printers.keys().map(|id| printer_json(&st, id)).collect::<R<Vec<_>>>()?;
    Ok(Json(json!({ "printers": list })))
}

async fn get_printer(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<Json<Value>> {
    p.require("printers:read")?;
    Ok(Json(printer_json(&st, &id)?))
}

async fn get_readiness(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<Json<Readiness>> {
    p.require("printers:read")?;
    printer(&st, &id)?;
    Ok(Json(st.core.db.readiness(&id)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadinessUpdate {
    state: String,
    #[serde(default)]
    tool: Option<Tool>,
    filament: Option<String>,
    nozzle: Option<String>,
    /// CNC: the bit now mounted (required for tool=cnc).
    #[serde(default)]
    bit: Option<crate::model::Bit>,
    reason: Option<String>,
}

async fn put_readiness(
    State(st): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    Json(body): Json<ReadinessUpdate>,
) -> R<Json<Readiness>> {
    p.require("printers:operate")?;
    let h = printer(&st, &id)?;
    let cfg = st.core.cfg.printer(&id).unwrap();
    let cur = st.core.db.readiness(&id)?;
    let now = crate::now();
    let r = match body.state.as_str() {
        "ready" => {
            let tool = body.tool.unwrap_or_default();
            if !cfg.supports(tool) {
                return Err(ApiError::new(
                    422,
                    "unsupported_tool",
                    format!("{} does not take {} jobs", cfg.name, tool.as_str()),
                ));
            }
            if let Some(t) = h.live.borrow().toolhead.as_ref().and_then(|t| t.tool)
                && t != tool
            {
                return Err(ApiError::invalid(format!(
                    "the printer reports a {} toolhead, not {}",
                    t.as_str(),
                    tool.as_str()
                )));
            }
            let f = body.filament.filter(|s| !s.trim().is_empty()).map(|f| f.trim().to_ascii_lowercase());
            let n = body.nozzle.filter(|s| !s.trim().is_empty()).map(|n| n.trim().to_string());
            if tool == Tool::Fdm {
                let (Some(_), Some(n)) = (&f, &n) else {
                    return Err(ApiError::invalid("state=ready requires filament and nozzle"));
                };
                if !cfg.nozzles.is_empty() && !cfg.nozzles.iter().any(|x| x == n) {
                    return Err(ApiError::invalid(format!("nozzle {n:?} is not one of {:?}", cfg.nozzles)));
                }
            }
            let bit = if tool == Tool::Cnc {
                let Some(b) = body.bit else {
                    return Err(ApiError::invalid("state=ready with tool=cnc requires bit {type, diameter_mm}"));
                };
                if b.kind.trim().is_empty() || !(b.diameter_mm > 0.0 && b.diameter_mm < 50.0) {
                    return Err(ApiError::invalid("bit needs a type and a diameter_mm between 0 and 50"));
                }
                Some(b)
            } else {
                None
            };
            if h.live.borrow().current_job.is_some() {
                return Err(ApiError::new(409, "printer_busy", "a print is running; the bed is not clear"));
            }
            Readiness {
                state: "ready".into(),
                tool: Some(tool),
                filament: f,
                nozzle: n,
                bit,
                reason: body.reason,
                confirmed_by: Some(p.who()),
                confirmed_at: Some(now.clone()),
                updated_at: now,
            }
        }
        "needs_reset" => Readiness {
            state: "needs_reset".into(),
            reason: body.reason.or(Some(format!("marked by {}", p.who()))),
            updated_at: now,
            ..cur
        },
        _ => return Err(ApiError::invalid("state must be ready or needs_reset")),
    };
    st.core.db.set_readiness(&id, &r)?;
    st.core.events.publish("printer.readiness", Some(&id), json!({ "readiness": r }));
    h.kick();
    Ok(Json(r))
}

async fn set_queue_paused(st: AppState, p: Principal, id: String, paused: bool) -> R<Json<Value>> {
    p.require("printers:operate")?;
    let h = printer(&st, &id)?;
    st.core.db.set_queue_paused(&id, paused)?;
    st.core.events.publish("queue.changed", Some(&id), json!({"paused": paused, "actor": p.who()}));
    h.kick();
    Ok(Json(printer_json(&st, &id)?))
}

async fn queue_pause(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<Json<Value>> {
    set_queue_paused(st, p, id, true).await
}

async fn queue_resume(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<Json<Value>> {
    set_queue_paused(st, p, id, false).await
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum PrinterActionBody {
    Connect,
    Disconnect,
    Home {
        #[serde(default)]
        axes: Vec<String>,
    },
    SetTemperature {
        heater: String,
        target: f64,
    },
    Cooldown,
    /// Relative jog (mm); speed in mm/s (default 50 for X/Y, 5 for Z-only moves).
    Move {
        x: Option<f64>,
        y: Option<f64>,
        z: Option<f64>,
        speed_mm_s: Option<f64>,
    },
    /// Extrude (positive length) or retract (negative), mm; speed in mm/s (default 5).
    Extrude {
        length_mm: f64,
        speed_mm_s: Option<f64>,
    },
    /// Part-cooling fan speed, 0.0 (off) to 1.0.
    Fan {
        speed: f64,
    },
    MotorsOff,
    /// Case light (printers reporting `firmware.capabilities.light`): on/off, brightness 0-1 (default 1), colour
    /// `#rrggbb` (default white).
    Light {
        on: bool,
        brightness: Option<f64>,
        color: Option<String>,
    },
    /// CNC printers: make the current head position the work origin on the given axes (default all three). Use
    /// after a bit change with `["z"]`, having touched the new bit off on the stock top.
    SetWorkOrigin {
        #[serde(default)]
        axes: Vec<String>,
    },
    EmergencyStop,
    /// Close the port and leave the printer to another host (OctoPrint) until `claim`. Persists across restarts.
    Release,
    Claim,
}

async fn printer_action(
    State(st): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    Json(body): Json<PrinterActionBody>,
) -> R<StatusCode> {
    p.require("printers:control")?;
    let h = printer(&st, &id)?;
    match body {
        PrinterActionBody::Connect => {
            let _ = h.tx.send(Cmd::Connect).await;
        }
        PrinterActionBody::Disconnect => h.call(Cmd::Disconnect).await?,
        PrinterActionBody::EmergencyStop => {
            let _ = h.tx.send(Cmd::EmergencyStop { actor: p.who() }).await;
        }
        PrinterActionBody::Home { axes } => {
            let mut a = vec![];
            for x in axes {
                match x.to_ascii_lowercase().as_str() {
                    "x" => a.push('x'),
                    "y" => a.push('y'),
                    "z" => a.push('z'),
                    _ => return Err(ApiError::invalid("axes must be x, y or z")),
                }
            }
            h.call(|reply| Cmd::Control { control: Control::Home(a), reply }).await?
        }
        PrinterActionBody::SetTemperature { heater, target } => {
            let max = match heater.as_str() {
                "tool0" => 300.0,
                "bed" => 130.0,
                _ => return Err(ApiError::invalid("heater must be tool0 or bed")),
            };
            if !(0.0..=max).contains(&target) {
                return Err(ApiError::invalid(format!("target must be between 0 and {max}")));
            }
            h.call(|reply| Cmd::Control { control: Control::SetTemperature { heater, target }, reply }).await?
        }
        PrinterActionBody::Cooldown => h.call(|reply| Cmd::Control { control: Control::Cooldown, reply }).await?,
        PrinterActionBody::Move { x, y, z, speed_mm_s } => {
            let axes = [x, y, z];
            if axes.iter().all(Option::is_none) {
                return Err(ApiError::invalid("give at least one of x, y, z (mm, relative)"));
            }
            if axes.iter().flatten().any(|d| !d.is_finite() || d.abs() > 500.0) {
                return Err(ApiError::invalid("each move must be within ±500 mm"));
            }
            let default = if x.is_none() && y.is_none() { 5.0 } else { 50.0 };
            let speed = speed_mm_s.unwrap_or(default);
            if !(0.1..=500.0).contains(&speed) {
                return Err(ApiError::invalid("speed_mm_s must be between 0.1 and 500"));
            }
            h.call(|reply| Cmd::Control { control: Control::Move { x, y, z, speed }, reply }).await?
        }
        PrinterActionBody::Extrude { length_mm, speed_mm_s } => {
            if !length_mm.is_finite() || length_mm == 0.0 || length_mm.abs() > 200.0 {
                return Err(ApiError::invalid("length_mm must be non-zero and within ±200"));
            }
            let speed = speed_mm_s.unwrap_or(5.0);
            if !(0.1..=50.0).contains(&speed) {
                return Err(ApiError::invalid("speed_mm_s must be between 0.1 and 50"));
            }
            h.call(|reply| Cmd::Control { control: Control::Extrude { length: length_mm, speed }, reply }).await?
        }
        PrinterActionBody::Fan { speed } => {
            if !(0.0..=1.0).contains(&speed) {
                return Err(ApiError::invalid("speed must be between 0.0 and 1.0"));
            }
            h.call(|reply| Cmd::Control { control: Control::Fan(speed), reply }).await?
        }
        PrinterActionBody::MotorsOff => h.call(|reply| Cmd::Control { control: Control::MotorsOff, reply }).await?,
        PrinterActionBody::Light { on, brightness, color } => {
            if h.live.borrow().capabilities.get("light") != Some(&true) {
                return Err(ApiError::new(422, "unsupported_command", format!("{id} has no case light")));
            }
            let level = brightness.unwrap_or(1.0);
            if !(0.0..=1.0).contains(&level) {
                return Err(ApiError::invalid("brightness must be between 0.0 and 1.0"));
            }
            let [r, g, b] = match color.as_deref() {
                None => [1.0; 3],
                Some(c) => parse_color(c).ok_or_else(|| ApiError::invalid("color must be #rrggbb"))?,
            };
            let k = if on { level } else { 0.0 };
            let control = Control::Light { r: r * k, g: g * k, b: b * k };
            h.call(|reply| Cmd::Control { control, reply }).await?
        }
        PrinterActionBody::SetWorkOrigin { axes } => {
            if st.core.cfg.printer(&id).is_none_or(|c| c.cnc.is_none()) {
                return Err(ApiError::new(422, "unsupported_command", format!("{id} has no CNC support configured")));
            }
            let mut a = vec![];
            for x in if axes.is_empty() { vec!["x".into(), "y".into(), "z".into()] } else { axes } {
                let c = match x.to_ascii_lowercase().as_str() {
                    "x" => 'x',
                    "y" => 'y',
                    "z" => 'z',
                    _ => return Err(ApiError::invalid("axes must be x, y or z")),
                };
                if !a.contains(&c) {
                    a.push(c);
                }
            }
            h.call(|reply| Cmd::Control { control: Control::SetWorkOrigin(a), reply }).await?
        }
        b @ (PrinterActionBody::Release | PrinterActionBody::Claim) => {
            let release = matches!(b, PrinterActionBody::Release);
            st.core
                .set_released(&id, release, &p.who())
                .map_err(|e| ApiError::new(409, "printer_busy", e.to_string()))?;
        }
    }
    Ok(StatusCode::ACCEPTED)
}

/// `#rrggbb` as channels 0.0-1.0.
fn parse_color(s: &str) -> Option<[f64; 3]> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let ch = |i: usize| u8::from_str_radix(h.get(i..i + 2)?, 16).ok().map(|v| v as f64 / 255.0);
    Some([ch(0)?, ch(2)?, ch(4)?])
}

#[derive(Deserialize)]
struct GcodeBody {
    lines: Vec<String>,
    #[serde(default)]
    while_printing: bool,
}

async fn printer_gcode(
    State(st): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    Json(body): Json<GcodeBody>,
) -> R<StatusCode> {
    p.require("printers:gcode")?;
    if body.lines.is_empty() || body.lines.len() > 100 {
        return Err(ApiError::invalid("send 1 to 100 lines"));
    }
    let h = printer(&st, &id)?;
    h.call(|reply| Cmd::Gcode { lines: body.lines, while_printing: body.while_printing, reply }).await?;
    Ok(StatusCode::ACCEPTED)
}

// ---- jobs ---------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct ListQuery {
    printer: Option<String>,
    state: Option<String>,
    source_system: Option<String>,
    source_ref: Option<String>,
    updated_since: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

fn encode_cursor(j: &Job) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{}|{}", j.created_at, j.id))
}

async fn list_jobs(State(st): State<AppState>, p: Principal, Query(q): Query<ListQuery>) -> R<Json<Value>> {
    p.require("printers:read")?;
    let mut states = vec![];
    for s in q.state.iter().flat_map(|s| s.split(',')).map(str::trim).filter(|s| !s.is_empty()) {
        if s == "active" {
            states.extend(JobState::ACTIVE);
        } else {
            states.push(JobState::parse(s).ok_or_else(|| ApiError::invalid(format!("unknown state {s:?}")))?);
        }
    }
    let updated_since = match q.updated_since {
        Some(s) => Some(
            chrono::DateTime::parse_from_rfc3339(&s)
                .map_err(|_| ApiError::invalid("updated_since must be RFC 3339"))?
                .with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        ),
        None => None,
    };
    let before = match q.cursor {
        Some(c) => {
            let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(c)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .ok_or_else(|| ApiError::invalid("bad cursor"))?;
            let (a, b) = raw.split_once('|').ok_or_else(|| ApiError::invalid("bad cursor"))?;
            Some((a.to_string(), b.to_string()))
        }
        None => None,
    };
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let mut jobs = st.core.db.list_jobs(&JobFilter {
        printer: q.printer,
        states,
        source_system: q.source_system,
        source_ref: q.source_ref,
        updated_since,
        limit: limit + 1,
        before,
    })?;
    let next = (jobs.len() > limit).then(|| {
        jobs.truncate(limit);
        encode_cursor(jobs.last().unwrap())
    });
    decorate(&st, &mut jobs)?;
    Ok(Json(json!({ "jobs": jobs, "next_cursor": next })))
}

async fn get_job(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<Json<Job>> {
    p.require("printers:read")?;
    Ok(Json(load_job(&st, &id)?))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct JobSubmit {
    printer: String,
    name: Option<String>,
    #[serde(default)]
    hold: bool,
    position: Option<i64>,
    requirements: Requirements,
    #[serde(default)]
    source: Source,
    #[serde(default)]
    metadata: GcodeMetadata,
    sha256: Option<String>,
    #[serde(default)]
    require_ready: bool,
}

struct TempFile(Option<PathBuf>);
impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn idem_key(p: &Principal, headers: &HeaderMap) -> R<Option<String>> {
    match headers.get("idempotency-key") {
        None => Ok(None),
        Some(v) => {
            let k = v.to_str().map_err(|_| ApiError::invalid("bad Idempotency-Key"))?;
            if k.is_empty() || k.len() > 200 {
                return Err(ApiError::invalid("Idempotency-Key must be 1-200 characters"));
            }
            Ok(Some(format!("{}:{k}", p.token)))
        }
    }
}

/// Check and normalise requirements (lowercase filament; laser/CNC jobs carry no nozzle or filament).
fn validate_requirements(st: &AppState, printer_id: &str, req: &Requirements) -> R<Requirements> {
    let cfg =
        st.core.cfg.printer(printer_id).ok_or_else(|| ApiError::invalid(format!("unknown printer {printer_id:?}")))?;
    if !cfg.supports(req.tool) {
        return Err(ApiError::new(
            422,
            "unsupported_tool",
            format!("{} does not take {} jobs", cfg.name, req.tool.as_str()),
        ));
    }
    if req.tool != Tool::Fdm {
        if req.laser_w.is_some() && req.tool != Tool::Laser {
            return Err(ApiError::invalid("requirements.laser_w only applies to laser jobs"));
        }
        return Ok(Requirements { nozzle: String::new(), filament: String::new(), ..req.clone() });
    }
    if req.laser_w.is_some() {
        return Err(ApiError::invalid("requirements.laser_w only applies to laser jobs"));
    }
    if req.nozzle.trim().is_empty() || req.filament.trim().is_empty() {
        return Err(ApiError::invalid("requirements.nozzle and requirements.filament are required"));
    }
    if !cfg.nozzles.is_empty() && !cfg.nozzles.iter().any(|n| n == req.nozzle.trim()) {
        return Err(ApiError::new(
            422,
            "requirements_mismatch",
            format!("{} does not take a {} nozzle (known: {:?})", cfg.name, req.nozzle, cfg.nozzles),
        ));
    }
    Ok(Requirements {
        filament: req.filament.trim().to_ascii_lowercase(),
        nozzle: req.nozzle.trim().to_string(),
        ..req.clone()
    })
}

/// CNC upload checks beyond the X/Y size: the safety rules found by the analysis, the cut depth against the stock
/// and the configured limit, and the Z travel. Errors are 422.
fn check_cnc(
    a: &gcode::Analysis,
    req: &Requirements,
    info: Option<&crate::model::CncInfo>,
    pcfg: &crate::config::PrinterConfig,
) -> R<()> {
    let mismatch = |d: String| ApiError::new(422, "requirements_mismatch", d);
    if req.bit.is_none() {
        return Err(ApiError::invalid("CNC jobs need requirements.bit {type, diameter_mm}"));
    }
    if let Some(s) = &req.sequence
        && (s.count == 0 || s.index >= s.count || s.group.trim().is_empty())
    {
        return Err(ApiError::invalid("requirements.sequence needs a group and 0 <= index < count"));
    }
    if let Some(i) = &a.cnc_issue {
        return Err(mismatch(i.clone()));
    }
    if a.spindle_commands == 0 {
        return Err(mismatch("the G-code never starts the spindle (M3 P<percent>)".into()));
    }
    let Some((lo, hi)) = a.z_range else {
        return Err(mismatch("the G-code has no Z moves".into()));
    };
    let tol = pcfg.bounds_tolerance_mm;
    if let Some(st) = info.and_then(|c| c.stock_mm)
        && lo < -st.z - tol
    {
        return Err(ApiError::new(
            422,
            "out_of_bounds",
            format!("the deepest cut is Z{lo:.2}, below the stock (metadata.cnc.stock_mm.z = {})", st.z),
        ));
    }
    let tc = pcfg.cnc.as_ref();
    if let Some(max) = tc.and_then(|t| t.max_depth_mm)
        && lo < -max - tol
    {
        return Err(ApiError::new(
            422,
            "out_of_bounds",
            format!("the deepest cut is Z{lo:.2}, deeper than this printer allows ({max} mm)"),
        ));
    }
    if hi - lo > pcfg.build_volume.z + tol {
        return Err(ApiError::new(
            422,
            "out_of_bounds",
            format!(
                "the job spans {:.1} mm of Z, more than the machine's travel ({:.0} mm)",
                hi - lo,
                pcfg.build_volume.z
            ),
        ));
    }
    Ok(())
}

/// 409 unless a job with these requirements could start immediately (used with require_ready).
fn check_ready_now(st: &AppState, printer_id: &str, req: &Requirements, exclude: Option<&str>) -> R<()> {
    let g = gate(st, printer_id)?;
    let r = st.core.db.readiness(printer_id)?;
    if let Some(b) = queue::own_block(false, req, g, &r) {
        return Err(ApiError::blocked(b));
    }
    let pending = st.core.db.pending_jobs(printer_id)?;
    let last = st.core.db.last_ended_job(printer_id)?;
    if let Some(b) = queue::sequence_block(req, queue::open_sequence(last.as_ref(), &pending).as_ref()) {
        return Err(ApiError::blocked(b));
    }
    if pending.iter().any(|j| {
        Some(j.id.as_str()) != exclude
            && j.state == JobState::Queued
            && queue::own_block(false, &j.requirements, g, &r).is_none()
    }) {
        return Err(ApiError::blocked("waiting_turn"));
    }
    Ok(())
}

fn store_rel(kind: &str, sha: &str, ext: &str) -> String {
    format!("{kind}/{sha}.{ext}")
}

async fn submit_job(State(st): State<AppState>, p: Principal, headers: HeaderMap, mut mp: Multipart) -> R<Response> {
    p.require("jobs:write")?;
    let key = idem_key(&p, &headers)?;
    if let Some(k) = &key
        && let Some(j) = st.core.db.job_by_idempotency_key(k)?
    {
        return Ok((StatusCode::OK, Json(load_job(&st, &j.id)?)).into_response());
    }
    let core = &st.core;
    let max = core.cfg.max_upload_mb * 1024 * 1024;
    let mut submit: Option<JobSubmit> = None;
    let mut file: Option<(TempFile, String, u64, String)> = None; // tmp, sha, size, filename
    let mut preview: Option<(Vec<u8>, &'static str)> = None;
    while let Some(mut field) =
        mp.next_field().await.map_err(|e| ApiError::invalid(format!("bad multipart body: {e}")))?
    {
        match field.name().unwrap_or("") {
            "job" => {
                let text = field.text().await.map_err(|e| ApiError::invalid(e.to_string()))?;
                submit = Some(serde_json::from_str(&text).map_err(|e| ApiError::invalid(format!("job: {e}")))?);
            }
            "file" => {
                let fname = field.file_name().unwrap_or("job.gcode").to_string();
                let tmp_dir = core.data_path("tmp");
                let path = tmp_dir.join(ulid::Ulid::generate().to_string());
                let guard = TempFile(Some(path.clone()));
                let mut out = tokio::fs::File::create(&path).await.map_err(anyhow::Error::from)?;
                let mut hasher = Sha256::new();
                let mut size = 0u64;
                while let Some(chunk) = field.chunk().await.map_err(|e| ApiError::invalid(format!("upload: {e}")))? {
                    size += chunk.len() as u64;
                    if size > max {
                        return Err(ApiError::new(
                            413,
                            "too_large",
                            format!("larger than {} MiB", core.cfg.max_upload_mb),
                        ));
                    }
                    hasher.update(&chunk);
                    out.write_all(&chunk).await.map_err(anyhow::Error::from)?;
                }
                out.flush().await.map_err(anyhow::Error::from)?;
                file = Some((guard, hex::encode(hasher.finalize()), size, fname));
            }
            "preview" => {
                let ct = field.content_type().unwrap_or("").to_ascii_lowercase();
                let data = field.bytes().await.map_err(|e| ApiError::invalid(e.to_string()))?;
                if data.len() > 5 * 1024 * 1024 {
                    return Err(ApiError::new(413, "too_large", "preview larger than 5 MiB"));
                }
                let mime = if data.starts_with(&[0x89, b'P', b'N', b'G']) {
                    "png"
                } else if data.starts_with(&[0xFF, 0xD8]) {
                    "jpg"
                } else {
                    return Err(ApiError::invalid(format!("preview must be PNG or JPEG (got {ct:?})")));
                };
                preview = Some((data.to_vec(), mime));
            }
            other => return Err(ApiError::invalid(format!("unexpected multipart part {other:?}"))),
        }
    }
    let sub = submit.ok_or_else(|| ApiError::invalid("missing part \"job\""))?;
    let (tmp, sha, size, fname) = file.ok_or_else(|| ApiError::invalid("missing part \"file\""))?;
    let req = validate_requirements(&st, &sub.printer, &sub.requirements)?;
    if let Some(want) = &sub.sha256
        && !want.eq_ignore_ascii_case(&sha)
    {
        return Err(ApiError::invalid(format!("sha256 mismatch: received {sha}")));
    }
    if size == 0 {
        return Err(ApiError::new(422, "invalid_gcode", "the file is empty"));
    }
    // analyze
    let tmp_path = tmp.0.clone().unwrap();
    let a = tokio::task::spawn_blocking(move || {
        gcode::analyze(std::io::BufReader::with_capacity(256 * 1024, std::fs::File::open(tmp_path)?))
    })
    .await
    .map_err(anyhow::Error::from)?
    .map_err(|e| ApiError::new(422, "invalid_gcode", format!("cannot read G-code: {e}")))?;
    if a.command_lines == 0 {
        return Err(ApiError::new(422, "invalid_gcode", "the file contains no G-code commands"));
    }
    let pcfg = core.cfg.printer(&sub.printer).unwrap();
    if a.metadata.timelapse_frames.is_some() {
        check_timelapse(&st, &sub.printer)?;
    }
    if a.metadata.filament_swaps.is_some() {
        check_filament_swap(&st, &sub.printer, &req, a.uses_m600)?;
    }
    let parsed = &a.metadata;
    if let Some(model) = &parsed.sliced_for
        && !pcfg.sliced_for.is_empty()
        && !pcfg.sliced_for.iter().any(|s| s == model)
    {
        return Err(ApiError::new(
            422,
            "requirements_mismatch",
            format!("the G-code was sliced for {model:?}, not for {} (accepted: {:?})", pcfg.id, pcfg.sliced_for),
        ));
    }
    if let Some(t) = &parsed.tool
        && t != req.tool.as_str()
    {
        return Err(ApiError::new(
            422,
            "requirements_mismatch",
            format!("the G-code header says tool {t} but requirements.tool is {}", req.tool.as_str()),
        ));
    }
    if req.tool == Tool::Fdm {
        if let Some(n) = &parsed.nozzle_diameter
            && !queue::same_nozzle(n, &req.nozzle)
        {
            return Err(ApiError::new(
                422,
                "requirements_mismatch",
                format!("the G-code was sliced for a {n} nozzle but requirements.nozzle is {}", req.nozzle),
            ));
        }
        if let Some(ft) = &parsed.filament_type
            && !ft.eq_ignore_ascii_case(&req.filament)
        {
            return Err(ApiError::new(
                422,
                "requirements_mismatch",
                format!("the G-code was sliced for {ft} but requirements.filament is {}", req.filament),
            ));
        }
        if a.spindle_commands > 0 {
            return Err(ApiError::new(
                422,
                "requirements_mismatch",
                "the G-code switches on a laser or spindle (M3/M4) but requirements.tool is fdm",
            ));
        }
        if let Some(e) = a.bounds_error(&pcfg.build_volume, pcfg.bounds_tolerance_mm) {
            return Err(ApiError::new(422, "out_of_bounds", e));
        }
    } else {
        if a.extrusion_moves > 0 {
            return Err(ApiError::new(
                422,
                "requirements_mismatch",
                format!("the G-code extrudes filament but requirements.tool is {}", req.tool.as_str()),
            ));
        }
        let area = pcfg.work_area(req.tool);
        if let Some(e) = a.work_area_error(area.x, area.y, pcfg.bounds_tolerance_mm) {
            return Err(ApiError::new(422, "out_of_bounds", e));
        }
        if req.tool == Tool::Cnc {
            check_cnc(&a, &req, sub.metadata.cnc.as_ref(), pcfg)?;
        }
    }
    if sub.require_ready {
        check_ready_now(&st, &sub.printer, &req, None)?;
    }
    // store content-addressed
    let rel = store_rel("files", &sha, "gcode");
    let dest = core.data_path(&rel);
    if dest.exists() {
        drop(tmp);
    } else {
        let mut tmp = tmp;
        tokio::fs::rename(tmp.0.take().unwrap(), &dest).await.map_err(anyhow::Error::from)?;
    }
    let has_thumbnail = a.thumbnail.is_some();
    let mut preview_rel = None;
    let previews = [preview, a.thumbnail.map(|(_, mime, d)| (d, if mime == "image/png" { "png" } else { "jpg" }))];
    if let Some((data, ext)) = previews.into_iter().flatten().next() {
        let psha = hex::encode(Sha256::digest(&data));
        let prel = store_rel("previews", &psha, ext);
        let ppath = core.data_path(&prel);
        if !ppath.exists() {
            tokio::fs::write(&ppath, &data).await.map_err(anyhow::Error::from)?;
        }
        preview_rel = Some(prel);
    }
    let id = format!("j_{}", ulid::Ulid::generate());
    let name = sub.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| fname.clone());
    let mut metadata = sub.metadata.clone().or(a.metadata.clone());
    // What uckprint measured, not what the client claims.
    metadata.work_bounds_mm = a.metadata.work_bounds_mm;
    metadata.timelapse_frames = a.metadata.timelapse_frames;
    metadata.filament_swaps = a.metadata.filament_swaps;
    metadata.work_bounds_z_mm = (req.tool == Tool::Cnc)
        .then_some(a.z_range)
        .flatten()
        .map(|(lo, hi)| [(lo * 1000.0).round() / 1000.0, (hi * 1000.0).round() / 1000.0]);
    let new = NewJob {
        id: id.clone(),
        printer: sub.printer.clone(),
        name,
        hold: sub.hold,
        position: sub.position,
        requirements: req,
        source: sub.source.clone(),
        metadata,
        file_name: fname,
        file_path: rel,
        size_bytes: size,
        sha256: sha,
        has_thumbnail,
        preview_path: preview_rel,
        reprint_of: None,
        created_by: p.token.clone(),
        actor: p.actor.clone(),
        idempotency_key: key.clone(),
    };
    if let Err(e) = core.db.insert_job(new) {
        // A concurrent request with the same Idempotency-Key won the race.
        if let Some(k) = &key
            && let Some(j) = core.db.job_by_idempotency_key(k)?
        {
            return Ok((StatusCode::OK, Json(load_job(&st, &j.id)?)).into_response());
        }
        return Err(e.into());
    }
    created(&st, &id, &sub.printer)
}

fn created(st: &AppState, id: &str, printer_id: &str) -> R<Response> {
    let job = load_job(st, id)?;
    st.core.events.publish(
        "job.created",
        Some(printer_id),
        json!({"job_id": id, "state": job.state, "source_ref": job.source.source_ref(), "name": job.name}),
    );
    st.core.events.publish("queue.changed", Some(printer_id), json!({"job_id": id}));
    if let Some(h) = st.printers.get(printer_id) {
        h.kick();
    }
    let mut r = (StatusCode::CREATED, Json(job)).into_response();
    r.headers_mut().insert(header::LOCATION, HeaderValue::from_str(&format!("/api/v1/jobs/{id}")).unwrap());
    Ok(r)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ReprintBody {
    hold: Option<bool>,
    position: Option<i64>,
    name: Option<String>,
    requirements: Option<Requirements>,
    source: Option<Source>,
    #[serde(default)]
    require_ready: bool,
}

async fn reprint_job(
    State(st): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<ReprintBody>>,
) -> R<Response> {
    p.require("jobs:write")?;
    let body = body.map(|b| b.0).unwrap_or_default();
    let key = idem_key(&p, &headers)?;
    if let Some(k) = &key
        && let Some(j) = st.core.db.job_by_idempotency_key(k)?
    {
        return Ok((StatusCode::OK, Json(load_job(&st, &j.id)?)).into_response());
    }
    let src = st.core.db.job(&id)?.ok_or_else(|| ApiError::not_found("job"))?;
    if !st.core.data_path(&src.file_path).exists() {
        return Err(ApiError::new(410, "gone", "the G-code of that job is no longer stored"));
    }
    let req = body.requirements.unwrap_or(src.requirements.clone());
    let req = validate_requirements(&st, &src.printer, &req)?;
    if req.tool != src.requirements.tool {
        return Err(ApiError::new(
            422,
            "requirements_mismatch",
            format!("the G-code is a {} job; a reprint cannot change the tool", src.requirements.tool.as_str()),
        ));
    }
    if body.require_ready {
        check_ready_now(&st, &src.printer, &req, None)?;
    }
    let new_id = format!("j_{}", ulid::Ulid::generate());
    st.core.db.insert_job(NewJob {
        id: new_id.clone(),
        printer: src.printer.clone(),
        name: body.name.unwrap_or(src.name.clone()),
        hold: body.hold.unwrap_or(false),
        position: body.position,
        requirements: req,
        source: body.source.unwrap_or(src.source.clone()),
        metadata: src.metadata.clone(),
        file_name: src.file.name.clone(),
        file_path: src.file_path.clone(),
        size_bytes: src.file.size_bytes,
        sha256: src.file.sha256.clone(),
        has_thumbnail: src.file.has_thumbnail,
        preview_path: src.preview_path.clone(),
        reprint_of: Some(src.id.clone()),
        created_by: p.token.clone(),
        actor: p.actor.clone(),
        idempotency_key: key,
    })?;
    created(&st, &new_id, &src.printer)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchJob {
    position: Option<i64>,
    hold: Option<bool>,
    name: Option<String>,
    #[serde(default)]
    require_ready: bool,
}

async fn patch_job(
    State(st): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    Json(body): Json<PatchJob>,
) -> R<Json<Job>> {
    p.require("jobs:write")?;
    let job = st.core.db.job(&id)?.ok_or_else(|| ApiError::not_found("job"))?;
    if !job.state.is_pending() {
        return Err(ApiError::new(
            409,
            "conflict",
            format!("the job is {}; only held or queued jobs can change", job.state.as_str()),
        ));
    }
    if let Some(n) = body.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        st.core.db.rename_job(&id, n)?;
    }
    if let Some(pos) = body.position {
        st.core.db.move_job(&id, &job.printer, pos.max(0))?;
    }
    let who = p.who();
    match body.hold {
        Some(true) => {
            st.core.transition(&id, Some(&[JobState::Queued, JobState::Held]), JobState::Held, Some(&who), None)?;
        }
        Some(false) => {
            if body.require_ready {
                check_ready_now(&st, &job.printer, &job.requirements, Some(&id))?;
            }
            st.core.transition(
                &id,
                Some(&[JobState::Queued, JobState::Held]),
                JobState::Queued,
                Some(&who),
                Some("released"),
            )?;
        }
        None => {}
    }
    st.core.events.publish("queue.changed", Some(&job.printer), json!({"job_id": id}));
    printer(&st, &job.printer)?.kick();
    Ok(Json(load_job(&st, &id)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobActionBody {
    action: String,
    reason: Option<String>,
}

async fn job_action(
    State(st): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    Json(body): Json<JobActionBody>,
) -> R<(StatusCode, Json<Job>)> {
    let job = st.core.db.job(&id)?.ok_or_else(|| ApiError::not_found("job"))?;
    let action = match body.action.as_str() {
        "cancel" => JobAction::Cancel,
        "pause" => JobAction::Pause,
        "resume" => JobAction::Resume,
        _ => return Err(ApiError::invalid("action must be cancel, pause or resume")),
    };
    let who = p.who();
    if job.state.is_pending() && action == JobAction::Cancel {
        p.require("jobs:write")?;
        st.core.db.set_job_end(&id, None, Some(&who), body.reason.as_deref())?;
        if !st.core.transition(
            &id,
            Some(&[JobState::Held, JobState::Queued]),
            JobState::Cancelled,
            Some(&who),
            body.reason.as_deref(),
        )? {
            return Err(ApiError::new(409, "conflict", "the job changed state; retry"));
        }
        st.core.events.publish("queue.changed", Some(&job.printer), json!({"job_id": id}));
    } else if job.state.is_running() {
        p.require("printers:operate")?;
        let h = printer(&st, &job.printer)?;
        let reason = body.reason.clone();
        h.call(|reply| Cmd::JobAction { job_id: id.clone(), action, actor: who, reason, reply }).await?;
    } else {
        return Err(ApiError::new(409, "conflict", format!("cannot {} a {} job", body.action, job.state.as_str())));
    }
    Ok((StatusCode::ACCEPTED, Json(load_job(&st, &id)?)))
}

async fn delete_job(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<StatusCode> {
    p.require("jobs:write")?;
    let job = st.core.db.job(&id)?.ok_or_else(|| ApiError::not_found("job"))?;
    if job.state.is_running() {
        return Err(ApiError::new(409, "conflict", "cancel the running job first"));
    }
    st.core.db.delete_job(&id)?;
    let _ = tokio::fs::remove_dir_all(timelapse::dir(&st.core.cfg.data_dir, &id)).await;
    for rel in [Some(job.file_path.clone()), job.preview_path.clone()].into_iter().flatten() {
        if st.core.db.file_refs(&rel)? == 0 {
            let _ = tokio::fs::remove_file(st.core.data_path(&rel)).await;
        }
    }
    if job.state.is_pending() {
        st.core.events.publish("queue.changed", Some(&job.printer), json!({"job_id": id, "deleted": true}));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn job_gcode(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<Response> {
    p.require("printers:read")?;
    let job = st.core.db.job(&id)?.ok_or_else(|| ApiError::not_found("job"))?;
    let f = tokio::fs::File::open(st.core.data_path(&job.file_path))
        .await
        .map_err(|_| ApiError::new(410, "gone", "the G-code is no longer stored"))?;
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(f));
    let disp = format!("attachment; filename=\"{}\"", job.file.name.replace(['"', '\\', '\r', '\n'], "_"));
    Ok((
        [
            (header::CONTENT_TYPE, "text/x-gcode".to_string()),
            (header::CONTENT_LENGTH, job.file.size_bytes.to_string()),
            (header::CONTENT_DISPOSITION, disp),
        ],
        body,
    )
        .into_response())
}

// ---- firmware -----------------------------------------------------------------------------------
// Unauthenticated: open-source builds anyone may have, served so the owner can download them from a browser.

fn firmware_info(st: &AppState, name: &str) -> Option<Value> {
    if !crate::config::valid_firmware_name(name) {
        return None;
    }
    let text = std::fs::read_to_string(st.core.cfg.firmware_dir.join(name).join("info.json")).ok()?;
    let mut v: Value = serde_json::from_str(&text).ok()?;
    v["download_url"] = json!(format!("/api/v1/firmware/{name}/firmware.bin"));
    v["config_url"] = json!(format!("/api/v1/firmware/{name}/firmware.config"));
    Some(v)
}

async fn list_firmware(State(st): State<AppState>) -> R<Json<Value>> {
    let mut names: Vec<String> = std::fs::read_dir(&st.core.cfg.firmware_dir)
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    names.sort();
    let list: Vec<Value> = names.iter().filter_map(|n| firmware_info(&st, n)).collect();
    Ok(Json(json!({ "firmware": list })))
}

async fn firmware_file(State(st): State<AppState>, Path((name, file)): Path<(String, String)>) -> R<Response> {
    let ct = match file.as_str() {
        "firmware.bin" => "application/octet-stream",
        "firmware.config" => "text/plain; charset=utf-8",
        _ => return Err(ApiError::not_found("file")),
    };
    let info = firmware_info(&st, &name).ok_or_else(|| ApiError::not_found("firmware"))?;
    let data = tokio::fs::read(st.core.cfg.firmware_dir.join(&name).join(&file))
        .await
        .map_err(|_| ApiError::not_found("firmware"))?;
    let mut r = (StatusCode::OK, data).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    // The SD card file must be named firmware.bin.
    h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&format!("attachment; filename=\"{file}\"")).unwrap());
    if let Some(sha) = info["sha256"].as_str().filter(|_| file == "firmware.bin")
        && let Ok(v) = HeaderValue::from_str(sha)
    {
        h.insert("x-sha256", v);
    }
    Ok(r)
}

async fn job_thumbnail(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<Response> {
    p.require("printers:read")?;
    let job = st.core.db.job(&id)?.ok_or_else(|| ApiError::not_found("job"))?;
    let rel = job.preview_path.ok_or_else(|| ApiError::not_found("preview"))?;
    let data = tokio::fs::read(st.core.data_path(&rel)).await.map_err(|_| ApiError::not_found("preview"))?;
    let ct = if rel.ends_with(".png") { "image/png" } else { "image/jpeg" };
    Ok(([(header::CONTENT_TYPE, ct), (header::CACHE_CONTROL, "private, max-age=86400")], data).into_response())
}

// ---- timelapse ----------------------------------------------------------------------------------

/// 422 unless `printer_id` can take a G-code file that calls TIMELAPSE_FRAME: a Klipper printer whose config
/// defines the macro (an unknown command would stop the print), filmed by a camera.
fn check_timelapse(st: &AppState, printer_id: &str) -> R<()> {
    let cfg = st.core.cfg.printer(printer_id).ok_or_else(|| ApiError::invalid("unknown printer"))?;
    let refuse = |why: String| Err(ApiError::new(422, "unsupported_command", why));
    if cfg.driver != crate::config::Driver::Klipper {
        return refuse(format!("the G-code calls TIMELAPSE_FRAME, a Klipper macro; {} runs Marlin", cfg.name));
    }
    if timelapse::camera_for(&st.cameras, printer_id).is_none() {
        return refuse(format!("the G-code calls TIMELAPSE_FRAME, but no camera films {}", cfg.name));
    }
    let known =
        st.printers.get(printer_id).and_then(|h| h.live.borrow().capabilities.get(timelapse::CAPABILITY).copied());
    if known == Some(false) {
        return refuse(format!(
            "the G-code calls TIMELAPSE_FRAME, but {}'s Klipper config has no such macro",
            cfg.name
        ));
    }
    Ok(())
}

/// 422 unsupported_command when the printer cannot pause at the file's `FILAMENT_SWAP` / `M600`. Marlin printers
/// always can (uckprint pauses there itself); Klipper needs the macros in printer.cfg.
fn check_filament_swap(st: &AppState, printer_id: &str, req: &Requirements, m600: bool) -> R<()> {
    let cfg = st.core.cfg.printer(printer_id).ok_or_else(|| ApiError::invalid("unknown printer"))?;
    let refuse = |why: String| Err(ApiError::new(422, "unsupported_command", why));
    if req.tool != Tool::Fdm {
        return refuse("filament swaps are for FDM jobs only".into());
    }
    if cfg.driver != crate::config::Driver::Klipper {
        return Ok(());
    }
    let caps = st.printers.get(printer_id).map(|h| h.live.borrow().capabilities.clone()).unwrap_or_default();
    for (cap, macro_) in [("filament_swap_macro", "FILAMENT_SWAP"), ("m600_macro", "M600")] {
        if (macro_ == "FILAMENT_SWAP" || m600) && caps.get(cap) == Some(&false) {
            return refuse(format!("the G-code calls {macro_}, but {}'s Klipper config has no such macro", cfg.name));
        }
    }
    Ok(())
}

fn timelapse_job(st: &AppState, id: &str) -> R<Job> {
    let job = st.core.db.job(id)?.ok_or_else(|| ApiError::not_found("job"))?;
    if !timelapse::is_timelapse(&job) {
        return Err(ApiError::not_found("timelapse"));
    }
    Ok(job)
}

fn frame_time(p: &std::path::Path) -> (u64, String) {
    let t = std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let secs = t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    let at = t
        .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default();
    (secs, at)
}

async fn timelapse_frames(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<Json<Value>> {
    p.require("camera:read")?;
    let job = timelapse_job(&st, &id)?;
    let frames: Vec<Value> = timelapse::frames(&st.core.cfg.data_dir, &job.id)
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let n = i + 1;
            json!({"n": n, "at": frame_time(f).1, "url": format!("/api/v1/jobs/{id}/timelapse/frames/{n}")})
        })
        .collect();
    Ok(Json(json!({
        "job_id": job.id,
        "state": job.state,
        "expected": job.metadata.timelapse_frames,
        "frames": frames,
        "tar_url": format!("/api/v1/jobs/{id}/timelapse.tar"),
    })))
}

async fn timelapse_frame(
    State(st): State<AppState>,
    p: Principal,
    Path((id, n)): Path<(String, usize)>,
) -> R<Response> {
    p.require("camera:read")?;
    let job = timelapse_job(&st, &id)?;
    let frames = timelapse::frames(&st.core.cfg.data_dir, &job.id);
    let f = n.checked_sub(1).and_then(|i| frames.get(i)).ok_or_else(|| ApiError::not_found("frame"))?;
    let data = tokio::fs::read(f).await.map_err(|_| ApiError::not_found("frame"))?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, max-age=86400")], data)
        .into_response())
}

/// All frames as an uncompressed tar (`00001.jpg`, `00002.jpg`, ...), streamed one frame at a time.
async fn timelapse_tar(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<Response> {
    p.require("camera:read")?;
    let job = timelapse_job(&st, &id)?;
    let frames = timelapse::frames(&st.core.cfg.data_dir, &job.id);
    let stream = async_stream::stream! {
        for f in frames {
            let Ok(data) = tokio::fs::read(&f).await else { continue };
            let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            yield Ok::<_, Infallible>(timelapse::tar_member(&name, &data, frame_time(&f).0));
        }
        yield Ok(timelapse::tar_end());
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-tar".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{id}-timelapse.tar\"")),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

/// Free the frames once the client has stored its video. Refused while the job runs.
async fn delete_timelapse(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<StatusCode> {
    p.require("jobs:write")?;
    let job = timelapse_job(&st, &id)?;
    if job.state.is_running() {
        return Err(ApiError::new(409, "conflict", "the job is still running"));
    }
    let _ = tokio::fs::remove_dir_all(timelapse::dir(&st.core.cfg.data_dir, &id)).await;
    Ok(StatusCode::NO_CONTENT)
}

// ---- cameras ------------------------------------------------------------------------------------

fn camera(st: &AppState, id: &str) -> R<Arc<Camera>> {
    st.cameras.get(id).cloned().ok_or_else(|| ApiError::not_found("camera"))
}

async fn list_cameras(State(st): State<AppState>, p: Principal) -> R<Json<Value>> {
    p.require("camera:read")?;
    let list: Vec<Value> = st
        .cameras
        .values()
        .map(|c| {
            json!({
                "id": c.cfg.id, "name": c.cfg.name, "printer": c.cfg.printer,
                "available": c.available.load(std::sync::atomic::Ordering::Relaxed),
                "width": c.cfg.width, "height": c.cfg.height, "max_fps": c.cfg.max_fps,
                "rotation": c.cfg.rotation, "flip_h": c.cfg.flip_h, "flip_v": c.cfg.flip_v,
            })
        })
        .collect();
    Ok(Json(json!({ "cameras": list })))
}

async fn camera_snapshot(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> R<Response> {
    p.require("camera:read")?;
    let cam = camera(&st, &id)?;
    let f = cam.snapshot().await.ok_or_else(|| ApiError::new(503, "camera_unavailable", "no frame from the camera"))?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/jpeg".to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
            (header::HeaderName::from_static("x-frame-time"), f.at.to_rfc3339()),
        ],
        f.data,
    )
        .into_response())
}

#[derive(Deserialize)]
struct StreamQuery {
    fps: Option<f64>,
}

async fn camera_stream(
    State(st): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> R<Response> {
    p.require("camera:read")?;
    let cam = camera(&st, &id)?;
    let fps = q.fps.unwrap_or(5.0).clamp(0.2, cam.cfg.max_fps.max(0.2));
    let period = Duration::from_secs_f64(1.0 / fps);
    let first =
        cam.snapshot().await.ok_or_else(|| ApiError::new(503, "camera_unavailable", "no frame from the camera"))?;
    let mut rx = cam.subscribe();
    let stream = async_stream::stream! {
        yield Ok::<_, Infallible>(camera::mjpeg_part(&first));
        let mut next = tokio::time::Instant::now() + period;
        loop {
            tokio::time::sleep_until(next).await;
            next += period;
            cam.touch();
            if rx.changed().await.is_err() { break; }
            let f = rx.borrow_and_update().clone();
            match f {
                Some(f) => yield Ok(camera::mjpeg_part(&f)),
                None => { rx = cam.subscribe(); }
            }
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, "multipart/x-mixed-replace; boundary=frame"),
            (header::CACHE_CONTROL, "no-store"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

// ---- events -------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct EventsQuery {
    printer: Option<String>,
    types: Option<String>,
}

fn split_list(s: Option<String>) -> Vec<String> {
    s.map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default()
}

async fn events(
    State(st): State<AppState>,
    p: Principal,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> R<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>> {
    p.require("printers:read")?;
    let printers = split_list(q.printer);
    let types = split_list(q.types);
    let last: Option<u64> =
        headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse().ok());
    let (replay, mut rx) = st.core.events.subscribe(last);
    let want = move |e: &crate::events::Event| {
        kind_matches(&types, &e.kind)
            && (printers.is_empty() || e.printer.as_ref().is_none_or(|p| printers.iter().any(|x| x == p)))
    };
    let to_sse =
        |e: &crate::events::Event| SseEvent::default().id(e.id.to_string()).event(&e.kind).data(e.data.to_string());
    let bus_last = st.core.events.last_id();
    let stream = async_stream::stream! {
        match replay {
            Replay::Resync => yield Ok(SseEvent::default().id(bus_last.to_string()).event("resync").data("{}")),
            Replay::Events(v) => for e in v.iter().filter(|e| want(e)) { yield Ok(to_sse(e)); },
        }
        loop {
            match rx.recv().await {
                Ok(e) => if want(&e) { yield Ok(to_sse(&e)); },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    yield Ok(SseEvent::default().event("resync").data("{}"));
                }
                Err(_) => break,
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("ping")))
}
