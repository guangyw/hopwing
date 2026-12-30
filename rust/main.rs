#![forbid(unsafe_code)]

mod auth;
mod bridge;
mod config;
mod launch;
mod media;
mod models;
mod policy;
mod server;
mod sse;
mod usage;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use config::{BUILD_ID, Config};
use std::{
    net::{IpAddr, Ipv4Addr},
    process::ExitCode,
};

#[derive(Parser)]
#[command(version, about = "Loopback GitHub Copilot proxy (defaults to serve)")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the loopback HTTP service.
    Serve {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Explicit login; --quick never initiates a device prompt.
    Login {
        #[arg(long)]
        quick: bool,
    },
    /// Print this binary's source identifier.
    BuildId,
    /// Print the keyed configuration identifier.
    ConfigId,
    /// Compare model IDs with the current Copilot catalog.
    Models {
        /// Print missing models as a JSON array for rust/models.json.
        #[arg(long)]
        scaffold: bool,
    },
    ClaudeModelOption,
    /// Run a local client using an already running Hopwing listener.
    Run {
        #[arg(value_parser=["claude","codex","copilot"])]
        client: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
    match run().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hopwing: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<ExitCode> {
    let mut args = std::env::args_os();
    let exe = args.next().unwrap_or_default();
    if let Some(client) = std::path::Path::new(&exe)
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("hopwing-"))
        && matches!(client, "claude" | "codex" | "copilot")
    {
        return launch::run(client, args.collect(), Config::load()?).await;
    }
    let cmd = Cli::parse().command.unwrap_or(Command::Serve {
        host: "127.0.0.1".into(),
        port: None,
    });
    match cmd {
        Command::BuildId => println!("{BUILD_ID}"),
        Command::ConfigId => {
            let mut cfg = Config::load()?;
            if cfg.key.is_empty() && config::config_dir()?.join("api-key").try_exists()? {
                launch::key(&mut cfg)?;
            }
            println!("{}", cfg.id()?);
        }
        Command::ClaudeModelOption => println!(
            "{}",
            models::MODELS
                .iter()
                .map(|m| m.alias.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
        Command::Serve { host, port } => {
            let mut cfg = Config::load()?;
            cfg.host = if host.eq_ignore_ascii_case("localhost") {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                host.parse().context("Expected a loopback address")?
            };
            if let Some(port) = port {
                cfg.port = port;
            }
            launch::key(&mut cfg)?;
            server::serve(cfg).await?;
        }
        Command::Login { quick } => {
            let cfg = Config::load()?;
            let auth = cfg.auth(cfg.client()?);
            match auth.session(!quick).await {
                Ok(s) => println!("GitHub Copilot login succeeded for {}", s.api_base),
                Err(e) if quick && e.is::<auth::ReauthRequired>() => return Ok(ExitCode::from(2)),
                Err(e) => return Err(e),
            }
        }
        Command::Models { scaffold } => {
            let cfg = Config::load()?;
            let client = cfg.client()?;
            let auth = cfg.auth(client.clone());
            let session = auth.session(false).await?;
            let req = client.get(format!("{}/models", session.api_base.trim_end_matches('/')));
            let response = server::upstream_headers(
                req,
                &cfg,
                &session,
                bridge::Wire::Chat,
                ("user", uuid::Uuid::nil()),
                false,
                &axum::http::HeaderMap::new(),
            )
            .send()
            .await
            .context("Could not query upstream catalog")?;
            if matches!(response.status().as_u16(), 401 | 403) {
                auth.invalidate(&session.token).await?;
            }
            if !response.status().is_success() {
                bail!("Upstream catalog returned HTTP {}", response.status())
            }
            models::report(
                &serde_json::from_slice(&sse::read(response, 8 * 1024 * 1024).await?)?,
                scaffold,
            )?;
        }
        Command::Run { client, args } => return launch::run(&client, args, Config::load()?).await,
    }
    Ok(ExitCode::SUCCESS)
}
