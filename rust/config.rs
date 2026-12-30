use anyhow::{Context, Result, bail, ensure};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use std::{
    env,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    time::Duration,
};

pub const BUILD_ID: &str = env!("HOPWING_BUILD_ID");

#[derive(Clone, Serialize)]
pub struct Config {
    #[serde(skip)]
    pub key: String,
    pub host: IpAddr,
    pub port: u16,
    pub fallback: bool,
    pub max_body: usize,
    pub max_pixels: u64,
    pub images: bool,
    pub concurrency: usize,
    pub editor: String,
    pub integration: Option<String>,
    pub api_base: String,
    pub token_dir: PathBuf,
    pub usage_file: PathBuf,
    pub skew: u64,
    pub device_flow: bool,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
}

fn flag(key: &str, default: bool) -> Result<bool> {
    match env::var(key) {
        Err(env::VarError::NotPresent) => Ok(default),
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Ok(true),
            "false" | "no" | "off" | "0" => Ok(false),
            _ => bail!("{key} must be a boolean"),
        },
        Err(_) => bail!("Invalid {key}"),
    }
}

fn number<T: std::str::FromStr>(key: &str, default: T) -> Result<T> {
    match env::var(key) {
        Err(env::VarError::NotPresent) => Ok(default),
        Ok(v) => v
            .trim()
            .parse()
            .ok()
            .with_context(|| format!("Invalid {key}")),
        Err(_) => bail!("Invalid {key}"),
    }
}

fn timeout(key: &str, default: f64) -> Result<Duration> {
    let seconds = number(key, default)?;
    ensure!(seconds >= 0.1, "{key} must be at least 0.1");
    Ok(Duration::try_from_secs_f64(seconds)?)
}

pub fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        env::var_os("HOME")
            .filter(|p| !p.is_empty())
            .context("HOME must be set")?,
    ))
}

pub fn config_dir() -> Result<PathBuf> {
    Ok(env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or(home()?.join(".config"))
        .join("hopwing"))
}

fn path(key: &str, default: PathBuf) -> Result<PathBuf> {
    let Some(v) = env::var_os(key).filter(|v| !v.is_empty()) else {
        return Ok(default);
    };
    let p = PathBuf::from(v);
    Ok(match p.strip_prefix("~") {
        Ok(suffix) => home()?.join(suffix),
        Err(_) => p,
    })
}

impl Config {
    pub fn load() -> Result<Self> {
        let api_base = env::var("GITHUB_COPILOT_API_BASE")
            .unwrap_or_else(|_| "https://api.githubcopilot.com".into());
        crate::auth::validate_base(&api_base)?;
        let cfg = Self {
            key: env::var("HOPWING_API_KEY").unwrap_or_default(),
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: number("HOPWING_PORT", 4141)?,
            fallback: flag("HOPWING_PORT_FALLBACK", false)?,
            max_body: number("HOPWING_MAX_BODY_BYTES", 32 * 1024 * 1024)?,
            max_pixels: number("HOPWING_MAX_IMAGE_PIXELS", 40_000_000)?,
            images: flag("HOPWING_PROCESS_IMAGES", true)?,
            concurrency: number("HOPWING_MAX_CONCURRENCY", 0)?,
            editor: env::var("HOPWING_EDITOR_VERSION").unwrap_or_else(|_| "vscode/1.103.1".into()),
            integration: env::var("COPILOT_RESPONSES_INTEGRATION_ID")
                .ok()
                .filter(|s| !s.is_empty()),
            api_base,
            token_dir: path(
                "GITHUB_COPILOT_TOKEN_DIR",
                config_dir()?.join("github_copilot"),
            )?,
            usage_file: path(
                "HOPWING_TOKEN_STATE_FILE",
                home()?.join(".claude/token_usage.json"),
            )?,
            skew: number("HOPWING_SESSION_REFRESH_SKEW", 300)?,
            device_flow: flag("HOPWING_DEVICE_FLOW", true)?,
            connect_timeout: timeout("HOPWING_CONNECT_TIMEOUT", 30.)?,
            read_timeout: timeout("HOPWING_REQUEST_TIMEOUT", 600.)?,
        };
        ensure!(cfg.port != 0, "HOPWING_PORT must be between 1 and 65535");
        ensure!(
            cfg.max_pixels > 0,
            "HOPWING_MAX_IMAGE_PIXELS must be positive"
        );
        ensure!(
            cfg.concurrency <= tokio::sync::Semaphore::MAX_PERMITS,
            "HOPWING_MAX_CONCURRENCY too large"
        );
        Ok(cfg)
    }
    pub fn validate_server(&self) -> Result<()> {
        ensure!(
            matches!(
                self.host,
                IpAddr::V4(Ipv4Addr::LOCALHOST) | IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
            ),
            "Only loopback hosts are supported"
        );
        ensure!(self.port != 0, "Port must be between 1 and 65535");
        ensure!(
            self.key.len() >= 32
                && self
                    .key
                    .bytes()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    >= 5
                && self.key.bytes().all(|b| b.is_ascii_graphic()),
            "Set HOPWING_API_KEY to a strong local key (at least 32 characters)"
        );
        Ok(())
    }
    pub fn proof(&self, message: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.key.as_bytes())
            .expect("HMAC accepts any key length");
        mac.update(message);
        format!("{:x}", mac.finalize().into_bytes())
    }
    pub fn id(&self) -> Result<String> {
        Ok(self.proof(&serde_json::to_vec(self)?)[..16].to_owned())
    }
    pub fn client(&self) -> Result<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(self.connect_timeout)
            .read_timeout(self.read_timeout)
            .pool_max_idle_per_host(16)
            .build()?)
    }
    pub fn auth(&self, client: reqwest::Client) -> crate::auth::Auth {
        crate::auth::Auth::new(
            client,
            self.token_dir.clone(),
            self.api_base.clone(),
            self.editor.clone(),
            self.skew,
            self.device_flow,
        )
    }
}
