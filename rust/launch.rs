use crate::{
    config::{self, BUILD_ID, Config},
    sse,
};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::OsString,
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    process::{Command, ExitCode},
    time::Duration,
};
use subtle::ConstantTimeEq;

pub fn key(cfg: &mut Config) -> Result<()> {
    if cfg.key.is_empty() {
        let file = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(config::config_dir()?.join("api-key"))
            .context("Set HOPWING_API_KEY or create a private Hopwing api-key file")?;
        use std::{io::Read, os::unix::fs::PermissionsExt};
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= 4096 && meta.permissions().mode() & 0o077 == 0,
            "Expected a private key file"
        );
        file.take(4096).read_to_string(&mut cfg.key)?;
        cfg.key.truncate(cfg.key.trim_end().len());
    }
    cfg.validate_server()
}

pub async fn run(client: &str, args: Vec<OsString>, mut cfg: Config) -> Result<ExitCode> {
    key(&mut cfg)?;
    let base = format!("http://127.0.0.1:{}", cfg.port);
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let expected = cfg.proof(format!("{}:{nonce}", cfg.port).as_bytes());
    let probe = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()?;
    let response = probe
        .get(format!("{base}/health?challenge={nonce}"))
        .send()
        .await
        .context("Start `hopwing serve` on the configured port before launching a client")?;
    let v: serde_json::Value = serde_json::from_slice(&sse::read(response, 8192).await?)?;
    ensure!(
        v["status"] == "ok"
            && v["port"] == cfg.port
            && v["build_id"] == BUILD_ID
            && v["config_id"] == cfg.id()?
            && v["proof"]
                .as_str()
                .is_some_and(|p| bool::from(expected.as_bytes().ct_eq(p.as_bytes()))),
        "Hopwing listener ownership or configuration mismatch"
    );
    let mut cmd = Command::new(client);
    for var in ["NO_PROXY", "no_proxy"] {
        cmd.env(
            var,
            format!(
                "127.0.0.1,localhost,::1,{}",
                env::var(var).unwrap_or_default()
            ),
        );
    }
    cmd.env_remove("HOPWING_API_KEY");
    match client {
        "claude" => {
            cmd.env("ANTHROPIC_BASE_URL", &base)
                .env("ANTHROPIC_API_KEY", &cfg.key)
                .env("ANTHROPIC_AUTH_TOKEN", &cfg.key);
            for name in ["opus", "sonnet", "haiku"] {
                cmd.env(
                    format!("ANTHROPIC_DEFAULT_{}_MODEL", name.to_uppercase()),
                    name,
                );
            }
            for suffix in ["", "_NAME", "_DESCRIPTION"] {
                cmd.env_remove(format!("ANTHROPIC_CUSTOM_MODEL_OPTION{suffix}"));
            }
        }
        "codex" => {
            cmd.env("OPENAI_BASE_URL", format!("{base}/v1"))
                .env("OPENAI_API_KEY", &cfg.key);
            for field in [
                "model_provider=\"hopwing-cli\"",
                "model_providers.hopwing-cli.name=\"Hopwing\"",
                &format!("model_providers.hopwing-cli.base_url=\"{base}/v1\""),
                "model_providers.hopwing-cli.wire_api=\"responses\"",
                "model_providers.hopwing-cli.supports_websockets=false",
                "model_providers.hopwing-cli.env_key=\"OPENAI_API_KEY\"",
                "model_providers.hopwing-cli.requires_openai_auth=false",
            ] {
                cmd.args(["-c", field]);
            }
        }
        "copilot" => {
            cmd.env("COPILOT_PROVIDER_BASE_URL", format!("{base}/v1"))
                .env("COPILOT_PROVIDER_API_KEY", &cfg.key)
                .env(
                    "COPILOT_MODEL",
                    env::var("COPILOT_MODEL").unwrap_or_else(|_| "gpt-5.6-sol".into()),
                );
        }
        _ => anyhow::bail!("Unknown client"),
    }
    Err(cmd.args(args).exec())
        .with_context(|| format!("Could not start {client}; install the client first"))
}
