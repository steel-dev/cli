use clap::Parser;
use serde_json::json;

use crate::api::client::{ApiError, SteelClient};
use crate::api::session::CreateSessionOptions;
use crate::browser::profile_store;
use crate::browser::state::{self, BrowserSession};
use crate::util::error::invalid_input;
use crate::util::{metadata, output};

pub const DEFAULT_TIMEOUT_MS: u64 = 900_000;
pub const DEFAULT_INACTIVITY_TIMEOUT_MS: u64 = 600_000;

#[derive(Parser)]
pub struct Args {
    /// Use the Stealth browser with humanized interactions and automatic CAPTCHA solving. Without a verified account, starts a plain session and says how to verify
    #[arg(long)]
    pub stealth: bool,

    /// Route the session through your own proxy (http://user:pass@host:port)
    #[arg(short = 'p', long, value_name = "URL", conflicts_with = "use_proxy")]
    pub proxy: Option<String>,

    /// Use a Steel-managed residential proxy
    #[arg(long = "use-proxy")]
    pub use_proxy: bool,

    /// Project to create the session in, needed with an organization-wide API key. Defaults to STEEL_PROJECT_ID
    #[arg(long, value_name = "ID")]
    pub project: Option<String>,

    /// Session timeout in milliseconds. Defaults to 900000 (15 minutes), which every plan allows (create-time only)
    #[arg(long, alias = "session-timeout")]
    pub timeout: Option<u64>,

    /// Inactivity timeout in milliseconds: release the session when no command, CDP message, or remote input arrives for this long. Defaults to 600000 (10 minutes); pass 0 to disable (create-time only)
    #[arg(long = "inactivity-timeout")]
    pub inactivity_timeout: Option<u64>,

    /// Create new sessions in headless mode (create-time only)
    #[arg(long, alias = "session-headless", hide = true)]
    pub headless: Option<bool>,

    /// Preferred session region (create-time only)
    #[arg(long, alias = "session-region", hide = true)]
    pub region: Option<String>,

    /// Enable manual CAPTCHA solving on new sessions (create-time only)
    #[arg(long, alias = "session-solve-captcha")]
    pub solve_captcha: bool,

    /// Named profile to load (see `steel profile list`)
    #[arg(long)]
    pub profile: Option<String>,

    /// Save session state back to the profile when the session ends; creates the profile if it does not exist
    #[arg(long = "update-profile", requires = "profile")]
    pub update_profile: bool,

    /// Credential namespace
    #[arg(long)]
    pub namespace: Option<String>,

    /// Inject credentials
    #[arg(long)]
    pub credentials: bool,

    /// Attach metadata as KEY=VALUE, repeatable (Steel Cloud only)
    #[arg(long, value_name = "KEY=VALUE", value_parser = metadata::parse_pair)]
    pub metadata: Vec<(String, String)>,
}

pub fn default_options() -> CreateSessionOptions {
    CreateSessionOptions {
        timeout_ms: Some(DEFAULT_TIMEOUT_MS),
        inactivity_timeout_ms: Some(DEFAULT_INACTIVITY_TIMEOUT_MS),
        project_id: project_from_env(),
        ..Default::default()
    }
}

fn project_from_env() -> Option<String> {
    std::env::var("STEEL_PROJECT_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

#[derive(Debug, PartialEq, Eq)]
struct ProxyChoice {
    url: Option<String>,
    steel: bool,
    aliased: bool,
}

const PROXY_URL_REQUIRED: &str = "--proxy takes a proxy URL such as http://user:pass@host:port. For a Steel residential proxy, use --use-proxy.";

fn resolve_proxy(proxy: Option<String>, use_proxy: bool) -> anyhow::Result<ProxyChoice> {
    let Some(value) = proxy
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Ok(ProxyChoice {
            url: None,
            steel: use_proxy,
            aliased: false,
        });
    };
    if value.eq_ignore_ascii_case("residential") || value.eq_ignore_ascii_case("steel") {
        return Ok(ProxyChoice {
            url: None,
            steel: true,
            aliased: true,
        });
    }
    match url::Url::parse(&value) {
        Ok(url) if url.has_host() => Ok(ProxyChoice {
            url: Some(value),
            steel: use_proxy,
            aliased: false,
        }),
        _ => Err(invalid_input(PROXY_URL_REQUIRED)),
    }
}

const VERIFY_ACCOUNT_URL: &str = "https://app.steel.dev/overview?open=verify-account";

// What `--stealth` drops, and retries without, when the account does not allow all of it.
#[derive(Debug, PartialEq)]
enum StealthFallback {
    WithoutCaptcha,
    WithoutStealthBrowser,
}

fn stealth_refusal(
    err: &anyhow::Error,
    options: &CreateSessionOptions,
) -> Option<(StealthFallback, String)> {
    if !options.stealth || options.solve_captcha || options.stealth_without_captcha {
        return None;
    }
    let api = err.downcast_ref::<ApiError>()?;
    // An unverified account cannot use the Stealth browser or CAPTCHA solving, so a plain
    // session is the most it gets.
    if api.body_str("code") == Some("stealth_browser_locked") {
        let url = api.body_str("unlockUrl").unwrap_or(VERIFY_ACCOUNT_URL);
        return Some((
            StealthFallback::WithoutStealthBrowser,
            format!(
                "Started without the Stealth browser and CAPTCHA solving because they need a verified account. Interactions are still humanized. Tell your user: add $10 of credits once at {url} to turn them on."
            ),
        ));
    }
    if api.body_str("param") != Some("solveCaptcha") {
        return None;
    }
    let note = match api.body_str("code")? {
        "plan_feature_unavailable" => {
            "Started without CAPTCHA solving because your plan does not include CAPTCHA solving. Interactions are still humanized."
                .to_string()
        }
        "deposit_required" => {
            let url = api.body_str("unlockUrl").unwrap_or(VERIFY_ACCOUNT_URL);
            format!(
                "Started without CAPTCHA solving because it needs a verified account on your plan. Interactions are still humanized. Tell your user: add $10 of credits once at {url} to turn on CAPTCHA solving."
            )
        }
        _ => return None,
    };
    Some((StealthFallback::WithoutCaptcha, note))
}

fn now_ms() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
}

pub async fn create(
    client: &SteelClient,
    name: &str,
    options: &CreateSessionOptions,
) -> anyhow::Result<(BrowserSession, Option<String>)> {
    let session = client.create_session(options).await?;
    let mode = client.mode();
    let mut created = BrowserSession::new(
        name.to_string(),
        session.id.clone(),
        mode,
        client.base_url().to_string(),
    );
    created.live_url = session.viewer_url(mode);
    created.profile_id = session.profile_id.clone();
    created.timeout_ms = session.timeout_ms().or(options.timeout_ms);
    created.inactivity_timeout_ms = session
        .inactivity_timeout_ms()
        .or(options.inactivity_timeout_ms);
    created.created_at_ms = session.created_at_ms().or_else(now_ms);
    state::save(&created)?;
    Ok((created, session.connect_url(mode, client.auth())))
}

pub fn started_note(info: &BrowserSession) -> String {
    let span = |ms: u64| humanize_secs(ms / 1000);
    let ends = match (info.timeout_ms, info.inactivity_timeout_ms) {
        (Some(total), Some(idle)) => format!(
            " It ends after {}, or after {} without commands.",
            span(total),
            span(idle)
        ),
        (Some(total), None) => format!(" It ends after {}.", span(total)),
        (None, Some(idle)) => format!(" It ends after {} without commands.", span(idle)),
        (None, None) => String::new(),
    };
    format!(
        "started session \"{}\".{ends} Stop it with `steel browser stop`.",
        info.name
    )
}

pub async fn run(args: Args, session: Option<&str>) -> anyhow::Result<()> {
    let session_name = session.unwrap_or("default").to_string();
    if state::looks_like_session_id(&session_name) {
        return Err(invalid_input(format!(
            "Session names cannot look like session IDs. Use `--session {session_name}` on other commands to drive that session, or pick a name."
        )));
    }
    let session_metadata = metadata::collect(args.metadata)?;
    let proxy = resolve_proxy(args.proxy, args.use_proxy)?;
    let mut notes = Vec::new();
    if proxy.aliased {
        notes.push(
            "--proxy takes a proxy URL, so a Steel residential proxy (--use-proxy) is used instead."
                .to_string(),
        );
    }
    let project_id = args.project.or_else(project_from_env);

    let mut resolved_profile_id = None;
    let mut stored_browser_profile = None;
    let mut stored_browser = None;
    if let Some(ref profile_name) = args.profile {
        if let Some(err) = profile_store::validate_profile_name(profile_name) {
            return Err(invalid_input(err));
        }
        if let Some(data) = profile_store::read_profile(profile_name)? {
            resolved_profile_id = Some(data.profile_id);
            stored_browser_profile = data.browser_profile;
            stored_browser = data.browser;
        } else if !args.update_profile {
            return Err(invalid_input(format!(
                "Profile \"{profile_name}\" not found. Import one with `steel profile import {profile_name}`, or add --update-profile to create it from this session."
            )));
        }
    }

    let persist_profile = args.profile.is_some() && args.update_profile;
    let proxy_enabled = proxy.url.is_some() || proxy.steel;
    let namespace_set = args.namespace.is_some();
    let metadata_set = !session_metadata.is_empty();
    let timeout = args.timeout.unwrap_or(DEFAULT_TIMEOUT_MS);
    let inactivity_timeout_ms = resolve_inactivity_timeout(args.inactivity_timeout);
    if let Some(inactivity) = inactivity_timeout_ms
        && inactivity >= timeout
    {
        eprintln!(
            "warning: --inactivity-timeout ({inactivity}ms) >= the session timeout ({timeout}ms); inactivity timeout has no effect because the session timeout elapses first"
        );
    }

    crate::commands::login::ensure_signed_in().await?;
    let client = SteelClient::new()?;

    let replaced = match state::load(&session_name)? {
        Some(existing) => {
            eprintln!(
                "note: replacing session \"{session_name}\" ({})",
                existing.id
            );
            let released = match super::stop::release(&client, &existing).await {
                Ok(()) => true,
                Err(err) => {
                    eprintln!("warning: could not release session {}: {err}", existing.id);
                    state::remove(&session_name)?;
                    false
                }
            };
            Some((existing.id, released))
        }
        None => None,
    };

    let options = CreateSessionOptions {
        stealth: args.stealth,
        stealth_without_captcha: false,
        proxy_url: proxy.url,
        use_proxy: proxy.steel,
        project_id: project_id.clone(),
        timeout_ms: Some(timeout),
        inactivity_timeout_ms,
        headless: args.headless,
        region: args.region,
        solve_captcha: args.solve_captcha,
        profile_id: resolved_profile_id,
        persist_profile,
        namespace: args.namespace,
        credentials: args.credentials,
        metadata: session_metadata,
    };

    let mut captcha_dropped = false;
    let mut stealth_browser_dropped = false;
    let (created, connect_url) = match create(&client, &session_name, &options).await {
        Ok(done) => done,
        Err(err) => {
            let Some((fallback, note)) = stealth_refusal(&err, &options) else {
                return Err(err);
            };
            captcha_dropped = true;
            notes.push(note);
            let retry = match fallback {
                StealthFallback::WithoutCaptcha => CreateSessionOptions {
                    stealth_without_captcha: true,
                    ..options.clone()
                },
                StealthFallback::WithoutStealthBrowser => {
                    stealth_browser_dropped = true;
                    CreateSessionOptions {
                        stealth: false,
                        ..options.clone()
                    }
                }
            };
            create(&client, &session_name, &retry).await?
        }
    };

    if let Some(ref profile_name) = args.profile
        && let Some(ref returned_profile_id) = created.profile_id
    {
        profile_store::write_profile(
            profile_name,
            returned_profile_id,
            stored_browser_profile.as_deref(),
            stored_browser.as_deref(),
        )?;
    }

    let mut properties = serde_json::Map::new();
    properties.insert("stealth".into(), json!(args.stealth));
    properties.insert("proxy_enabled".into(), json!(proxy_enabled));
    properties.insert("use_proxy".into(), json!(proxy.steel));
    properties.insert("project_set".into(), json!(project_id.is_some()));
    properties.insert("stealth_captcha_dropped".into(), json!(captcha_dropped));
    properties.insert(
        "stealth_browser_dropped".into(),
        json!(stealth_browser_dropped),
    );
    properties.insert("has_profile".into(), json!(args.profile.is_some()));
    properties.insert("persist_profile".into(), json!(persist_profile));
    properties.insert("credentials".into(), json!(args.credentials));
    properties.insert("namespace_set".into(), json!(namespace_set));
    properties.insert("metadata_set".into(), json!(metadata_set));
    properties.insert("session_timeout_set".into(), json!(args.timeout.is_some()));
    properties.insert("inactivity_timeout_ms".into(), json!(inactivity_timeout_ms));
    crate::telemetry::track_event("browser_session_started", properties);

    for note in &notes {
        eprintln!("note: {note}");
    }
    display_session_info(&created, connect_url.as_deref(), replaced.as_ref(), &notes);

    Ok(())
}

fn display_session_info(
    info: &BrowserSession,
    connect_url: Option<&str>,
    replaced: Option<&(String, bool)>,
    notes: &[String],
) {
    let remaining = remaining_time_str(info);

    if output::is_json() {
        let mut data = json!({
            "id": info.id,
            "mode": info.mode.to_string(),
        });
        data["name"] = json!(&info.name);
        if let Some((id, released)) = replaced {
            data["replacedSessionId"] = json!(id);
            data["replacedSessionReleased"] = json!(released);
        }
        if let Some(ref url) = info.live_url {
            data["liveUrl"] = json!(url);
        }
        if let Some(url) = connect_url {
            data["connectUrl"] = json!(sanitize_connect_url(url));
        }
        if let Some(ref rem) = remaining {
            data["remainingMs"] = json!(rem.0);
        }
        if let Some(ms) = info.inactivity_timeout_ms {
            data["inactivityTimeoutMs"] = json!(ms);
        }
        if !notes.is_empty() {
            data["notes"] = json!(notes);
        }
        output::success_data(data);
    } else {
        println!("id: {}", info.id);
        println!("mode: {}", info.mode);
        println!("name: {}", info.name);
        if let Some(ref url) = info.live_url {
            println!("live_url: {url}");
        }
        if let Some(url) = connect_url {
            println!("connect_url: {}", sanitize_connect_url(url));
        }
        if let Some((ms, label)) = remaining {
            if ms < 120_000 {
                eprintln!("warning: session expires in {label}");
            } else {
                println!("expires_in: {label}");
            }
        }
        if let Some(ms) = info.inactivity_timeout_ms {
            println!("inactivity_timeout: {}", humanize_secs(ms / 1000));
        }
    }
}

fn remaining_time_str(info: &BrowserSession) -> Option<(u64, String)> {
    let timeout = info.timeout_ms?;
    let created = info.created_at_ms?;
    let now = now_ms()?;
    let expires_at = created.checked_add(timeout)?;
    if now >= expires_at {
        return Some((0, "expired".to_string()));
    }
    let remaining = expires_at - now;
    Some((remaining, humanize_secs(remaining / 1000)))
}

fn humanize_secs(secs: u64) -> String {
    match (secs / 3600, (secs % 3600) / 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, 0) => format!("{m}m"),
        (0, m, s) => format!("{m}m {s}s"),
        (h, 0, _) => format!("{h}h"),
        (h, m, _) => format!("{h}h {m}m"),
    }
}

/// Query parameters known to be safe to display; every other value is redacted.
const DISPLAYED_CONNECT_PARAMS: &[&str] = &["sessionId"];

/// Connection URLs are display metadata, not a credential export. Only allowlisted
/// query values are shown; userinfo and fragments are dropped. The URL the API
/// returned is never altered for transport.
fn sanitize_connect_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return "[redacted connection URL]".to_string();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_fragment(None);
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| {
            let shown = DISPLAYED_CONNECT_PARAMS.contains(&k.as_ref());
            (
                k.to_string(),
                if shown {
                    v.to_string()
                } else {
                    "[redacted]".to_string()
                },
            )
        })
        .collect();
    if !pairs.is_empty() {
        parsed.query_pairs_mut().clear().extend_pairs(&pairs);
    }
    parsed.to_string()
}

const fn resolve_inactivity_timeout(explicit: Option<u64>) -> Option<u64> {
    match explicit {
        None => Some(DEFAULT_INACTIVITY_TIMEOUT_MS),
        Some(0) => None,
        Some(ms) => Some(ms),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactivity_default_when_unset() {
        assert_eq!(
            resolve_inactivity_timeout(None),
            Some(DEFAULT_INACTIVITY_TIMEOUT_MS)
        );
        assert_eq!(DEFAULT_INACTIVITY_TIMEOUT_MS, 600_000);
    }

    #[test]
    fn inactivity_explicit_value_wins() {
        assert_eq!(resolve_inactivity_timeout(Some(45000)), Some(45000));
    }

    #[test]
    fn inactivity_zero_disables() {
        assert_eq!(resolve_inactivity_timeout(Some(0)), None);
    }

    #[test]
    fn default_options_set_the_session_and_inactivity_timeouts() {
        let options = default_options();
        assert_eq!(options.inactivity_timeout_ms, Some(600_000));
        assert_eq!(options.timeout_ms, Some(900_000));
        assert!(!options.stealth);
    }

    #[test]
    fn sanitize_redacts_every_connection_credential() {
        let masked =
            sanitize_connect_url("wss://connect.steel.dev?apiKey=sk-12345678&sessionId=s1");
        assert!(!masked.contains("sk-1234"));
        assert!(masked.contains("sessionId=s1"));
        let short = "wss://connect.steel.dev?apiKey=short&sessionId=s1";
        assert!(!sanitize_connect_url(short).contains("short"));
        let token = sanitize_connect_url(
            "wss://user:pass@connect.steel.dev?sessionId=s1&token=synthetic-connect-token",
        );
        assert!(!token.contains("synthetic-connect-token"));
        assert!(!token.contains("user") && !token.contains("pass"));
        let local = "ws://localhost:3000/ws?sessionId=sess-1";
        assert_eq!(sanitize_connect_url(local), local);
        assert_eq!(
            sanitize_connect_url("not a valid url?token=secret"),
            "[redacted connection URL]"
        );
        let signed = sanitize_connect_url(
            "wss://connect.steel.dev/s?sessionId=s1&sig=a1&signature=a2&X-Amz-Signature=a3&authorization=a4&capability=a5#frag-secret",
        );
        assert_eq!(
            signed,
            "wss://connect.steel.dev/s?sessionId=s1&sig=%5Bredacted%5D&signature=%5Bredacted%5D&X-Amz-Signature=%5Bredacted%5D&authorization=%5Bredacted%5D&capability=%5Bredacted%5D"
        );
    }

    #[test]
    fn humanize_secs_formats() {
        assert_eq!(humanize_secs(45), "45s");
        assert_eq!(humanize_secs(120), "2m");
        assert_eq!(humanize_secs(125), "2m 5s");
        assert_eq!(humanize_secs(3600), "1h");
        assert_eq!(humanize_secs(3661), "1h 1m");
    }
}
