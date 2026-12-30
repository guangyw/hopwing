//! GitHub device login and the shared, Python-compatible Copilot credential cache.

use std::fs::{self, File, Permissions, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue, USER_AGENT};
use reqwest::{Client, RequestBuilder, Response, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep, timeout};

const DEFAULT_BASE: &str = "https://api.githubcopilot.com";
const TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";
const DEVICE_URL: &str = "https://github.com/login/device/code";
const OAUTH_URL: &str = "https://github.com/login/oauth/access_token";
const CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const LOCK_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_CREDENTIAL_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("Copilot authentication expired; run `hopwing login`")]
pub struct ReauthRequired;

#[derive(Debug, thiserror::Error)]
#[error(
    "GitHub Copilot rejected the GitHub credential (HTTP {0}); verify this account has an active Copilot seat"
)]
struct Rejected(u16);

pub fn validate_base(value: &str) -> Result<()> {
    let valid = Url::parse(value).is_ok_and(|url| {
        value.split_once("://").is_some_and(|(scheme, rest)| {
            scheme.eq_ignore_ascii_case("https") && !rest.starts_with('/')
        }) && url.username().is_empty()
            && url.password().is_none()
            && url.host_str().is_some_and(|host| {
                host == "githubcopilot.com" || host.ends_with(".githubcopilot.com")
            })
            && url.query().is_none()
            && url.fragment().is_none()
            && !value.contains(['\\', '@'])
            && !value.chars().any(|c| c.is_whitespace() || c.is_control())
    });
    ensure!(
        valid,
        "Copilot API base must use HTTPS on githubcopilot.com"
    );
    Ok(())
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn expiry(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|seconds| seconds.is_finite())
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic())
}

#[derive(Clone)]
pub struct Session {
    pub token: String,
    pub api_base: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

struct Cached {
    session: Session,
    expires_at: f64,
    obtained_at: f64,
}

#[derive(Default)]
struct State {
    current: Option<Cached>,
    rejected: Option<String>,
}

pub struct Auth {
    client: Client,
    token_dir: PathBuf,
    api_base: String,
    editor_version: String,
    skew: u64,
    device_flow: bool,
    state: Mutex<State>,
    #[cfg(test)]
    mock: Option<Box<dyn Fn(reqwest::Request) -> Response + Send + Sync>>,
}

impl Auth {
    pub fn new(
        client: Client,
        token_dir: PathBuf,
        api_base: String,
        editor_version: String,
        skew: u64,
        device_flow: bool,
    ) -> Self {
        Self {
            client,
            token_dir,
            api_base,
            editor_version,
            skew,
            device_flow,
            state: Mutex::default(),
            #[cfg(test)]
            mock: None,
        }
    }

    pub async fn session(&self, interactive: bool) -> Result<Session> {
        let mut state = self.state.lock().await;
        if let Some(session) = self.fresh(&mut state)? {
            return Ok(session);
        }
        if let Some((bytes, _)) = read_private(&self.token_dir.join("access-token"))?
            && let Ok(access) = std::str::from_utf8(&bytes)
            && valid_token(access.trim())
        {
            match self.exchange(&mut state, access.trim()).await {
                Err(err) if err.is::<Rejected>() => {}
                result => return result,
            }
        }
        match self.refresh(&mut state).await {
            Err(err) if err.is::<ReauthRequired>() && interactive && self.device_flow => {
                let grant = self.device_login().await?;
                let _lock = lock(&self.token_dir.join(".refresh.lock"), LOCK_TIMEOUT).await?;
                self.persist_grant(&grant)?;
                self.exchange(&mut state, &grant.access_token).await
            }
            result => result,
        }
    }

    pub async fn invalidate(&self, token: &str) -> Result<()> {
        let mut state = self.state.lock().await;
        let Some(current) = &state.current else {
            return Ok(());
        };
        // A newly issued session may just lack permission to use a specific model.
        if current.session.token != token || (0.0..60.0).contains(&(now() - current.obtained_at)) {
            return Ok(());
        }
        state.current = None;
        state.rejected = Some(token.to_owned());
        let _lock = lock(&self.token_dir.join(".session.lock"), LOCK_TIMEOUT).await?;
        let path = self.token_dir.join("api-key.json");
        if let Some((bytes, _)) = read_private(&path)?
            && let Ok(payload) = serde_json::from_slice::<Value>(&bytes)
            && payload["token"].as_str() == Some(token)
        {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    fn parse_session(&self, payload: &Value, obtained_at: f64) -> Option<Cached> {
        let token = payload["token"].as_str().filter(|s| valid_token(s))?;
        let base = [
            payload["endpoints"]["api"].as_str(),
            Some(self.api_base.as_str()),
        ]
        .into_iter()
        .flatten()
        .find(|value| validate_base(value).is_ok())
        .unwrap_or(DEFAULT_BASE);
        Some(Cached {
            session: Session {
                token: token.to_owned(),
                api_base: base.trim_end_matches('/').to_owned(),
            },
            expires_at: expiry(&payload["expires_at"])?,
            obtained_at,
        })
    }

    fn fresh(&self, state: &mut State) -> Result<Option<Session>> {
        let cutoff = now() + self.skew as f64;
        if let Some(current) = &state.current
            && current.expires_at > cutoff
        {
            return Ok(Some(current.session.clone()));
        }
        private_dir(&self.token_dir)?;
        if let Some((bytes, modified)) = read_private(&self.token_dir.join("api-key.json"))?
            && let Ok(payload) = serde_json::from_slice(&bytes)
            && let Some(cached) = self.parse_session(&payload, modified)
            && cached.expires_at > cutoff
            && state.rejected.as_ref() != Some(&cached.session.token)
        {
            let session = cached.session.clone();
            state.current = Some(cached);
            return Ok(Some(session));
        }
        Ok(None)
    }

    async fn exchange(&self, state: &mut State, access: &str) -> Result<Session> {
        let mut header = HeaderValue::from_str(&format!("token {access}"))
            .map_err(|_| anyhow!("invalid GitHub credential"))?;
        header.set_sensitive(true);
        let response = self
            .send(
                self.client
                    .get(TOKEN_URL)
                    .header(AUTHORIZATION, header)
                    .header(USER_AGENT, "GitHubCopilotChat/0.35.0")
                    .header("editor-version", &self.editor_version)
                    .header("editor-plugin-version", "copilot-chat/0.35.0")
                    .header("copilot-integration-id", "vscode-chat"),
            )
            .await?;
        match response.status().as_u16() {
            200 => {}
            code @ (401 | 403 | 404) => return Err(Rejected(code).into()),
            code => bail!("GitHub token service returned HTTP {code}"),
        }
        let payload = body(response).await?;
        let cached = self
            .parse_session(&payload, now())
            .filter(|session| session.expires_at > now())
            .context("GitHub returned an invalid Copilot session")?;
        let _lock = lock(&self.token_dir.join(".session.lock"), LOCK_TIMEOUT).await?;
        write_private(&self.token_dir.join("api-key.json"), &payload.to_string())?;
        let session = cached.session.clone();
        state.current = Some(cached);
        state.rejected = None;
        Ok(session)
    }

    async fn refresh(&self, state: &mut State) -> Result<Session> {
        let _lock = lock(&self.token_dir.join(".refresh.lock"), LOCK_TIMEOUT).await?;
        if let Some(session) = self.fresh(state)? {
            return Ok(session);
        }
        let (bytes, _) = read_private(&self.token_dir.join("oauth.json"))?.ok_or(ReauthRequired)?;
        let oauth: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let refresh = oauth["refresh_token"]
            .as_str()
            .filter(|s| valid_token(s) && oauth["access_token"].as_str().is_some_and(valid_token))
            .filter(|_| {
                ["expires_at", "refresh_token_expires_at"]
                    .iter()
                    .all(|k| oauth[*k].is_null() || expiry(&oauth[*k]).is_some())
            })
            .ok_or(ReauthRequired)
            .context("cached OAuth credential is invalid; run `hopwing login`")?;
        let response = self
            .send(self.client.post(OAUTH_URL).form(&[
                ("client_id", CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
            ]))
            .await?;
        let status = response.status().as_u16();
        ensure!(
            matches!(status, 200 | 400 | 401),
            "GitHub OAuth service returned HTTP {status}"
        );
        let payload = body(response).await?;
        if matches!(
            payload["error"].as_str(),
            Some("bad_refresh_token" | "invalid_grant")
        ) {
            return Err(ReauthRequired.into());
        }
        ensure!(
            status == 200 && payload["error"].is_null(),
            "GitHub OAuth refresh failed"
        );
        let grant = Grant::parse(payload)?;
        ensure!(
            grant.refresh_token.is_some(),
            "GitHub did not rotate the refresh credential"
        );
        // Refresh tokens are single-use: save the replacement before the fallible exchange.
        self.persist_grant(&grant)?;
        self.exchange(state, &grant.access_token).await
    }

    fn persist_grant(&self, grant: &Grant) -> Result<()> {
        let issued = now();
        let mut oauth = json!({
            "access_token": grant.access_token,
            "token_type": grant.token_type.as_deref().unwrap_or("bearer"),
            "scope": grant.scope,
        });
        if let Some(refresh) = &grant.refresh_token {
            oauth["refresh_token"] = json!(refresh);
        }
        if let Some(ttl) = grant.expires_in {
            oauth["expires_at"] = json!(issued + ttl as f64);
        }
        if let Some(ttl) = grant.refresh_token_expires_in {
            oauth["refresh_token_expires_at"] = json!(issued + ttl as f64);
        }
        write_private(&self.token_dir.join("oauth.json"), &oauth.to_string())?;
        write_private(&self.token_dir.join("access-token"), &grant.access_token)
    }

    async fn device_login(&self) -> Result<Grant> {
        let response = self
            .send(
                self.client
                    .post(DEVICE_URL)
                    .form(&[("client_id", CLIENT_ID), ("scope", "read:user")]),
            )
            .await?;
        ensure!(
            response.status() == 200,
            "GitHub device-code request failed"
        );
        let device: Device = serde_json::from_value(body(response).await?)
            .map_err(|_| anyhow!("GitHub returned an invalid device-code response"))?;
        ensure!(
            device.verification_uri.trim_end_matches('/') == "https://github.com/login/device"
                && valid_token(&device.device_code)
                && (1..=32).contains(&device.user_code.len())
                && device
                    .user_code
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                && (1..=86400).contains(&device.expires_in),
            "GitHub returned an invalid device-code response"
        );
        eprintln!(
            "Open https://github.com/login/device and enter code {}",
            device.user_code
        );
        timeout(Duration::from_secs(device.expires_in), self.poll(&device))
            .await
            .context("GitHub device code expired")?
    }

    async fn poll(&self, device: &Device) -> Result<Grant> {
        let mut interval = device.interval.unwrap_or(5).clamp(1, device.expires_in);
        loop {
            sleep(Duration::from_secs(interval)).await;
            let request = self
                .client
                .post(OAUTH_URL)
                .header(ACCEPT, "application/json")
                .form(&[
                    ("client_id", CLIENT_ID),
                    ("device_code", &device.device_code),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ])
                .build()
                .map_err(|_| anyhow!("invalid device login request"))?;
            let Ok(response) = self.execute(request).await else {
                continue;
            };
            let status = response.status().as_u16();
            if status == 429 || status >= 500 {
                continue;
            }
            ensure!(
                matches!(status, 200 | 400),
                "GitHub device login failed (HTTP {status})"
            );
            let payload = body(response).await?;
            match payload["error"].as_str() {
                Some("authorization_pending") => continue,
                Some("slow_down") => interval += 5,
                Some("expired_token") => bail!("GitHub device code expired"),
                Some("access_denied") => bail!("GitHub device login denied"),
                None if status == 200 && payload["error"].is_null() => {
                    return Grant::parse(payload);
                }
                _ => bail!("GitHub device login failed"),
            }
        }
    }

    async fn execute(&self, request: reqwest::Request) -> reqwest::Result<Response> {
        #[cfg(test)]
        if let Some(mock) = &self.mock {
            return Ok(mock(request));
        }
        self.client.execute(request).await
    }

    async fn send(&self, builder: RequestBuilder) -> Result<Response> {
        let request = builder
            .header(ACCEPT, "application/json")
            .build()
            .map_err(|_| anyhow!("invalid GitHub request"))?;
        for attempt in 0..3 {
            let copy = request.try_clone().context("cannot retry GitHub request")?;
            match self.execute(copy).await {
                Ok(response)
                    if attempt < 2
                        && (response.status() == 429 || response.status().is_server_error()) => {}
                Ok(response) => return Ok(response),
                Err(_) if attempt == 2 => bail!("could not reach GitHub authentication service"),
                Err(_) => {}
            }
            sleep(Duration::from_millis(250 << attempt)).await;
        }
        unreachable!()
    }
}

async fn body(mut response: Response) -> Result<Value> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("could not read GitHub response"))?
    {
        ensure!(
            bytes.len() + chunk.len() <= MAX_CREDENTIAL_BYTES,
            "oversized GitHub authentication response"
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid GitHub authentication response"))
}

#[derive(Deserialize)]
struct Device {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct Grant {
    access_token: String,
    refresh_token: Option<String>,
    token_type: Option<String>,
    #[serde(default)]
    scope: String,
    expires_in: Option<u64>,
    refresh_token_expires_in: Option<u64>,
}

impl Grant {
    fn parse(payload: Value) -> Result<Self> {
        serde_json::from_value::<Self>(payload)
            .ok()
            .filter(|grant| {
                valid_token(&grant.access_token)
                    && grant.refresh_token.as_deref().is_none_or(valid_token)
            })
            .context("GitHub returned an invalid OAuth credential")
    }
}

fn private_dir(path: &Path) -> Result<()> {
    let path = path.components().as_path();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    if dir.metadata()?.mode() & 0o777 != 0o700 {
        dir.set_permissions(Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn private_file(path: &Path, create: bool) -> std::io::Result<File> {
    let file = File::options()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(std::io::Error::other(
            "refusing non-private credential file",
        ));
    }
    if meta.mode() & 0o777 != 0o600 {
        file.set_permissions(Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn read_private(path: &Path) -> Result<Option<(Vec<u8>, f64)>> {
    let file = match private_file(path, false) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let modified = file
        .metadata()?
        .modified()?
        .duration_since(UNIX_EPOCH)?
        .as_secs_f64();
    let mut bytes = Vec::new();
    file.take(MAX_CREDENTIAL_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_CREDENTIAL_BYTES,
        "oversized credential file"
    );
    Ok(Some((bytes, modified)))
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    let parent = path.parent().context("invalid credential path")?;
    private_dir(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.as_file()
        .set_permissions(Permissions::from_mode(0o600))?;
    writeln!(file, "{text}")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

// A dropped File releases flock, including when a waiting or refreshing task is cancelled.
async fn lock(path: &Path, limit: Duration) -> Result<File> {
    private_dir(path.parent().context("invalid credential lock path")?)?;
    let file = private_file(path, true)?;
    let deadline = Instant::now() + limit;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(err)) => return Err(err.into()),
            Err(TryLockError::WouldBlock) => {
                ensure!(
                    Instant::now() < deadline,
                    "timed out waiting for the credential refresh lock"
                );
                sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn offline() -> (tempfile::TempDir, Auth) {
        let dir = tempfile::tempdir_in(".").unwrap();
        let client = Client::builder()
            .no_proxy()
            .tls_built_in_root_certs(false)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mut auth = Auth::new(
            client,
            dir.path().to_owned(),
            DEFAULT_BASE.into(),
            "test-editor/1".into(),
            300,
            true,
        );
        auth.mock = Some(Box::new(|_| panic!("unexpected GitHub request")));
        (dir, auth)
    }

    fn reply(status: u16, value: Value) -> Response {
        axum::http::Response::builder()
            .status(status)
            .body(value.to_string())
            .unwrap()
            .into()
    }

    fn form(request: &reqwest::Request) -> &str {
        std::str::from_utf8(request.body().unwrap().as_bytes().unwrap()).unwrap()
    }

    fn session(token: &str) -> Value {
        json!({
            "token": token,
            "expires_at": (now() + 3600.0).to_string(),
            "endpoints": {"api": "https://api.enterprise.githubcopilot.com/"},
        })
    }

    #[test]
    fn session_endpoints_are_limited_to_copilot_https() {
        let (_dir, mut auth) = offline();
        auth.api_base = "https://tenant.githubcopilot.com/".into();
        let mut payload = session("test");
        for bad in [
            "https://githubcopilot.com.evil.example",
            "https://notgithubcopilot.com",
            "http://githubcopilot.com",
            "https:githubcopilot.com",
            "https://user@api.githubcopilot.com",
            "https://evil.example\\@api.githubcopilot.com",
        ] {
            assert!(validate_base(bad).is_err());
            payload["endpoints"]["api"] = json!(bad);
            assert_eq!(
                auth.parse_session(&payload, now())
                    .unwrap()
                    .session
                    .api_base,
                "https://tenant.githubcopilot.com"
            );
        }
        auth.api_base = "https://evil.example".into();
        assert_eq!(
            auth.parse_session(&payload, now())
                .unwrap()
                .session
                .api_base,
            DEFAULT_BASE
        );
    }

    #[tokio::test]
    async fn cached_session_respects_grace_and_does_not_delete_a_replacement() -> Result<()> {
        let (dir, auth) = offline();
        let path = dir.path().join("api-key.json");
        fs::write(&path, session("first").to_string())?;
        fs::set_permissions(&path, Permissions::from_mode(0o644))?;
        assert_eq!(
            auth.session(false).await?.api_base,
            "https://api.enterprise.githubcopilot.com"
        );
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        assert_eq!(dir.path().metadata()?.mode() & 0o777, 0o700);
        auth.invalidate("first").await?;
        assert!(path.exists());
        auth.state
            .lock()
            .await
            .current
            .as_mut()
            .unwrap()
            .obtained_at -= 65.0;
        write_private(&path, &session("second").to_string())?;
        File::open(&path)?.set_modified(SystemTime::now() - Duration::from_secs(65))?;
        assert_eq!(auth.session(false).await?.token, "first");
        auth.invalidate("first").await?;
        assert_eq!(auth.session(false).await?.token, "second");
        auth.invalidate("first").await?;
        assert!(path.exists());
        auth.invalidate("second").await?;
        assert!(!path.exists());
        write_private(&path, &session("second").to_string())?;
        assert!(
            auth.session(false)
                .await
                .unwrap_err()
                .is::<ReauthRequired>()
        );
        Ok(())
    }

    #[tokio::test]
    async fn malformed_or_stale_cache_never_prompts_without_explicit_permission() -> Result<()> {
        let (dir, mut auth) = offline();
        let path = dir.path().join("api-key.json");
        fs::write(&path, "{bad json")?;
        assert!(
            auth.session(false)
                .await
                .unwrap_err()
                .is::<ReauthRequired>()
        );
        fs::write(
            &path,
            json!({"token":"stale", "expires_at":now()+30.0}).to_string(),
        )?;
        fs::write(dir.path().join("oauth.json"), "{invalid")?;
        auth.device_flow = false;
        let err = auth.session(true).await.unwrap_err();
        assert!(err.downcast_ref::<ReauthRequired>().is_some());
        assert!(err.to_string().contains("OAuth credential is invalid"));
        Ok(())
    }

    #[tokio::test]
    async fn private_files_do_not_follow_symlinks() -> Result<()> {
        let (dir, mut auth) = offline();
        let victim = dir.path().join("victim");
        let target = dir.path().join("api-key.json");
        fs::write(&victim, "unchanged")?;
        symlink(&victim, &target)?;
        assert!(auth.session(false).await.is_err());
        assert!(lock(&target, Duration::ZERO).await.is_err());
        write_private(&target, "new")?;
        assert!(!target.is_symlink());
        assert_eq!(target.metadata()?.mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(victim)?, "unchanged");
        auth.token_dir = dir.path().join("link");
        symlink(dir.path(), &auth.token_dir)?;
        assert!(private_dir(&auth.token_dir).is_err());
        assert!(private_dir(&auth.token_dir.join("")).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn refresh_lock_is_bounded_and_waiters_recheck_disk() -> Result<()> {
        let (dir, auth) = offline();
        let path = dir.path().join(".refresh.lock");
        let first = lock(&path, LOCK_TIMEOUT).await?;
        assert!(lock(&path, Duration::ZERO).await.is_err());
        assert!(
            timeout(Duration::from_millis(5), auth.session(false))
                .await
                .is_err()
        );
        let publish = async {
            write_private(
                &dir.path().join("api-key.json"),
                &session("from-peer").to_string(),
            )?;
            drop(first);
            Ok::<_, anyhow::Error>(())
        };
        let (result, saved) = tokio::join!(biased; auth.session(false), publish);
        saved?;
        assert_eq!(result?.token, "from-peer");
        lock(&path, Duration::ZERO).await?;
        Ok(())
    }

    #[tokio::test]
    async fn exchange_retries_transients_and_preserves_raw_session() -> Result<()> {
        let (dir, mut auth) = offline();
        write_private(&dir.path().join("access-token"), "synthetic")?;
        let calls = AtomicUsize::new(0);
        auth.mock = Some(Box::new(move |request| {
            assert_eq!(request.url().as_str(), TOKEN_URL);
            let headers = request.headers();
            assert_eq!(headers[AUTHORIZATION], "token synthetic");
            assert!(headers[AUTHORIZATION].is_sensitive());
            assert_eq!(headers["editor-version"], "test-editor/1");
            assert_eq!(headers["editor-plugin-version"], "copilot-chat/0.35.0");
            assert_eq!(headers[USER_AGENT], "GitHubCopilotChat/0.35.0");
            assert_eq!(headers["copilot-integration-id"], "vscode-chat");
            match calls.fetch_add(1, Ordering::Relaxed) {
                0 => reply(429, Value::Null),
                1 => reply(503, Value::Null),
                2 => reply(200, session("issued")),
                _ => panic!("duplicate exchange"),
            }
        }));
        let (one, two) = tokio::join!(auth.session(false), auth.session(false));
        assert_eq!(one?.token, "issued");
        assert_eq!(two?.token, "issued");
        let raw: Value = serde_json::from_slice(&fs::read(dir.path().join("api-key.json"))?)?;
        assert_eq!(
            raw["endpoints"]["api"],
            "https://api.enterprise.githubcopilot.com/"
        );
        Ok(())
    }

    #[tokio::test]
    async fn rotated_grant_is_saved_before_failed_exchange() -> Result<()> {
        let (dir, mut auth) = offline();
        let oauth = dir.path().join("oauth.json");
        let access = dir.path().join("access-token");
        write_private(&access, "old")?;
        write_private(
            &oauth,
            r#"{"access_token":"old","refresh_token":"previous"}"#,
        )?;
        let calls = AtomicUsize::new(0);
        auth.mock = Some(Box::new(move |request| {
            match calls.fetch_add(1, Ordering::Relaxed) {
                0 => reply(401, Value::Null),
                1 => {
                    assert_eq!(request.url().as_str(), OAUTH_URL);
                    assert!(form(&request).contains("refresh_token=previous"));
                    reply(
                        200,
                        json!({
                            "access_token":"new", "refresh_token":"replacement",
                            "expires_in":3600, "refresh_token_expires_in":7200,
                        }),
                    )
                }
                2..=4 => {
                    assert_eq!(request.headers()[AUTHORIZATION], "token new");
                    assert_eq!(fs::read_to_string(&access).unwrap(), "new\n");
                    let saved: Value = serde_json::from_slice(&fs::read(&oauth).unwrap()).unwrap();
                    assert_eq!(saved["refresh_token"], "replacement");
                    assert!(saved["refresh_token_expires_at"].as_f64().unwrap() > now() + 7000.0);
                    reply(503, json!({"error":"do-not-log"}))
                }
                _ => panic!("should not trigger device login"),
            }
        }));
        let err = auth.session(true).await.unwrap_err();
        assert!(err.to_string().contains("503"));
        assert!(!format!("{err:?}").contains("do-not-log"));
        Ok(())
    }

    #[tokio::test]
    async fn only_recognized_oauth_rejections_allow_login() -> Result<()> {
        let (dir, mut auth) = offline();
        write_private(
            &dir.path().join("oauth.json"),
            r#"{"access_token":"old","refresh_token":"old"}"#,
        )?;
        auth.mock = Some(Box::new(|_| reply(400, json!({"error":"invalid_grant"}))));
        assert!(
            auth.session(false)
                .await
                .unwrap_err()
                .is::<ReauthRequired>()
        );
        for status in [200, 302, 403] {
            auth.mock = Some(Box::new(move |request| {
                assert_eq!(request.url().as_str(), OAUTH_URL);
                reply(
                    status,
                    json!({"error":"sensitive-data", "access_token":"unexpected", "refresh_token":"unexpected"}),
                )
            }));
            let err = auth.session(true).await.unwrap_err();
            assert!(!err.is::<ReauthRequired>());
            assert!(!format!("{err:?}").contains("sensitive-data"));
        }
        assert!(!dir.path().join("access-token").exists());
        Ok(())
    }

    #[tokio::test]
    async fn unsafe_device_prompt_is_rejected_before_polling() {
        let (_dir, mut auth) = offline();
        auth.mock = Some(Box::new(|request| {
            assert_eq!(request.url().as_str(), DEVICE_URL);
            reply(
                200,
                json!({
                    "device_code":"hidden", "user_code":"TEST-ONLY",
                    "verification_uri":"https://evil.example/login/device",
                    "expires_in":60,
                }),
            )
        }));
        let err = auth.session(true).await.unwrap_err();
        assert!(err.to_string().contains("invalid device-code"));
        assert!(!format!("{err:?}").contains("hidden"));
    }

    #[tokio::test]
    async fn explicit_device_login_uses_github_and_allows_nonexpiring_grants() -> Result<()> {
        let (dir, mut auth) = offline();
        auth.mock = Some(Box::new(|request| match request.url().as_str() {
            DEVICE_URL => {
                assert!(form(&request).contains("scope=read%3Auser"));
                reply(
                    200,
                    json!({
                        "device_code":"synthetic", "user_code":"TEST-ONLY",
                        "verification_uri":"https://github.com/login/device",
                        "expires_in":60, "interval":1,
                    }),
                )
            }
            OAUTH_URL => {
                assert!(form(&request).contains("device_code=synthetic"));
                reply(200, json!({"access_token":"device-grant"}))
            }
            TOKEN_URL => {
                assert_eq!(request.headers()[AUTHORIZATION], "token device-grant");
                reply(200, session("logged-in"))
            }
            _ => panic!("unexpected endpoint"),
        }));
        assert_eq!(auth.session(true).await?.token, "logged-in");
        assert_eq!(
            fs::read_to_string(dir.path().join("access-token"))?,
            "device-grant\n"
        );
        Ok(())
    }
}
