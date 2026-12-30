//! uckprint: printer host (OctoPrint replacement) with a job queue and API for uckslice.
pub mod api;
pub mod camera;
pub mod cnc;
pub mod config;
pub mod core;
pub mod db;
pub mod events;
pub mod gcode;
pub mod klipper;
pub mod klipper_sim;
pub mod marlin;
pub mod model;
pub mod printer;
pub mod queue;
pub mod sim;
pub mod timelapse;

use std::{collections::BTreeMap, sync::Arc};

/// Release version: set by CI from the commit history (UCKPRINT_VERSION at build time, see scripts/next-version.sh),
/// otherwise Cargo.toml's version with a -dev suffix.
pub const VERSION: &str = match option_env!("UCKPRINT_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => concat!(env!("CARGO_PKG_VERSION"), "-dev"),
};

/// Current time, RFC 3339 UTC with milliseconds (sortable as text).
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub const SCOPES: &[&str] =
    &["printers:read", "camera:read", "jobs:write", "printers:operate", "printers:control", "printers:gcode", "admin"];

/// Open the database, prepare the data directory and start printers and cameras.
pub fn start(cfg: config::Config) -> anyhow::Result<api::AppState> {
    for d in ["files", "previews", "tmp", "timelapse"] {
        std::fs::create_dir_all(cfg.data_dir.join(d))?;
    }
    // stale partial uploads
    if let Ok(rd) = std::fs::read_dir(cfg.data_dir.join("tmp")) {
        for e in rd.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let db = db::Db::open(&cfg.data_dir.join("uckprint.db"))?;
    start_with_db(cfg, db)
}

pub fn start_with_db(cfg: config::Config, db: db::Db) -> anyhow::Result<api::AppState> {
    let core = Arc::new(core::Core::new(cfg, db));
    core.fail_interrupted()?;
    let printers: BTreeMap<_, _> =
        core.cfg.printers.iter().map(|p| (p.id.clone(), spawn_printer(core.clone(), p.clone()))).collect();
    let cameras: BTreeMap<_, _> =
        core.cfg.cameras.iter().map(|c| (c.id.clone(), camera::Camera::new(c.clone()))).collect();
    let cameras = Arc::new(cameras);
    timelapse::spawn(core.clone(), cameras.clone());
    Ok(api::AppState { core, printers: Arc::new(printers), cameras })
}

/// Create a token; returns the secret (shown once).
pub fn create_token(db: &db::Db, name: &str, scopes: &[String]) -> anyhow::Result<String> {
    use rand::RngExt;
    for s in scopes {
        anyhow::ensure!(SCOPES.contains(&s.as_str()), "unknown scope {s:?}; known: {}", SCOPES.join(", "));
    }
    let bytes: [u8; 32] = rand::rng().random();
    let secret = format!("upk_{}", hex::encode(bytes));
    db.token_create(name, &api::hash_token(&secret), scopes)?;
    Ok(secret)
}

fn spawn_printer(core: Arc<core::Core>, cfg: config::PrinterConfig) -> printer::PrinterHandle {
    match cfg.driver {
        config::Driver::Marlin => printer::spawn(core, cfg),
        config::Driver::Klipper => klipper::spawn(core, cfg),
    }
}
