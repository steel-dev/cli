//! Private state and protocol for the first-party device grant.
//!
//! Keep auth separate from API keys/config.json. Serializing polling, refresh
//! and logout across CLI processes is required by rotating refresh tokens.
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const CLIENT_ID: &str = "steel-cli";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Settings {
    pub issuer: String,
    pub audience: String,
    pub api_base_url: String,
}

impl Settings {
    pub fn resolve(saved: Option<&Self>) -> Result<Self> {
        let value = |name: &str, previous: Option<&str>, default: &str| {
            std::env::var(name)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| previous.unwrap_or(default).to_string())
        };
        let settings = Self {
            issuer: value(
                "STEEL_AUTH_ISSUER",
                saved.map(|s| s.issuer.as_str()),
                super::DEFAULT_AUTH_ISSUER,
            )
            .trim_end_matches('/')
            .to_string(),
            audience: value(
                "STEEL_AUTH_AUDIENCE",
                saved.map(|s| s.audience.as_str()),
                super::DEFAULT_AUTH_AUDIENCE,
            ),
            api_base_url: value(
                "STEEL_API_URL",
                saved.map(|s| s.api_base_url.as_str()),
                super::DEFAULT_API_URL,
            )
            .trim_end_matches('/')
            .to_string(),
        };
        settings.validate()?;
        Ok(settings)
    }

    fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("issuer", &self.issuer),
            ("audience", &self.audience),
            ("API transport", &self.api_base_url),
        ] {
            let url = url::Url::parse(value).with_context(|| format!("Invalid {name} URL"))?;
            let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
            if !(url.scheme() == "https" || (local && url.scheme() == "http"))
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
                || (name != "audience" && url.query().is_some())
            {
                bail!(
                    "{name} requires HTTPS (HTTP only on loopback), without credentials or fragments"
                );
            }
            if name == "issuer" && url.path() != "/" {
                bail!("Auth issuer must be an origin, not an API path");
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct State {
    settings: Settings,
    installation_id: String,
    pending: Option<Pending>,
    tokens: Option<Tokens>,
    #[serde(default)]
    refresh_in_flight: bool,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: String,
    expires_at: u64,
    interval: u64,
    next_poll_at: u64,
}

#[derive(Serialize, Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: u64,
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
    token_type: String,
}

fn now() -> u64 {
    since_epoch().as_secs()
}

fn since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn poll_after(interval: u64) -> u64 {
    let now = since_epoch();
    now.as_secs()
        .saturating_add(u64::from(now.subsec_nanos() > 0))
        .saturating_add(interval)
}
fn state_path() -> std::path::PathBuf {
    super::config_dir().join("auth.json")
}

fn private_dir(path: &Path) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("Refusing symlinked auth directory");
    }
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn private_open(path: &Path, create: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(create).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let file = options.open(path)?;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            bail!("Auth files require mode 0600");
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    Ok(options.open(path)?)
}

fn read() -> Result<Option<State>> {
    let path = state_path();
    if let Some(parent) = path.parent()
        && std::fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink())
    {
        bail!("Refusing symlinked auth directory");
    }
    let mut file = match private_open(&path, false) {
        Ok(file) => file,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.context("Cannot read private auth state")),
    };
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    // Never echo malformed input, which can contain credential values.
    serde_json::from_str(&text).map(Some).map_err(|_| {
        anyhow::anyhow!("Invalid auth.json; restore securely or run steel logout --local-only")
    })
}

fn save(state: &State) -> Result<()> {
    let path = state_path();
    let parent = path.parent().context("Missing auth directory")?;
    private_dir(parent)?;
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("Refusing symlinked auth state");
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent)?; // 0600 before writing secrets.
    temp.write_all(&serde_json::to_vec(state)?)?;
    temp.as_file().sync_all()?;
    temp.persist(&path)
        .map_err(|_| anyhow::anyhow!("Could not atomically save auth state"))?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

async fn lock() -> Result<File> {
    let dir = super::config_dir();
    private_dir(&dir)?;
    tokio::task::spawn_blocking(move || {
        let file = private_open(&dir.join("auth.lock"), true)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        bail!(
                            "Another CLI process is authorizing or refreshing; retry this command"
                        );
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
    })
    .await?
}

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(crate::api::client::USER_AGENT)
        .build()?)
}

/// OAuth endpoints take `application/x-www-form-urlencoded` bodies.
fn form(request: reqwest::RequestBuilder, fields: &[(&str, &str)]) -> reqwest::RequestBuilder {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    request
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
}

async fn exchange(
    settings: &Settings,
    fields: &[(&str, &str)],
) -> Result<std::result::Result<TokenResponse, String>> {
    let response = form(
        http()?.post(format!("{}/api/auth/oauth2/token", settings.issuer)),
        fields,
    )
    .send()
    .await
    .context(
        "Could not reach auth service; resume pending login or reauthorize an interrupted refresh",
    )?;
    let success = response.status().is_success();
    let body: serde_json::Value = response
        .json()
        .await
        .context("Auth service returned non-JSON data")?;
    if !success {
        let code = body
            .get("error")
            .and_then(|v| v.as_str())
            .filter(|s| {
                matches!(
                    *s,
                    "authorization_pending"
                        | "slow_down"
                        | "access_denied"
                        | "expired_token"
                        | "invalid_grant"
                        | "invalid_client"
                        | "invalid_target"
                        | "invalid_scope"
                )
            })
            .unwrap_or("auth_service_error");
        return Ok(Err(code.to_string()));
    }
    let tokens: TokenResponse =
        serde_json::from_value(body).map_err(|_| anyhow::anyhow!("Invalid auth token response"))?;
    if tokens.access_token.is_empty()
        || tokens.expires_in == 0
        || !tokens.token_type.eq_ignore_ascii_case("bearer")
    {
        bail!("Auth service did not return a usable Bearer token");
    }
    Ok(Ok(tokens))
}

fn store_tokens(state: &mut State, response: TokenResponse) {
    state.tokens = Some(Tokens {
        access_token: response.access_token,
        refresh_token: response.refresh_token,
        expires_at: now().saturating_add(response.expires_in),
    });
    state.pending = None;
    state.refresh_in_flight = false;
}

pub fn saved_settings() -> Result<Option<Settings>> {
    Ok(read()?.map(|s| s.settings))
}

pub fn saved_access_token() -> Option<String> {
    match read() {
        Ok(state) => state.and_then(|s| {
            s.tokens
                .map(|t| t.access_token)
                .filter(|t| !t.trim().is_empty())
        }),
        Err(_) => Some(String::new()), // Request path reports error, never falls back to a saved key.
    }
}

pub enum Outcome {
    Authorized,
    Pending(crate::util::error::LoginRequired),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    No,
    Briefly,
    UntilExpiry,
}

const LOGIN_NEXT_STEP: &str = "After approval, run steel login --resume or repeat steel init. Pending login survives interruption.";

/// Returns false while approval is pending. Repeated calls continue the same
/// request and polling schedule; --resume never replaces an expired request.
pub async fn login(no_wait: bool, no_browser: bool, resume: bool) -> Result<bool> {
    Ok(matches!(
        authorize(
            if no_wait { Wait::No } else { Wait::Briefly },
            !no_browser,
            resume,
            Some(LOGIN_NEXT_STEP)
        )
        .await?,
        Outcome::Authorized
    ))
}

pub async fn authorize(
    wait: Wait,
    open_browser: bool,
    resume: bool,
    next_step: Option<&str>,
) -> Result<Outcome> {
    let _guard = lock().await?;
    let existing = read()?;
    let settings = Settings::resolve(existing.as_ref().map(|s| &s.settings))?;
    if existing.as_ref().is_some_and(|s| s.settings != settings) {
        bail!("Auth issuer, audience or API transport changed; log out before switching context");
    }
    let mut state = existing.unwrap_or_else(|| State {
        settings,
        installation_id: random_id(),
        pending: None,
        tokens: None,
        refresh_in_flight: false,
    });
    if state.tokens.is_some() {
        return Ok(Outcome::Authorized);
    }
    if state
        .pending
        .as_ref()
        .is_some_and(|p| p.expires_at <= now())
    {
        state.pending = None;
        save(&state)?;
        if resume {
            bail!("Device login expired; run steel login for a new code");
        }
    }
    let new_request = state.pending.is_none();
    if new_request {
        if resume {
            bail!("No pending login; run steel login");
        }
        let request = http()?
            .post(format!("{}/api/auth/device/code", state.settings.issuer))
            .header("x-steel-device-installation", &state.installation_id)
            .header("x-steel-device-version", env!("CARGO_PKG_VERSION"))
            .header("x-steel-device-platform", std::env::consts::OS);
        let response = form(
            request,
            &[
                ("client_id", CLIENT_ID),
                ("scope", "openid offline_access steel"),
                ("resource", state.settings.audience.as_str()),
            ],
        )
        .send()
        .await
        .context("Could not reach device authorization endpoint")?;
        if !response.status().is_success() {
            bail!(
                "Device authorization rejected (HTTP {}); check issuer, audience and client registration",
                response.status().as_u16()
            );
        }
        let code: DeviceCode = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("Invalid device authorization response"))?;
        if code.device_code.is_empty() || code.user_code.is_empty() || code.expires_in == 0 {
            bail!("Unusable device authorization response");
        }
        for uri in [&code.verification_uri, &code.verification_uri_complete] {
            let url = url::Url::parse(uri)?;
            if url.origin() != url::Url::parse(&state.settings.issuer)?.origin()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                bail!("Verification URL does not belong to auth issuer");
            }
        }
        let interval = code.interval.max(1);
        state.pending = Some(Pending {
            device_code: code.device_code,
            user_code: code.user_code,
            verification_uri: code.verification_uri,
            verification_uri_complete: code.verification_uri_complete,
            expires_at: now().saturating_add(code.expires_in),
            interval,
            next_poll_at: poll_after(interval),
        });
        save(&state)?;
    }
    let pending = state.pending.as_ref().expect("pending request");
    if let Some(next_step) = next_step {
        eprintln!("Authorize Steel at {}", pending.verification_uri_complete);
        eprintln!(
            "Compare code {} in the browser, or visit {} and enter it.",
            pending.user_code, pending.verification_uri
        );
        eprintln!("{next_step}");
    }
    if new_request && open_browser {
        let _ = open::that(&pending.verification_uri_complete);
    }
    let wait_for = match wait {
        Wait::No => u64::from(!new_request),
        Wait::Briefly => 45,
        Wait::UntilExpiry => pending.expires_at.saturating_sub(now()).saturating_add(1),
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_for);
    loop {
        let p = state.pending.as_mut().expect("pending request");
        if now() >= p.expires_at {
            state.pending = None;
            save(&state)?;
            bail!("Device login expired; run steel login again");
        }
        let delay = Duration::from_secs(p.next_poll_at).saturating_sub(since_epoch());
        if delay >= deadline.saturating_duration_since(tokio::time::Instant::now()) {
            return Ok(Outcome::Pending(crate::util::error::LoginRequired {
                verification_uri: p.verification_uri.clone(),
                verification_uri_complete: p.verification_uri_complete.clone(),
                user_code: p.user_code.clone(),
                expires_at: p.expires_at,
                started: new_request,
            }));
        }
        tokio::time::sleep(delay).await;
        p.next_poll_at = poll_after(p.interval);
        save(&state)?;
        let p = state.pending.as_ref().expect("pending request");
        match exchange(
            &state.settings,
            &[
                ("grant_type", DEVICE_GRANT),
                ("device_code", &p.device_code),
                ("client_id", CLIENT_ID),
            ],
        )
        .await?
        {
            Ok(tokens) => {
                store_tokens(&mut state, tokens);
                save(&state)?;
                return Ok(Outcome::Authorized);
            }
            Err(code) if code == "authorization_pending" => {}
            Err(code) if code == "slow_down" => {
                let p = state.pending.as_mut().expect("pending request");
                p.interval = p.interval.saturating_add(5);
                p.next_poll_at = poll_after(p.interval);
                save(&state)?;
            }
            Err(code) => {
                if matches!(
                    code.as_str(),
                    "access_denied" | "expired_token" | "invalid_grant"
                ) {
                    state.pending = None;
                    save(&state)?;
                }
                bail!("Device login failed ({code}); run steel login again");
            }
        }
    }
}

pub async fn access_token_for(api_base_url: &str) -> Result<String> {
    let _guard = lock().await?;
    let mut state = read()?.context("Not logged in; run steel login")?;
    if state.refresh_in_flight {
        bail!(
            "Previous refresh was interrupted; refusing to replay its token. Run steel logout --local-only, revoke the old device in your account, then log in again"
        );
    }
    if Settings::resolve(Some(&state.settings))? != state.settings
        || api_base_url.trim_end_matches('/') != state.settings.api_base_url
    {
        bail!(
            "Refusing to send tokens to a changed auth context or API transport; log out before switching"
        );
    }
    let tokens = state
        .tokens
        .as_ref()
        .context("Login pending; run steel login --resume")?;
    if tokens.expires_at > now().saturating_add(30) {
        return Ok(tokens.access_token.clone());
    }
    let refresh = tokens
        .refresh_token
        .clone()
        .context("No usable refresh token; log out and sign in again")?;
    state.refresh_in_flight = true;
    save(&state)?; // Durable before consuming a rotating token.
    match exchange(
        &state.settings,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh),
            ("client_id", CLIENT_ID),
        ],
    )
    .await?
    {
        Ok(tokens) => {
            store_tokens(&mut state, tokens);
            save(&state)?;
            Ok(state.tokens.expect("saved tokens").access_token)
        }
        Err(code) => bail!(
            "Refresh failed ({code}); use steel logout --local-only, revoke the old device in your account, then log in again"
        ),
    }
}

pub async fn logout(local_only: bool) -> Result<bool> {
    let _guard = lock().await?;
    let path = state_path();
    if local_only {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        };
    }
    let Some(state) = read()? else {
        return Ok(false);
    };
    state.settings.validate()?;
    // The issuer revokes a device grant through its refresh token; issued access
    // tokens are JWTs that stay valid until they expire. Without a refresh token
    // there is nothing the CLI can revoke, so it does not claim to have logged out.
    if state
        .tokens
        .as_ref()
        .is_some_and(|t| t.refresh_token.is_none())
    {
        bail!(
            "This login has no refresh token, so the CLI cannot revoke it and its access token stays valid until it expires. Revoke this device in your Steel account, then run `steel logout --local-only`; local state retained"
        );
    }
    if let Some(refresh) = state.tokens.and_then(|t| t.refresh_token) {
        let response = form(
            http()?.post(format!("{}/api/auth/oauth2/revoke", state.settings.issuer)),
            &[
                ("token", refresh.as_str()),
                ("client_id", CLIENT_ID),
                ("token_type_hint", "refresh_token"),
            ],
        )
        .send()
        .await
        .context("Revocation unreachable; local state retained for retry")?;
        if !response.status().is_success() {
            bail!(
                "Revocation failed (HTTP {}); local state retained",
                response.status().as_u16()
            );
        }
    }
    std::fs::remove_file(path)?;
    Ok(true)
}

pub fn validate_websocket_transport(api_base: &str, endpoint: &str) -> Result<()> {
    let base = url::Url::parse(api_base)?;
    let mut target = url::Url::parse(endpoint)?;
    let scheme = match target.scheme() {
        "wss" => "https",
        "ws" => "http",
        _ => bail!("Invalid product WebSocket scheme"),
    };
    target
        .set_scheme(scheme)
        .map_err(|_| anyhow::anyhow!("Invalid WebSocket URL"))?;
    if target.origin() != base.origin()
        || !target.username().is_empty()
        || target.password().is_some()
    {
        bail!(
            "Refusing a product-audience token on a different WebSocket transport; use session-scoped gateway credentials"
        );
    }
    Ok(())
}

fn random_id() -> String {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).expect("OS randomness");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
