use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version = uckprint::VERSION, about = "uckprint: 3D printer host with a job queue and API")]
struct Cli {
    /// Configuration file.
    #[arg(long, short, env = "UCKPRINT_CONFIG", default_value = "/etc/uckprint/config.toml", global = true)]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (default).
    Serve,
    /// Manage API tokens.
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// Hand printers to another host (OctoPrint) and back, without restarting the server.
    Printer {
        #[command(subcommand)]
        cmd: PrinterCmd,
    },
    /// Check the configuration file and exit.
    CheckConfig,
    /// Exit 0 if the local server answers /healthz (container healthcheck).
    Health {
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: String,
    },
}

#[derive(Subcommand)]
enum PrinterCmd {
    /// Close the serial port and leave it closed (persists across restarts). Refused while printing.
    Release { id: String },
    /// Take the printer back: the server reconnects within a few seconds.
    Claim { id: String },
    /// Show who owns each printer's port.
    Status,
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Create a token and print it once.
    Create {
        #[arg(long)]
        name: String,
        /// Scopes, comma- or space-separated.
        #[arg(long, default_value = "printers:read")]
        scope: String,
    },
    List,
    Revoke {
        name: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "uckprint=info,tower_http=info".into()),
        )
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();
    let cli = Cli::parse();
    if let Some(Command::Health { addr }) = &cli.cmd {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let check = async {
            let mut s = tokio::net::TcpStream::connect(addr).await?;
            s.write_all(b"GET /healthz HTTP/1.0\r\n\r\n").await?;
            let mut buf = String::new();
            s.read_to_string(&mut buf).await?;
            anyhow::ensure!(buf.starts_with("HTTP/1.0 200") || buf.starts_with("HTTP/1.1 200"), "unhealthy");
            Ok::<_, anyhow::Error>(())
        };
        return tokio::time::timeout(std::time::Duration::from_secs(3), check).await?;
    }
    let cfg = uckprint::config::Config::load(&cli.config)?;
    match cli.cmd.unwrap_or(Command::Serve) {
        Command::Health { .. } => unreachable!(),
        Command::CheckConfig => {
            println!("ok: {} printer(s), {} camera(s)", cfg.printers.len(), cfg.cameras.len());
        }
        Command::Printer { cmd } => {
            let db = uckprint::db::Db::open(&cfg.data_dir.join("uckprint.db"))?;
            let core = uckprint::core::Core::new(cfg.clone(), db);
            let check = |id: &str| -> anyhow::Result<()> {
                anyhow::ensure!(cfg.printer(id).is_some(), "unknown or disabled printer {id:?}");
                Ok(())
            };
            match cmd {
                PrinterCmd::Release { id } => {
                    check(&id)?;
                    core.set_released(&id, true, "cli")?;
                    eprintln!("{id} released; the server closes the port within a second or two");
                }
                PrinterCmd::Claim { id } => {
                    check(&id)?;
                    core.set_released(&id, false, "cli")?;
                    eprintln!("{id} claimed; the server reconnects within a few seconds");
                }
                PrinterCmd::Status => {
                    for p in &cfg.printers {
                        let owner =
                            if core.is_released(&p.id) { "released (OctoPrint may use it)" } else { "uckprint" };
                        println!("{}\t{}\t{owner}", p.id, p.endpoint());
                    }
                }
            }
        }
        Command::Token { cmd } => {
            std::fs::create_dir_all(&cfg.data_dir)?;
            let db = uckprint::db::Db::open(&cfg.data_dir.join("uckprint.db"))?;
            match cmd {
                TokenCmd::Create { name, scope } => {
                    let scopes: Vec<String> =
                        scope.split([',', ' ']).filter(|s| !s.is_empty()).map(String::from).collect();
                    let secret = uckprint::create_token(&db, &name, &scopes)?;
                    eprintln!("token {name:?} created with scopes: {}", scopes.join(" "));
                    eprintln!("store it now; it is not shown again:");
                    println!("{secret}");
                }
                TokenCmd::List => {
                    for t in db.token_list()? {
                        println!(
                            "{}\t{}\tcreated {}\tlast used {}",
                            t.name,
                            t.scopes,
                            t.created_at,
                            t.last_used_at.unwrap_or_else(|| "never".into())
                        );
                    }
                }
                TokenCmd::Revoke { name } => {
                    anyhow::ensure!(db.token_revoke(&name)?, "no token named {name:?}");
                    eprintln!("revoked {name:?}");
                }
            }
        }
        Command::Serve => {
            let listen = cfg.listen.clone();
            let st = uckprint::start(cfg)?;
            let app = uckprint::api::router(st);
            let l = tokio::net::TcpListener::bind(&listen).await.with_context(|| format!("binding {listen}"))?;
            tracing::info!("uckprint {} listening on {listen}", uckprint::VERSION);
            axum::serve(l, app)
                .with_graceful_shutdown(async {
                    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
                    tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
                })
                .await?;
        }
    }
    Ok(())
}
