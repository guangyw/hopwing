//! Exercise the actual binary in disposable homes without a login, supervisor, or upstream.
use serde_json::Value;
use std::{
    fs,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

const BINARY: &str = env!("CARGO_BIN_EXE_hopwing");
const KEY: &str = "sk-hopwing-local-integration-only-123456";

fn command(home: &Path) -> Command {
    let mut c = Command::new(BINARY);
    c.env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("PATH", home)
        .env("HOPWING_DEVICE_FLOW", "false");
    c
}

#[test]
fn invalid_settings_fail_before_binding_or_login() {
    let dir = tempfile::tempdir().unwrap();
    for (key, value) in [
        ("HOPWING_MAX_BODY_BYTES", "-1"),
        ("HOPWING_PORT", "65536"),
        ("HOPWING_REQUEST_TIMEOUT", "NaN"),
        ("HOPWING_MAX_IMAGE_PIXELS", "0"),
        (
            "GITHUB_COPILOT_API_BASE",
            "https://api.githubcopilot.com.example.org",
        ),
    ] {
        let result = command(dir.path())
            .env(key, value)
            .arg("config-id")
            .output()
            .unwrap();
        assert!(!result.status.success(), "{key}");
        assert!(result.stdout.is_empty());
    }
    let result = command(dir.path())
        .args(["login", "--quick"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stdout.is_empty());
}

struct Service(Child);
impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        self.0.wait().unwrap();
    }
}

#[tokio::test]
async fn standalone_client_launchers_check_listener_and_keep_keys_off_argv() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let private = home.join(".config/hopwing");
    fs::create_dir_all(&private).unwrap();
    let keyfile = private.join("api-key");
    fs::write(&keyfile, format!("{KEY}\n")).unwrap();
    fs::set_permissions(&keyfile, fs::Permissions::from_mode(0o600)).unwrap();
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port();
    let mut service = Service(
        command(home)
            .env("HOPWING_PORT", port.to_string())
            .env("HOPWING_PORT_FALLBACK", "true")
            .arg("serve")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let stderr = service.0.stderr.take().unwrap();
    let banner = tokio::task::spawn_blocking(move || {
        use std::io::{BufRead, BufReader};
        BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
            .find_map(|line| {
                line.split_once("Listening on ")
                    .map(|(_, addr)| addr.to_owned())
            })
    });
    let addr = tokio::time::timeout(Duration::from_secs(15), banner)
        .await
        .unwrap()
        .unwrap()
        .expect("startup banner");
    let actual = addr.parse::<std::net::SocketAddr>().unwrap();
    assert!(actual.ip().is_loopback() && actual.port() > port);
    let base = format!("http://{addr}");
    let cmd = || {
        let mut c = command(home);
        c.env("HOPWING_PORT", actual.port().to_string())
            .env("HOPWING_PORT_FALLBACK", "true");
        c
    };
    let health: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for key in ["build_id", "config_id"] {
        let output = cmd().arg(key.replace('_', "-")).output().unwrap();
        assert_eq!(
            health[key],
            std::str::from_utf8(&output.stdout).unwrap().trim()
        );
    }
    for (name, variable, suffix) in [
        ("codex", "OPENAI_BASE_URL", "/v1"),
        ("copilot", "COPILOT_PROVIDER_BASE_URL", "/v1"),
        ("claude", "ANTHROPIC_BASE_URL", ""),
    ] {
        let fake = home.join(name);
        fs::write(
            &fake,
            format!("#!/bin/sh\nprintf '%s\\n' \"${variable}\" \"$@\"\n"),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let result = cmd().args(["run", name, "--version"]).output().unwrap();
        assert!(
            result.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let stdout = String::from_utf8(result.stdout).unwrap();
        assert_eq!(stdout.lines().next().unwrap(), format!("{base}{suffix}"));
        assert!(stdout.ends_with("--version\n"));
        assert!(!stdout.contains(KEY));
        let mismatch = cmd()
            .env("HOPWING_API_KEY", format!("{KEY}x"))
            .args(["run", name])
            .output()
            .unwrap();
        assert!(!mismatch.status.success() && mismatch.stdout.is_empty());
    }
}
