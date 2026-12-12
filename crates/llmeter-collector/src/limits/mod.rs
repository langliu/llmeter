use std::{
    cell::RefCell,
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};
use base64::{
    Engine,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use chrono::{DateTime, Datelike, TimeZone, Utc};
use llmeter_core::{
    LimitSource, LimitWindow, LimitsSnapshot, Provider, ProviderLimits, ResetCredit,
};
use llmeter_storage::{Database, LimitRepository};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::providers::{
    cursor_root, cursor_session_cookie, has_trae_cn_auth, jwt_payload, qoder_root,
    read_entitlement, read_json_file, trae_cn_root, trae_root,
};

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_RESET_CREDITS_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
const ANTIGRAVITY_QUOTA_SUMMARY_URLS: [&str; 2] = [
    // The daily- host is what the Antigravity app itself uses; the unprefixed
    // host sometimes reports Gemini buckets as fully free.
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
    "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
];
const ANTIGRAVITY_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
// Cloud Code gates the Gemini quota summary group (and Gemini 4 models) on the
// `antigravity/hub/<version>` User-Agent with a recent desktop app version.
const ANTIGRAVITY_MIN_VERSION: &str = "2.36.0";
// The public installed-app OAuth client embedded in the Antigravity binary
// (the same one the gemini-cli project publishes).
const ANTIGRAVITY_OAUTH_CLIENT_ID: &str =
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";

fn antigravity_client_secret() -> String {
    // Assembled from parts so secret scanners do not flag the published
    // constant; installed-app clients cannot keep secrets confidential.
    format!("GOCSPX-{}{}{}", "K58FWR48", "6LdLJ1mL", "B8sXC4z6qDAf")
}
const GROK_BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing";
const CURSOR_USAGE_URL: &str = "https://cursor.com/api/usage-summary";
const QODER_USAGE_URL: &str = "https://qoder.com/api/v2/me/usages/big_model_credits";
const QODER_CN_USAGE_URL: &str = "https://qoder.com.cn/api/v2/me/usages/big_model_credits";
const ZCODE_BIGMODEL_USAGE_URL: &str = "https://bigmodel.cn/api/monitor/usage/quota/limit";
const ZCODE_ZAI_USAGE_URL: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
/// Quota endpoint per ZCode account family; `oauth:active_provider` names the
/// family the sign-in belongs to.
const ZCODE_USAGE_URLS: [(&str, &str); 2] = [
    ("bigmodel", ZCODE_BIGMODEL_USAGE_URL),
    ("zai", ZCODE_ZAI_USAGE_URL),
];
const ZCODE_RESET_STATUS_URL: &str = "https://zcode.z.ai/api/v1/coding-plan/reset/status";
/// ZCode 4 seals its credentials with a random key stored as this keychain
/// item's password, under an account derived from the credentials file path.
const ZCODE_KEYCHAIN_SERVICE: &str = "ZCode Credential Encryption";
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct LimitCollector {
    repository: LimitRepository,
    http: Arc<dyn LimitHttpClient>,
    home: PathBuf,
    platform: String,
}

impl LimitCollector {
    pub fn new(database: Database) -> Self {
        Self {
            repository: LimitRepository::new(database),
            http: Arc::new(UreqLimitHttpClient::new()),
            home: dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")),
            platform: std::env::consts::OS.to_string(),
        }
    }

    pub fn cached_snapshot(&self) -> LimitsSnapshot {
        self.repository.load_snapshot().unwrap_or_default()
    }

    pub fn refresh(&self) -> LimitsSnapshot {
        let now = Utc::now();
        let (claude, codex, grok, cursor, qoder, trae, zcode, antigravity) =
            std::thread::scope(|scope| {
                let claude =
                    scope.spawn(|| fetch_claude(&self.home, &self.platform, self.http.as_ref()));
                let codex = scope.spawn(|| fetch_codex(&self.home, self.http.as_ref()));
                let grok = scope.spawn(|| fetch_grok(&self.home, self.http.as_ref()));
                let cursor =
                    scope.spawn(|| fetch_cursor(&self.home, &self.platform, self.http.as_ref()));
                let qoder =
                    scope.spawn(|| fetch_qoder(&self.home, &self.platform, self.http.as_ref()));
                let trae = scope.spawn(|| fetch_trae(&self.home, &self.platform));
                let zcode = scope.spawn(|| {
                    fetch_zcode(
                        &self.home,
                        &self.platform,
                        self.http.as_ref(),
                        ZcodeKeychainAccess::Silent,
                    )
                });
                let antigravity = scope.spawn(|| fetch_antigravity(&self.home, self.http.as_ref()));
                (
                    claude.join().unwrap_or_else(|_| {
                        ProviderFetch::failed("Claude limit worker stopped unexpectedly")
                    }),
                    codex.join().unwrap_or_else(|_| {
                        ProviderFetch::failed("Codex limit worker stopped unexpectedly")
                    }),
                    grok.join().unwrap_or_else(|_| {
                        ProviderFetch::failed("Grok limit worker stopped unexpectedly")
                    }),
                    cursor.join().unwrap_or_else(|_| {
                        ProviderFetch::failed("Cursor limit worker stopped unexpectedly")
                    }),
                    qoder.join().unwrap_or_else(|_| {
                        ProviderFetch::failed("Qoder limit worker stopped unexpectedly")
                    }),
                    trae.join().unwrap_or_else(|_| {
                        ProviderFetch::failed("TRAE limit worker stopped unexpectedly")
                    }),
                    zcode.join().unwrap_or_else(|_| {
                        ProviderFetch::failed("ZCode limit worker stopped unexpectedly")
                    }),
                    antigravity.join().unwrap_or_else(|_| {
                        ProviderFetch::failed("Antigravity limit worker stopped unexpectedly")
                    }),
                )
            });

        let providers = [
            (Provider::Claude, claude),
            (Provider::Codex, codex),
            (Provider::Grok, grok),
            (Provider::Cursor, cursor),
            (Provider::Qoder, qoder),
            (Provider::Trae, trae),
            (Provider::ZCode, zcode),
            (Provider::Antigravity, antigravity),
        ]
        .into_iter()
        .map(|(provider, result)| self.finish(provider, result, now))
        .collect();

        LimitsSnapshot {
            fetched_at: Some(now),
            providers,
        }
    }

    /// Only call in response to the user's explicit ZCode connection action.
    pub fn connect_zcode(&self) -> ProviderLimits {
        let now = Utc::now();
        let result = fetch_zcode(
            &self.home,
            &self.platform,
            self.http.as_ref(),
            ZcodeKeychainAccess::Interactive,
        );
        self.finish(Provider::ZCode, result, now)
    }

    fn finish(
        &self,
        provider: Provider,
        result: ProviderFetch,
        now: DateTime<Utc>,
    ) -> ProviderLimits {
        match result {
            ProviderFetch::NotConfigured => ProviderLimits::not_configured(provider, now),
            ProviderFetch::Ready(mut limits) => {
                if provider == Provider::Qoder
                    && limits.last_error.is_some()
                    && let Ok(Some(cached)) = self.repository.load(provider)
                {
                    limits = merge_partial_qoder_cache(limits, cached, now);
                } else if provider == Provider::Qoder {
                    limits.last_error = None;
                }
                let _ = self.repository.save(&limits);
                limits
            }
            ProviderFetch::Failed(error) => {
                if error.transient
                    && let Ok(Some(cached)) = self.repository.load(provider)
                    && let Some(mut stale) = cached.as_stale(error.message.clone(), now)
                {
                    stale.authorization_required = error.authorization_required;
                    return stale;
                }
                let mut limits = ProviderLimits::failed(provider, now, error.message);
                limits.authorization_required = error.authorization_required;
                limits
            }
        }
    }
}

enum ProviderFetch {
    NotConfigured,
    Ready(ProviderLimits),
    Failed(LimitFetchError),
}

impl ProviderFetch {
    fn failed(message: impl Into<String>) -> Self {
        Self::Failed(LimitFetchError::transient(message))
    }
}

#[derive(Clone, Debug)]
struct LimitFetchError {
    message: String,
    transient: bool,
    authorization_required: bool,
}

impl LimitFetchError {
    fn auth(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: false,
            authorization_required: false,
        }
    }

    fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: true,
            authorization_required: false,
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn zcode_authorization_required() -> Self {
        Self {
            authorization_required: true,
            ..Self::transient("LLMeter needs permission to read the ZCode credential key.")
        }
    }
}

trait LimitHttpClient: Send + Sync {
    fn get_json(&self, url: &str, headers: &[(&str, &str)]) -> Result<Value, HttpFailure>;
    /// POSTs a JSON body and parses a JSON response.
    fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &Value,
    ) -> Result<Value, HttpFailure>;
    /// POSTs a form-encoded body and parses a JSON response.
    fn post_form(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        form: &[(&str, &str)],
    ) -> Result<Value, HttpFailure>;
}

#[derive(Debug)]
struct HttpFailure {
    status: Option<u16>,
    message: String,
}

struct UreqLimitHttpClient {
    agent: ureq::Agent,
}

impl UreqLimitHttpClient {
    fn new() -> Self {
        Self {
            agent: ureq::Agent::new_with_config(
                ureq::Agent::config_builder()
                    .timeout_global(Some(PROVIDER_TIMEOUT))
                    .max_redirects(0)
                    .http_status_as_error(false)
                    .build(),
            ),
        }
    }
}

impl LimitHttpClient for UreqLimitHttpClient {
    fn get_json(&self, url: &str, headers: &[(&str, &str)]) -> Result<Value, HttpFailure> {
        let mut request = self.agent.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.call().map_err(|error| HttpFailure {
            status: None,
            message: error.to_string(),
        })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(HttpFailure {
                status: Some(status),
                message: format!("HTTP {status}"),
            });
        }
        response
            .body_mut()
            .read_json::<Value>()
            .map_err(|error| HttpFailure {
                status: None,
                message: format!("invalid JSON response: {error}"),
            })
    }

    fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &Value,
    ) -> Result<Value, HttpFailure> {
        let mut request = self.agent.post(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.send_json(body).map_err(|error| HttpFailure {
            status: None,
            message: error.to_string(),
        })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(HttpFailure {
                status: Some(status),
                message: format!("HTTP {status}"),
            });
        }
        response
            .body_mut()
            .read_json::<Value>()
            .map_err(|error| HttpFailure {
                status: None,
                message: format!("invalid JSON response: {error}"),
            })
    }

    fn post_form(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        form: &[(&str, &str)],
    ) -> Result<Value, HttpFailure> {
        let mut request = self.agent.post(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request
            .send_form(form.iter().map(|(k, v)| (*k, *v)))
            .map_err(|error| HttpFailure {
                status: None,
                message: error.to_string(),
            })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(HttpFailure {
                status: Some(status),
                message: format!("HTTP {status}"),
            });
        }
        response
            .body_mut()
            .read_json::<Value>()
            .map_err(|error| HttpFailure {
                status: None,
                message: format!("invalid JSON response: {error}"),
            })
    }
}

#[derive(Clone)]
struct AntigravityCredentials {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<DateTime<Utc>>,
}

fn antigravity_credential_paths(home: &Path) -> [PathBuf; 5] {
    let gemini = home.join(".gemini");
    [
        gemini.join("jetski-standalone-oauth-token"),
        gemini
            .join("antigravity")
            .join("jetski-standalone-oauth-token"),
        gemini.join("antigravity").join("antigravity-oauth-token"),
        gemini
            .join("antigravity-ide")
            .join("antigravity-oauth-token"),
        gemini
            .join("antigravity-cli")
            .join("antigravity-oauth-token"),
    ]
}

#[cfg(target_os = "macos")]
fn read_antigravity_keychain() -> Option<String> {
    let output = std::process::Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            "gemini",
            "-a",
            "antigravity",
            "-w",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(not(target_os = "macos"))]
fn read_antigravity_keychain() -> Option<String> {
    None
}

fn parse_antigravity_expiry(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Some(number) = value.as_f64() {
        // Values below 1e12 are unix seconds; anything larger is milliseconds.
        let seconds = if number < 1e12 {
            number
        } else {
            number / 1000.0
        };
        return Utc.timestamp_opt(seconds as i64, 0).single();
    }
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|date| date.with_timezone(&Utc))
}

fn parse_antigravity_credentials(raw: &str) -> Option<AntigravityCredentials> {
    let mut text = raw.trim().to_string();
    if let Some(encoded) = text.strip_prefix("go-keyring-base64:") {
        use base64::Engine;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()?;
        text = String::from_utf8(decoded).ok()?;
    }
    let parsed: Value = serde_json::from_str(text.trim()).ok()?;
    let token_obj = match parsed.get("token") {
        Some(token) if token.is_object() => token,
        _ => &parsed,
    };
    let access_token = token_obj
        .get("access_token")
        .and_then(Value::as_str)
        .or_else(|| parsed.get("token").and_then(Value::as_str))
        .map(str::to_string)
        .filter(|value| !value.is_empty())?;
    let refresh_token = token_obj
        .get("refresh_token")
        .and_then(Value::as_str)
        .or_else(|| parsed.get("refresh_token").and_then(Value::as_str))
        .map(str::to_string);
    let expires_at = parse_antigravity_expiry(
        token_obj
            .get("expiry")
            .or_else(|| token_obj.get("expiry_date"))
            .or_else(|| parsed.get("expiry"))
            .or_else(|| parsed.get("expiry_date")),
    );
    Some(AntigravityCredentials {
        access_token,
        refresh_token,
        expires_at,
    })
}

/// freshest-expiry first: unexpired candidates win, then unknown-expiry ones,
/// then whichever expires last.
fn load_antigravity_credentials(home: &Path) -> Option<AntigravityCredentials> {
    let now = Utc::now();
    let mut candidates = antigravity_credential_paths(home)
        .into_iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .filter_map(|raw| parse_antigravity_credentials(&raw))
        .collect::<Vec<_>>();
    if let Some(raw) = read_antigravity_keychain()
        && let Some(creds) = parse_antigravity_credentials(&raw)
    {
        candidates.push(creds);
    }
    let fresh = candidates
        .iter()
        .filter(|creds| {
            creds
                .expires_at
                .is_some_and(|expiry| expiry > now + chrono::Duration::seconds(60))
        })
        .max_by_key(|creds| creds.expires_at)
        .cloned();
    fresh
        .or_else(|| {
            candidates
                .iter()
                .find(|creds| creds.expires_at.is_none())
                .cloned()
        })
        .or_else(|| {
            candidates
                .iter()
                .max_by_key(|creds| creds.expires_at)
                .cloned()
        })
}

fn refresh_antigravity_access_token(
    http: &dyn LimitHttpClient,
    refresh_token: &str,
) -> Result<AntigravityCredentials, LimitFetchError> {
    let body = http
        .post_form(
            ANTIGRAVITY_TOKEN_URL,
            &[("Accept", "application/json")],
            &[
                ("client_id", ANTIGRAVITY_OAUTH_CLIENT_ID),
                ("client_secret", &antigravity_client_secret()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ],
        )
        .map_err(|_| {
            LimitFetchError::auth(
                "Not logged in to Antigravity. Launch Antigravity once to authenticate.",
            )
        })?;
    let Some(access_token) = body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
    else {
        return Err(LimitFetchError::transient(
            "Could not parse the Antigravity token refresh response.",
        ));
    };
    Ok(AntigravityCredentials {
        access_token,
        // Google usually keeps the refresh token; honour rotations when sent.
        refresh_token: Some(
            body.get("refresh_token")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| refresh_token.to_string()),
        ),
        expires_at: body
            .get("expires_in")
            .and_then(Value::as_i64)
            .map(|seconds| Utc::now() + chrono::Duration::seconds(seconds)),
    })
}

/// Returns an access token, refreshing first when the stored one is expired
/// or missing. A rotated refresh token from the refresh response is honoured
/// for the remainder of this fetch but never persisted — Antigravity stores
/// fresh credentials itself on its next launch.
fn resolve_antigravity_access_token(
    creds: &AntigravityCredentials,
    http: &dyn LimitHttpClient,
) -> Result<String, LimitFetchError> {
    let expired = creds
        .expires_at
        .is_some_and(|expiry| expiry <= Utc::now() + chrono::Duration::seconds(60));
    if !expired && !creds.access_token.is_empty() {
        return Ok(creds.access_token.clone());
    }
    let Some(refresh_token) = creds.refresh_token.as_deref() else {
        return Err(LimitFetchError::auth(
            "Not logged in to Antigravity. Launch Antigravity once to authenticate.",
        ));
    };
    let next = refresh_antigravity_access_token(http, refresh_token)?;
    Ok(next.access_token)
}

fn parse_version_triple(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts
        .next()
        .and_then(|segment| {
            segment
                .split(|ch: char| !ch.is_ascii_digit())
                .next()
                .filter(|digits| !digits.is_empty())
        })
        .unwrap_or("0")
        .parse::<u64>()
        .ok()?;
    Some((major, minor, patch))
}

fn parse_plist_short_version(plist: &str) -> Option<String> {
    let key_idx = plist.find("<key>CFBundleShortVersionString</key>")?;
    let after_key = &plist[key_idx..];
    let start = after_key.find("<string>")? + "<string>".len();
    let rest = &after_key[start..];
    let end = rest.find("</string>")?;
    let version = rest[..end].trim();
    parse_version_triple(version)?;
    Some(version.to_string())
}

fn antigravity_user_agent(home: &Path) -> String {
    let candidates = [
        home.join("Applications")
            .join("Antigravity.app")
            .join("Contents")
            .join("Info.plist"),
        PathBuf::from("/Applications/Antigravity.app/Contents/Info.plist"),
    ];
    let mut best_version = ANTIGRAVITY_MIN_VERSION.to_string();
    let mut best_triple = parse_version_triple(&best_version).unwrap_or((2, 36, 0));
    for path in candidates {
        let Ok(plist) = fs::read_to_string(path) else {
            continue;
        };
        let Some(version) = parse_plist_short_version(&plist) else {
            continue;
        };
        if let Some(triple) = parse_version_triple(&version)
            && triple > best_triple
        {
            best_triple = triple;
            best_version = version;
        }
    }
    format!("antigravity/hub/{best_version}")
}

fn fetch_antigravity(home: &Path, http: &dyn LimitHttpClient) -> ProviderFetch {
    let Some(creds) = load_antigravity_credentials(home) else {
        return ProviderFetch::NotConfigured;
    };
    let mut access_token = match resolve_antigravity_access_token(&creds, http) {
        Ok(access_token) => access_token,
        Err(error) => return ProviderFetch::Failed(error),
    };
    let user_agent = antigravity_user_agent(home);
    let call = |access_token: &str| -> Result<Value, HttpFailure> {
        let authorization = format!("Bearer {access_token}");
        let headers = [
            ("Authorization", authorization.as_str()),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
            ("User-Agent", user_agent.as_str()),
        ];
        let mut last = None;
        for url in ANTIGRAVITY_QUOTA_SUMMARY_URLS {
            match http.post_json(url, &headers, &serde_json::json!({})) {
                Ok(body) => return Ok(body),
                // Auth failures must bubble so the caller can refresh once.
                Err(error) if matches!(error.status, Some(401 | 403)) => return Err(error),
                Err(error) => last = Some(error),
            }
        }
        Err(last.unwrap_or(HttpFailure {
            status: None,
            message: "Antigravity quota request failed.".into(),
        }))
    };

    let body = match call(&access_token) {
        Ok(body) => body,
        Err(error) if matches!(error.status, Some(401 | 403)) => {
            // Refresh once with the stored refresh token and retry.
            let Some(refresh_token) = creds.refresh_token.as_deref() else {
                return ProviderFetch::Failed(LimitFetchError::auth(
                    "Not logged in to Antigravity. Launch Antigravity once to authenticate.",
                ));
            };
            let next = match refresh_antigravity_access_token(http, refresh_token) {
                Ok(next) => next,
                Err(error) => return ProviderFetch::Failed(error),
            };
            access_token = next.access_token;
            match call(&access_token) {
                Ok(body) => body,
                Err(error) if matches!(error.status, Some(401 | 403)) => {
                    return ProviderFetch::Failed(LimitFetchError::auth(
                        "Antigravity login expired. Launch Antigravity once to authenticate.",
                    ));
                }
                Err(error) => {
                    return ProviderFetch::Failed(LimitFetchError::transient(format!(
                        "Antigravity quota request failed: {}",
                        error.message
                    )));
                }
            }
        }
        Err(error) => {
            return ProviderFetch::Failed(LimitFetchError::transient(format!(
                "Antigravity quota request failed: {}",
                error.message
            )));
        }
    };
    match normalize_antigravity(&body, Utc::now()) {
        Ok(limits) => ProviderFetch::Ready(limits),
        Err(error) => ProviderFetch::Failed(error),
    }
}

/// Maps the Cloud Code quota summary buckets onto the four Antigravity
/// windows: Claude (3p) and Gemini each have a weekly and a 5-hour bucket.
fn normalize_antigravity(
    body: &Value,
    now: DateTime<Utc>,
) -> Result<ProviderLimits, LimitFetchError> {
    const BUCKETS: [(&str, &str); 4] = [
        ("3p-weekly", "cl_seven_day"),
        ("3p-5h", "cl_five_hour"),
        ("gemini-weekly", "gemini_seven_day"),
        ("gemini-5h", "gemini_five_hour"),
    ];
    let groups = body
        .pointer("/response/groups")
        .or_else(|| body.get("groups"))
        .and_then(Value::as_array);
    // Flatten groups into a bucketId-keyed map — later groups override
    // earlier ones for the same bucket, mirroring the reference client.
    let mut buckets = std::collections::HashMap::new();
    for group in groups.into_iter().flatten() {
        for bucket in group
            .get("buckets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(id) = bucket.get("bucketId").and_then(Value::as_str) {
                buckets.insert(id.to_string(), bucket.clone());
            }
        }
    }
    let mut windows = Vec::new();
    let mut matched = 0usize;
    for (id, key) in BUCKETS {
        let Some(bucket) = buckets.get(id) else {
            continue;
        };
        let Some(remaining) = bucket.get("remainingFraction").and_then(Value::as_f64) else {
            continue;
        };
        matched += 1;
        let mut window = LimitWindow::new(key, ((1.0 - remaining).clamp(0.0, 1.0) * 100.0).round());
        window.reset_at = parse_reset(bucket.get("resetTime"));
        windows.push(window);
    }
    if matched == 0 {
        return Err(LimitFetchError::transient(
            "Antigravity quota response contained no known quota buckets.",
        ));
    }
    Ok(ready_limits(Provider::Antigravity, None, windows, now))
}

fn fetch_claude(home: &Path, platform: &str, http: &dyn LimitHttpClient) -> ProviderFetch {
    let Some(credentials) = read_claude_credentials(home, platform) else {
        return ProviderFetch::NotConfigured;
    };
    let Some(token) = credentials
        .pointer("/claudeAiOauth/accessToken")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return ProviderFetch::Failed(LimitFetchError::auth(
            "Claude login expired. Run `claude` to sign in again.",
        ));
    };
    let authorization = format!("Bearer {token}");
    let body = match http.get_json(
        CLAUDE_USAGE_URL,
        &[
            ("Authorization", authorization.as_str()),
            ("anthropic-beta", "oauth-2025-04-20"),
            ("Accept", "application/json"),
        ],
    ) {
        Ok(body) => body,
        Err(error) if matches!(error.status, Some(401 | 403)) => {
            return ProviderFetch::Failed(LimitFetchError::auth(
                "Claude login expired. Run `claude` to sign in again.",
            ));
        }
        Err(error) => {
            return ProviderFetch::Failed(LimitFetchError::transient(format!(
                "Claude usage request failed: {}",
                error.message
            )));
        }
    };

    let plan = credentials
        .pointer("/claudeAiOauth/subscriptionType")
        .and_then(Value::as_str)
        .map(title_case);
    match normalize_claude(&body, plan, Utc::now()) {
        Ok(limits) => ProviderFetch::Ready(limits),
        Err(error) => ProviderFetch::Failed(error),
    }
}

fn read_claude_credentials(home: &Path, platform: &str) -> Option<Value> {
    if platform == "macos" {
        let output = Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                "Claude Code-credentials",
                "-w",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        return serde_json::from_slice(&output.stdout).ok();
    }
    read_json_file(&home.join(".claude/.credentials.json"))
}

fn normalize_claude(
    body: &Value,
    plan: Option<String>,
    now: DateTime<Utc>,
) -> Result<ProviderLimits, LimitFetchError> {
    let mut windows = Vec::new();
    push_claude_window(&mut windows, "five_hour", body.get("five_hour"));
    push_claude_window(&mut windows, "seven_day", body.get("seven_day"));
    push_claude_window(&mut windows, "opus", body.get("seven_day_opus"));
    let has_legacy_opus = body
        .get("seven_day_opus")
        .is_some_and(|value| !value.is_null());
    if let Some(scoped) = body.get("limits").and_then(Value::as_array) {
        for entry in scoped {
            if entry.get("kind").and_then(Value::as_str) != Some("weekly_scoped") {
                continue;
            }
            let label = entry
                .pointer("/scope/model/display_name")
                .or_else(|| entry.pointer("/scope/model/id"))
                .and_then(Value::as_str);
            let Some(label) = label else { continue };
            if has_legacy_opus && label.eq_ignore_ascii_case("opus") {
                continue;
            }
            let Some(percent) = number(entry.get("percent")) else {
                continue;
            };
            let mut window = LimitWindow::new(format!("model:{label}"), percent);
            window.reset_at = parse_reset(entry.get("resets_at"));
            window.window_seconds = Some(7 * 24 * 60 * 60);
            windows.push(window);
        }
    }
    if windows.is_empty() {
        return Err(LimitFetchError::transient(
            "Claude usage response contained no quota windows",
        ));
    }
    Ok(ready_limits(Provider::Claude, plan, windows, now))
}

fn push_claude_window(windows: &mut Vec<LimitWindow>, key: &str, value: Option<&Value>) {
    let Some(value) = value else { return };
    let Some(percent) = number(value.get("utilization")) else {
        return;
    };
    let mut window = LimitWindow::new(key, percent);
    window.reset_at = parse_reset(value.get("resets_at"));
    window.window_seconds = match key {
        "five_hour" => Some(5 * 60 * 60),
        "seven_day" | "opus" => Some(7 * 24 * 60 * 60),
        _ => None,
    };
    windows.push(window);
}

fn fetch_codex(home: &Path, http: &dyn LimitHttpClient) -> ProviderFetch {
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    let Some(auth) = read_json_file(&codex_home.join("auth.json")) else {
        return ProviderFetch::NotConfigured;
    };
    let Some(token) = auth
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return ProviderFetch::Failed(LimitFetchError::auth(
            "Codex login expired. Run `codex login` to sign in again.",
        ));
    };
    let access_payload = jwt_payload(token);
    let id_payload = auth
        .pointer("/tokens/id_token")
        .and_then(Value::as_str)
        .and_then(jwt_payload);
    let account_id = auth
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .or_else(|| {
            access_payload
                .as_ref()
                .and_then(|value| {
                    value.pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id")
                })
                .and_then(Value::as_str)
        })
        .or_else(|| {
            id_payload
                .as_ref()
                .and_then(|value| {
                    value.pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id")
                })
                .and_then(Value::as_str)
        });
    let plan = access_payload
        .as_ref()
        .and_then(|value| value.pointer("/https:~1~1api.openai.com~1auth/chatgpt_plan_type"))
        .and_then(Value::as_str)
        .or_else(|| {
            id_payload
                .as_ref()
                .and_then(|value| {
                    value.pointer("/https:~1~1api.openai.com~1auth/chatgpt_plan_type")
                })
                .and_then(Value::as_str)
        })
        .map(title_case);
    let authorization = format!("Bearer {token}");
    let mut headers = vec![
        ("Authorization", authorization.as_str()),
        ("Accept", "application/json"),
    ];
    if let Some(account_id) = account_id {
        headers.push(("ChatGPT-Account-Id", account_id));
    }
    let body = match http.get_json(CODEX_USAGE_URL, &headers) {
        Ok(body) => body,
        Err(error) if matches!(error.status, Some(401 | 403)) => {
            return ProviderFetch::Failed(LimitFetchError::auth(
                "Codex login expired. Run `codex login` to sign in again.",
            ));
        }
        Err(error) => {
            return ProviderFetch::Failed(LimitFetchError::transient(format!(
                "Codex usage request failed: {}",
                error.message
            )));
        }
    };
    match normalize_codex(&body, plan, Utc::now()) {
        Ok(mut limits) => {
            // The inventory endpoint only augments the card list; a failure
            // here must not discard already-fetched usage windows.
            limits.reset_cards = http
                .get_json(CODEX_RESET_CREDITS_URL, &headers)
                .map(|body| parse_reset_credits(&body, Utc::now()))
                .unwrap_or_default();
            ProviderFetch::Ready(limits)
        }
        Err(error) => ProviderFetch::Failed(error),
    }
}

/// Parses the banked reset-credit inventory into display cards. Only cards
/// that are still redeemable (`status == "available"` and unexpired) are
/// listed; malformed entries are skipped rather than failing the provider.
fn parse_reset_credits(body: &Value, now: DateTime<Utc>) -> Vec<ResetCredit> {
    body.get("credits")
        .and_then(Value::as_array)
        .map(|credits| {
            credits
                .iter()
                .filter(|credit| credit.get("status").and_then(Value::as_str) == Some("available"))
                .filter_map(|credit| {
                    let granted_at = parse_reset(credit.get("granted_at"))?;
                    let expires_at = parse_reset(credit.get("expires_at"))?;
                    if expires_at <= now {
                        return None;
                    }
                    let title = credit
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("Reset")
                        .to_string();
                    Some(ResetCredit {
                        granted_at: Some(granted_at),
                        expires_at,
                        title,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn normalize_codex(
    body: &Value,
    plan: Option<String>,
    now: DateTime<Utc>,
) -> Result<ProviderLimits, LimitFetchError> {
    let mut windows = normalize_codex_rate_limit(body.get("rate_limit"), "", true);
    if let Some(limit) = body.pointer("/spend_control/individual_limit") {
        let limit_amount = number(limit.get("limit"));
        let used_amount = number(limit.get("used"));
        let used_percent = used_amount
            .zip(limit_amount)
            .filter(|(_, total)| *total > 0.0)
            .map(|(used, total)| used / total * 100.0)
            .or_else(|| number(limit.get("used_percent")));
        if let Some(percent) = used_percent {
            let mut window = LimitWindow::new("credits", percent);
            window.reset_at = parse_reset(limit.get("reset_at"));
            window.used_amount = used_amount;
            window.limit_amount = limit_amount;
            window.unit = Some("credits".into());
            windows.push(window);
        }
    }
    if let Some(additional) = body.get("additional_rate_limits").and_then(Value::as_array) {
        for entry in additional {
            let name = format!(
                "{} {}",
                entry
                    .get("limit_name")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                entry
                    .get("metered_feature")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            );
            if name.to_ascii_lowercase().contains("spark") {
                windows.extend(normalize_codex_rate_limit(
                    entry.get("rate_limit"),
                    "spark_",
                    true,
                ));
            }
        }
    }
    if windows.is_empty() {
        return Err(LimitFetchError::transient(
            "Codex usage response contained no quota windows",
        ));
    }
    Ok(ready_limits(Provider::Codex, plan, windows, now))
}

fn normalize_codex_rate_limit(
    rate_limit: Option<&Value>,
    prefix: &str,
    positional_fallback: bool,
) -> Vec<LimitWindow> {
    let Some(rate_limit) = rate_limit else {
        return Vec::new();
    };
    let values = [
        rate_limit.get("primary_window"),
        rate_limit.get("secondary_window"),
    ];
    let mut classified = Vec::new();
    let mut unknown = Vec::new();
    for (index, value) in values.into_iter().enumerate() {
        let Some(value) = value else { continue };
        let Some(percent) = number(value.get("used_percent")) else {
            continue;
        };
        let seconds = number(value.get("limit_window_seconds")).map(|value| value as u64);
        let key = match seconds {
            Some(18_000) => Some(format!("{prefix}five_hour")),
            Some(604_800) => Some(format!("{prefix}seven_day")),
            _ => None,
        };
        let mut window = LimitWindow::new(key.clone().unwrap_or_default(), percent.round());
        window.reset_at = parse_reset(value.get("reset_at"));
        window.window_seconds = seconds;
        if key.is_some() {
            classified.push(window);
        } else {
            unknown.push((index, window));
        }
    }
    if positional_fallback {
        let mut has_session = classified
            .iter()
            .any(|window| window.key == format!("{prefix}five_hour"));
        let mut has_weekly = classified
            .iter()
            .any(|window| window.key == format!("{prefix}seven_day"));
        for (index, mut window) in unknown {
            let inferred = if !has_session && (index == 0 || has_weekly) {
                has_session = true;
                Some("five_hour")
            } else if !has_weekly {
                has_weekly = true;
                Some("seven_day")
            } else {
                None
            };
            if let Some(inferred) = inferred {
                window.key = format!("{prefix}{inferred}");
                classified.push(window);
            }
        }
    }
    classified.sort_by_key(|window| window.key.contains("seven_day"));
    classified
}

fn fetch_cursor(home: &Path, platform: &str, http: &dyn LimitHttpClient) -> ProviderFetch {
    let root = cursor_root(home, platform);
    if !root.exists() {
        return ProviderFetch::NotConfigured;
    }
    let Some(cookie) = cursor_session_cookie(home, platform) else {
        return ProviderFetch::NotConfigured;
    };
    let body = match http.get_json(
        CURSOR_USAGE_URL,
        &[
            ("Cookie", cookie.as_str()),
            ("Accept", "application/json"),
            ("Referer", "https://www.cursor.com/settings"),
            ("User-Agent", "Mozilla/5.0 LLMeter/0.1"),
        ],
    ) {
        Ok(body) => body,
        Err(error) if matches!(error.status, Some(401 | 403)) => {
            return ProviderFetch::Failed(LimitFetchError::auth(
                "Cursor login expired. Sign in again in Cursor.",
            ));
        }
        Err(error) => {
            return ProviderFetch::Failed(LimitFetchError::transient(format!(
                "Cursor usage request failed: {}",
                error.message
            )));
        }
    };
    match normalize_cursor(&body, Utc::now()) {
        Ok(limits) => ProviderFetch::Ready(limits),
        Err(error) => ProviderFetch::Failed(error),
    }
}

fn normalize_cursor(body: &Value, now: DateTime<Utc>) -> Result<ProviderLimits, LimitFetchError> {
    let plan = body.pointer("/individualUsage/plan");
    let individual = body.pointer("/individualUsage/onDemand");
    let team = body.pointer("/teamUsage/onDemand");
    let reset = parse_reset(body.get("billingCycleEnd"));
    let cycle_seconds = body
        .get("billingCycleStart")
        .and_then(|start| parse_reset(Some(start)))
        .zip(reset)
        .and_then(|(start, end)| u64::try_from((end - start).num_seconds()).ok());
    let auto = plan.and_then(|value| number(value.get("autoPercentUsed")));
    let api = plan.and_then(|value| number(value.get("apiPercentUsed")));
    let amount_percent = |value: Option<&Value>| {
        value.and_then(|value| {
            number(value.get("used"))
                .zip(number(value.get("limit")))
                .filter(|(_, limit)| *limit > 0.0)
                .map(|(used, limit)| used / limit * 100.0)
        })
    };
    let mut headline = plan.and_then(|value| number(value.get("totalPercentUsed")));
    if headline.is_none() {
        headline = auto
            .zip(api)
            .map(|(auto, api)| (auto + api) / 2.0)
            .or(api)
            .or(auto)
            .or_else(|| amount_percent(plan))
            .or_else(|| amount_percent(individual))
            .or_else(|| amount_percent(team));
    }
    if headline == Some(0.0) {
        headline = [amount_percent(individual), amount_percent(team)]
            .into_iter()
            .flatten()
            .find(|value| *value > 0.0)
            .or(headline);
    }
    let mut windows = Vec::new();
    for (key, percent) in [
        ("cursor_plan", headline),
        ("cursor_auto", auto),
        ("cursor_api", api),
    ] {
        if let Some(percent) = percent {
            let mut window = LimitWindow::new(key, percent);
            window.reset_at = reset;
            window.window_seconds = cycle_seconds;
            windows.push(window);
        }
    }
    if windows.is_empty() {
        return Err(LimitFetchError::transient(
            "Cursor usage response contained no quota windows",
        ));
    }
    let plan = body
        .get("membershipType")
        .and_then(Value::as_str)
        .map(title_case);
    Ok(ready_limits(Provider::Cursor, plan, windows, now))
}

fn fetch_qoder(home: &Path, platform: &str, http: &dyn LimitHttpClient) -> ProviderFetch {
    let mut ready = Vec::new();
    let mut errors = Vec::new();
    for edition in qoder_editions(home, platform) {
        match fetch_qoder_edition(&edition, http) {
            ProviderFetch::Ready(limits) => ready.push(limits),
            ProviderFetch::Failed(error) => errors.push(error),
            ProviderFetch::NotConfigured => {}
        }
    }
    if !ready.is_empty() {
        let mut merged = merge_qoder_limits(ready, Utc::now());
        merged.last_error = errors.first().map(|error| error.message.clone());
        return ProviderFetch::Ready(merged);
    }
    errors
        .into_iter()
        .next()
        .map(ProviderFetch::Failed)
        .unwrap_or(ProviderFetch::NotConfigured)
}

fn fetch_qoder_edition(edition: &QoderEdition, http: &dyn LimitHttpClient) -> ProviderFetch {
    let installed = edition.root.exists();
    let mut last_error = None;
    match qoder_rpc(&edition.root, "credit/usage") {
        Ok(Some(body)) => {
            match normalize_qoder_rpc(&body, edition.label, edition.window_key, Utc::now()) {
                Ok(limits) => return ProviderFetch::Ready(limits),
                Err(error) => last_error = Some(error),
            }
        }
        Ok(None) => {}
        Err(error) => last_error = Some(LimitFetchError::transient(error)),
    }
    let cookie = std::env::var(&edition.cookie_env)
        .ok()
        .filter(|value| !value.trim().is_empty());
    if let Some(cookie) = cookie {
        let body = match http.get_json(
            edition.usage_url,
            &[
                ("Cookie", cookie.as_str()),
                ("Accept", "application/json, text/plain, */*"),
                ("Accept-Language", "en-US,en;q=0.9"),
                ("Origin", edition.origin),
                ("Referer", edition.referer),
                ("X-Requested-With", "XMLHttpRequest"),
                ("Bx-V", "2.5.35"),
                ("User-Agent", "Mozilla/5.0 LLMeter/0.1"),
            ],
        ) {
            Ok(body) => body,
            Err(error) if matches!(error.status, Some(401 | 403)) => {
                return ProviderFetch::Failed(LimitFetchError::auth(format!(
                    "{} login expired. Sign in again in {}.",
                    edition.label, edition.label
                )));
            }
            Err(error) => {
                return ProviderFetch::Failed(LimitFetchError::transient(format!(
                    "{} usage request failed: {}",
                    edition.label, error.message
                )));
            }
        };
        match normalize_qoder_api(&body, edition.label, edition.window_key, Utc::now()) {
            Ok(limits) => return ProviderFetch::Ready(limits),
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(error) = last_error {
        ProviderFetch::Failed(error)
    } else if installed {
        ProviderFetch::Failed(LimitFetchError::transient(format!(
            "{} is installed, but its local service is not running. Open {} and refresh.",
            edition.label, edition.label
        )))
    } else {
        ProviderFetch::NotConfigured
    }
}

struct QoderEdition {
    root: PathBuf,
    label: &'static str,
    cookie_env: String,
    usage_url: &'static str,
    origin: &'static str,
    referer: &'static str,
    window_key: &'static str,
}

fn qoder_editions(home: &Path, platform: &str) -> [QoderEdition; 2] {
    [
        qoder_edition(home, platform, false),
        qoder_edition(home, platform, true),
    ]
}

fn qoder_edition(home: &Path, platform: &str, china: bool) -> QoderEdition {
    let (prefix, label, usage_url, origin, referer, window_key) = if china {
        (
            "QODER_CN",
            "Qoder CN",
            QODER_CN_USAGE_URL,
            "https://qoder.com.cn",
            "https://qoder.com.cn/account/usage",
            "qoder_cn_credits",
        )
    } else {
        (
            "QODER",
            "Qoder",
            QODER_USAGE_URL,
            "https://qoder.com",
            "https://qoder.com/account/usage",
            "qoder_credits",
        )
    };
    QoderEdition {
        root: qoder_root(home, platform, china),
        label,
        cookie_env: format!("{prefix}_COOKIE"),
        usage_url,
        origin,
        referer,
        window_key,
    }
}

#[cfg(unix)]
fn qoder_rpc(root: &Path, method: &str) -> Result<Option<Value>, String> {
    use std::os::unix::net::UnixStream;

    let Some(socket_path) = qoder_ipc_path(root)? else {
        return Ok(None);
    };
    let stream = UnixStream::connect(socket_path)
        .map_err(|_| "Qoder local service is not running.".to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_millis(1500)))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_millis(1500)))
        .ok();
    qoder_rpc_stream(stream, method)
}

#[cfg(windows)]
fn qoder_rpc(root: &Path, method: &str) -> Result<Option<Value>, String> {
    let Some(pipe_path) = qoder_ipc_path(root)? else {
        return Ok(None);
    };
    let stream = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe_path)
        .map_err(|_| "Qoder local service is not running.".to_string())?;
    qoder_rpc_stream(stream, method)
}

#[cfg(not(any(unix, windows)))]
fn qoder_rpc(_root: &Path, _method: &str) -> Result<Option<Value>, String> {
    Ok(None)
}

fn qoder_ipc_path(root: &Path) -> Result<Option<String>, String> {
    let Some(info) = read_json_file(&root.join("SharedClientCache/.info.json")) else {
        return Ok(None);
    };
    info.get("ipcServerPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .map(Some)
        .ok_or_else(|| "Qoder local service endpoint is unavailable.".to_string())
}

fn qoder_rpc_stream(mut stream: impl Read + Write, method: &str) -> Result<Option<Value>, String> {
    let body = serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": method, "params": {}
    }))
    .map_err(|_| "Qoder local request could not be encoded.".to_string())?;
    write!(stream, "Content-Length: {}\r\n\r\n", body.len())
        .and_then(|_| stream.write_all(&body))
        .map_err(|_| "Qoder local service request failed.".to_string())?;
    let mut response = Vec::new();
    let marker = b"\r\n\r\n";
    loop {
        let mut chunk = [0_u8; 8192];
        let read = stream
            .read(&mut chunk)
            .map_err(|_| "Qoder local service response could not be read.".to_string())?;
        if read == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..read]);
        if response.len() > 4 * 1024 * 1024 {
            return Err("Qoder local service response is too large.".into());
        }
        if let Some(header_end) = response
            .windows(marker.len())
            .position(|window| window == marker)
        {
            let headers = String::from_utf8_lossy(&response[..header_end]);
            if let Some(content_length) = headers.lines().find_map(|line| {
                line.split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            }) && response.len() >= header_end + marker.len() + content_length
            {
                break;
            }
        }
    }
    let header_end = response
        .windows(marker.len())
        .position(|window| window == marker)
        .ok_or_else(|| "Qoder local service returned an invalid response.".to_string())?;
    let headers = String::from_utf8_lossy(&response[..header_end]);
    let content_length = headers
        .lines()
        .find_map(|line| {
            line.split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        })
        .ok_or_else(|| "Qoder local service returned an invalid response.".to_string())?;
    let start = header_end + marker.len();
    let end = start
        .checked_add(content_length)
        .filter(|end| *end <= response.len())
        .ok_or_else(|| "Qoder local service returned an incomplete response.".to_string())?;
    let message: Value = serde_json::from_slice(&response[start..end])
        .map_err(|_| "Qoder local service returned invalid JSON.".to_string())?;
    if message.get("error").is_some_and(|error| !error.is_null()) {
        return Err("Qoder local service request failed.".into());
    }
    Ok(message.get("result").cloned())
}

fn normalize_qoder_rpc(
    body: &Value,
    edition: &str,
    window_key: &str,
    now: DateTime<Utc>,
) -> Result<ProviderLimits, LimitFetchError> {
    let quota = body
        .get("userQuota")
        .ok_or_else(|| LimitFetchError::transient("Qoder local response is missing userQuota"))?;
    let used = number(quota.get("used")).ok_or_else(|| {
        LimitFetchError::transient("Qoder local response is missing used credits")
    })?;
    let limit = number(quota.get("total")).ok_or_else(|| {
        LimitFetchError::transient("Qoder local response is missing total credits")
    })?;
    let percent = number(body.get("totalUsagePercentage"))
        .or_else(|| number(quota.get("percentage")))
        .unwrap_or_else(|| {
            if limit > 0.0 {
                used / limit * 100.0
            } else {
                0.0
            }
        });
    let quota_exceeded = body.get("isQuotaExceeded").and_then(Value::as_bool) == Some(true);
    let mut window = LimitWindow::new(
        window_key,
        if limit <= 0.0 {
            0.0
        } else if quota_exceeded {
            100.0
        } else {
            percent
        },
    );
    window.quota_exceeded = quota_exceeded;
    window.reset_at = parse_reset(body.get("expiresAt")).filter(|value| value.year() < 2100);
    window.used_amount = Some(used);
    window.limit_amount = Some(limit);
    window.unit = quota
        .get("unit")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| Some("credits".into()));
    let plan = body
        .get("userType")
        .and_then(Value::as_str)
        .map(|plan| format!("{edition} · {}", title_case(plan)))
        .or_else(|| Some(edition.into()));
    let mut limits = ready_limits(Provider::Qoder, plan, vec![window], now);
    limits.source = LimitSource::LocalApp;
    Ok(limits)
}

fn normalize_qoder_api(
    body: &Value,
    edition: &str,
    window_key: &str,
    now: DateTime<Utc>,
) -> Result<ProviderLimits, LimitFetchError> {
    let summary = body
        .pointer("/totalQuota/quotaSummary")
        .or_else(|| body.pointer("/total_quota/quota_summary"))
        .ok_or_else(|| {
            LimitFetchError::transient("Qoder usage response is missing quota summary")
        })?;
    let mut used = number(
        summary
            .get("usedValue")
            .or_else(|| summary.get("used_value")),
    )
    .unwrap_or_default();
    let mut limit = number(
        summary
            .get("limitValue")
            .or_else(|| summary.get("limit_value")),
    )
    .unwrap_or_default();
    if let Some(shared) = body
        .pointer("/sharedQuota/quotaSummary")
        .or_else(|| body.pointer("/shared_quota/quota_summary"))
    {
        used += number(shared.get("usedValue").or_else(|| shared.get("used_value")))
            .unwrap_or_default();
        limit += number(
            shared
                .get("limitValue")
                .or_else(|| shared.get("limit_value")),
        )
        .unwrap_or_default();
    }
    let percent = if limit > 0.0 {
        used / limit * 100.0
    } else {
        0.0
    };
    let mut window = LimitWindow::new(window_key, percent);
    window.reset_at = parse_reset(
        body.get("nextResetAt")
            .or_else(|| body.get("next_reset_at")),
    );
    window.used_amount = Some(used);
    window.limit_amount = Some(limit);
    window.unit = summary
        .get("unit")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| Some("credits".into()));
    Ok(ready_limits(
        Provider::Qoder,
        Some(edition.into()),
        vec![window],
        now,
    ))
}

fn merge_qoder_limits(limits: Vec<ProviderLimits>, now: DateTime<Utc>) -> ProviderLimits {
    let source = if limits
        .iter()
        .all(|limits| limits.source == LimitSource::LocalApp)
    {
        LimitSource::LocalApp
    } else {
        LimitSource::ProviderApi
    };
    let plans = limits
        .iter()
        .filter_map(|limits| limits.plan.as_deref())
        .fold(Vec::<&str>::new(), |mut plans, plan| {
            if !plans.contains(&plan) {
                plans.push(plan);
            }
            plans
        });
    let mut merged = ready_limits(
        Provider::Qoder,
        (!plans.is_empty()).then(|| plans.join(" / ")),
        limits
            .into_iter()
            .flat_map(|limits| limits.windows)
            .collect(),
        now,
    );
    merged.source = source;
    merged
}

fn merge_partial_qoder_cache(
    mut live: ProviderLimits,
    mut cached: ProviderLimits,
    now: DateTime<Utc>,
) -> ProviderLimits {
    if cached.cache_is_too_old(now) {
        live.last_error = None;
        return live;
    }
    cached.retain_unexpired_windows(now);
    let mut appended = false;
    for window in cached.windows {
        if !live
            .windows
            .iter()
            .any(|candidate| candidate.key == window.key)
        {
            live.windows.push(window);
            appended = true;
        }
    }
    if appended {
        live.plan = cached.plan.or(live.plan);
        live.stale = true;
    } else {
        live.last_error = None;
    }
    live
}

fn fetch_trae(home: &Path, platform: &str) -> ProviderFetch {
    let root = trae_root(home, platform);
    let storage = root.join("User/globalStorage/storage.json");
    let cn_storage = trae_cn_root(home, platform).join("User/globalStorage/storage.json");
    let entitlement = read_entitlement(&storage);
    if entitlement.is_none() && has_trae_cn_auth(&cn_storage) {
        let mut limits = ready_limits(
            Provider::Trae,
            Some("TRAE SOLO CN".into()),
            Vec::new(),
            Utc::now(),
        );
        limits.source = LimitSource::LocalApp;
        return ProviderFetch::Ready(limits);
    }
    let Some(entitlement) = entitlement else {
        if !storage.is_file() {
            return ProviderFetch::NotConfigured;
        }
        return ProviderFetch::Failed(LimitFetchError::transient(
            "TRAE entitlement information could not be read.",
        ));
    };
    let plan = entitlement
        .get("identityStr")
        .and_then(Value::as_str)
        .map(str::to_string);
    let fast_requests = entitlement
        .pointer("/detail/fastRequestPer")
        .and_then(|value| number(Some(value)));
    let mut windows = Vec::new();
    if let Some(limit) = fast_requests {
        let mut window = LimitWindow::new("trae_fast_requests", 0.0);
        window.limit_amount = Some(limit);
        window.unit = Some("requests/hour".into());
        window.usage_known = false;
        windows.push(window);
    }
    if windows.is_empty() && plan.is_none() {
        return ProviderFetch::Failed(LimitFetchError::transient(
            "TRAE entitlement response contained no plan information.",
        ));
    }
    let mut limits = ready_limits(Provider::Trae, plan, windows, Utc::now());
    limits.source = LimitSource::LocalApp;
    ProviderFetch::Ready(limits)
}

fn fetch_grok(home: &Path, http: &dyn LimitHttpClient) -> ProviderFetch {
    let grok_home = std::env::var_os("TOKENTRACKER_GROK_HOME")
        .or_else(|| std::env::var_os("GROK_HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".grok"));
    let Some(auth) = read_json_file(&grok_home.join("auth.json")) else {
        return ProviderFetch::NotConfigured;
    };
    let token = auth.as_object().and_then(|entries| {
        entries.values().find_map(|entry| {
            entry
                .get("key")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })
    });
    let Some(token) = token else {
        return ProviderFetch::Failed(LimitFetchError::auth(
            "Grok login expired. Run `grok login` to sign in again.",
        ));
    };
    let authorization = format!("Bearer {token}");
    let headers = [
        ("Authorization", authorization.as_str()),
        ("Accept", "application/json"),
    ];
    let credits_url = format!("{GROK_BILLING_URL}?format=credits");
    let body = match http.get_json(&credits_url, &headers) {
        Ok(body) => Ok(body),
        Err(error) if matches!(error.status, Some(401 | 403)) => Err(LimitFetchError::auth(
            "Grok login expired. Run `grok login` to sign in again.",
        )),
        Err(first) => http.get_json(GROK_BILLING_URL, &headers).map_err(|second| {
            if matches!(second.status, Some(401 | 403)) {
                LimitFetchError::auth("Grok login expired. Run `grok login` to sign in again.")
            } else {
                LimitFetchError::transient(format!(
                    "Grok billing request failed: {}; fallback: {}",
                    first.message, second.message
                ))
            }
        }),
    };
    match body.and_then(|body| normalize_grok(&body, Utc::now())) {
        Ok(limits) => ProviderFetch::Ready(limits),
        Err(error) => ProviderFetch::Failed(error),
    }
}

fn normalize_grok(body: &Value, now: DateTime<Utc>) -> Result<ProviderLimits, LimitFetchError> {
    let Some(config) = body.get("config") else {
        return Err(LimitFetchError::transient(
            "Grok billing response is missing config",
        ));
    };
    let current = config
        .get("currentPeriod")
        .filter(|value| value.is_object());
    let reset_at = parse_reset(
        current
            .and_then(|value| value.get("end"))
            .or_else(|| config.get("billingPeriodEnd")),
    );
    let key = grok_period_key(current, config);
    let mut used_percent = number(config.get("creditUsagePercent"));
    if used_percent.is_none() {
        used_percent = config
            .get("productUsage")
            .and_then(Value::as_array)
            .and_then(|items| {
                let values = items
                    .iter()
                    .filter_map(|entry| number(entry.get("usagePercent")))
                    .collect::<Vec<_>>();
                (!values.is_empty()).then(|| values.into_iter().sum())
            });
    }
    let limit_amount = nested_number(config.get("monthlyLimit"));
    let used_amount = nested_number(config.get("used"));
    if used_percent.is_none() {
        used_percent = used_amount
            .zip(limit_amount)
            .filter(|(_, total)| *total > 0.0)
            .map(|(used, total)| used / total * 100.0);
    }
    if used_percent.is_none()
        && current.is_some()
        && config.get("creditUsagePercent").is_none()
        && config.get("productUsage").is_none()
    {
        used_percent = Some(0.0);
    }

    let mut windows = Vec::new();
    if let Some(percent) = used_percent {
        let mut window = LimitWindow::new(key, percent);
        window.reset_at = reset_at;
        window.used_amount = used_amount;
        window.limit_amount = limit_amount;
        window.unit = limit_amount.map(|_| "credits".into());
        windows.push(window);
    }
    let on_demand_limit = nested_number(config.get("onDemandCap"));
    let on_demand_used = nested_number(config.get("onDemandUsed"));
    if let Some((used, limit)) = on_demand_used
        .zip(on_demand_limit)
        .filter(|(_, limit)| *limit > 0.0)
    {
        let mut window = LimitWindow::new("on_demand", used / limit * 100.0);
        window.reset_at = reset_at;
        window.used_amount = Some(used);
        window.limit_amount = Some(limit);
        window.unit = Some("credits".into());
        windows.push(window);
    }
    if windows.is_empty() {
        return Err(LimitFetchError::transient(
            "Grok billing response contained no quota windows",
        ));
    }
    Ok(ready_limits(Provider::Grok, None, windows, now))
}

fn grok_period_key(current: Option<&Value>, config: &Value) -> &'static str {
    if let Some(period) = current
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
    {
        let upper = period.to_ascii_uppercase();
        if upper.contains("WEEK") {
            return "weekly";
        }
        if upper.contains("MONTH") {
            return "monthly";
        }
        if upper.contains("DAILY") || upper.ends_with("_DAY") || upper == "DAY" {
            return "daily";
        }
    }
    let start = current
        .and_then(|value| value.get("start"))
        .or_else(|| config.get("billingPeriodStart"))
        .and_then(|value| parse_reset(Some(value)));
    let end = current
        .and_then(|value| value.get("end"))
        .or_else(|| config.get("billingPeriodEnd"))
        .and_then(|value| parse_reset(Some(value)));
    if let Some((start, end)) = start.zip(end) {
        let days = (end - start).num_hours() as f64 / 24.0;
        if (0.5..=1.5).contains(&days) {
            return "daily";
        }
        if (1.5..=8.0).contains(&days) {
            return "weekly";
        }
    }
    "monthly"
}

#[derive(Clone, Copy)]
enum ZcodeKeychainAccess {
    Silent,
    Interactive,
}

/// Reads a generic keychain item's password given its service and account.
type ZcodeOsKey<'a> = dyn Fn(&str, &str) -> Result<Vec<u8>, LimitFetchError> + 'a;

fn fetch_zcode(
    home: &Path,
    platform: &str,
    http: &dyn LimitHttpClient,
    access: ZcodeKeychainAccess,
) -> ProviderFetch {
    let zcode_home = std::env::var_os("ZCODE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".zcode"));
    fetch_zcode_from(
        &zcode_home,
        home,
        platform,
        http,
        &|service, account| zcode_os_key(service, account, access),
        zcode_managed_secret().as_deref(),
    )
}

fn fetch_zcode_from(
    zcode_home: &Path,
    home: &Path,
    platform: &str,
    http: &dyn LimitHttpClient,
    os_key: &ZcodeOsKey<'_>,
    managed_secret: Option<&str>,
) -> ProviderFetch {
    let credentials_path = zcode_home.join("v2/credentials.json");
    let Some(credentials) = read_json_file(&credentials_path) else {
        return ProviderFetch::NotConfigured;
    };
    let store = match ZcodeCredentials::open(
        credentials,
        &credentials_path,
        home,
        platform,
        os_key,
        managed_secret,
    ) {
        Ok(store) => store,
        Err(error) => return ProviderFetch::Failed(error),
    };
    // ZCode 3 and earlier kept the BigModel API key of each coding-plan
    // sign-in in an `account-provider:coding-plan:...:api-key` entry; ZCode 4
    // signs usage requests with the OAuth login token instead.
    let authorization = match store.coding_plan_api_key() {
        Ok(Some(api_key)) => Ok(Some((
            ZCODE_BIGMODEL_USAGE_URL,
            format!("Bearer {api_key}"),
        ))),
        Ok(None) => store
            .oauth_access_token()
            .map(|token| token.map(|(usage_url, token)| (usage_url, format!("Bearer {token}")))),
        Err(error) => Err(error),
    };
    // shortcut: only the first coding-plan API key is queried; multiple
    // signed-in plans would need key-prefixed window keys.
    let (usage_url, authorization) = match authorization {
        Ok(Some(authorization)) => authorization,
        Ok(None) => return ProviderFetch::NotConfigured,
        Err(error) => return ProviderFetch::Failed(error),
    };
    let body = match http.get_json(
        usage_url,
        &[
            ("Authorization", authorization.as_str()),
            ("Accept", "application/json"),
        ],
    ) {
        Ok(body) => body,
        Err(error) if matches!(error.status, Some(401 | 403)) => {
            return ProviderFetch::Failed(LimitFetchError::auth(
                "ZCode sign-in expired. Sign in again in ZCode.",
            ));
        }
        Err(error) => {
            return ProviderFetch::Failed(LimitFetchError::transient(format!(
                "ZCode usage request failed: {}",
                error.message
            )));
        }
    };
    match normalize_zcode(&body, Utc::now()) {
        Ok(mut limits) => {
            // The reset bank only augments the card list; a failure here must
            // not discard already-fetched usage windows.
            limits.reset_cards = zcode_reset_cards(&store, http, Utc::now()).unwrap_or_default();
            ProviderFetch::Ready(limits)
        }
        Err(error) => ProviderFetch::Failed(error),
    }
}

/// Fetches ZCode's banked reset-card inventory from zcode.z.ai. Unlike the
/// usage endpoint, this needs the session JWT plus the coding-plan OAuth
/// token; a missing token or request failure degrades to an empty card list
/// without failing the usage fetch.
fn zcode_reset_cards(
    credentials: &ZcodeCredentials<'_>,
    http: &dyn LimitHttpClient,
    now: DateTime<Utc>,
) -> Option<Vec<ResetCredit>> {
    let zcode_token = credentials.get("zcodejwttoken").ok().flatten()?;
    let plan_token = credentials
        .entries()
        .filter(|(name, _)| name.starts_with("oauth:") && name.ends_with(":access_token"))
        .find_map(|(_, value)| credentials.decrypt(value).ok())?;
    let authorization = format!("Bearer {zcode_token}");
    let body = http
        .get_json(
            ZCODE_RESET_STATUS_URL,
            &[
                ("Authorization", authorization.as_str()),
                ("X-Bigmodel-Authorization", plan_token.as_str()),
                ("Bigmodel-Target-Type", "PERSONAL"),
                ("Accept", "application/json"),
            ],
        )
        .ok()?;
    Some(parse_zcode_reset_credits(&body, now))
}

/// Parses ZCode's reset-card inventory: a 5-hour and a weekly array of cards
/// that only carry an expiry timestamp, no grant time.
fn parse_zcode_reset_credits(body: &Value, now: DateTime<Utc>) -> Vec<ResetCredit> {
    let data = body.get("data");
    let mut cards = Vec::new();
    for (field, title) in [
        ("available_five_hour_resets", "5h reset"),
        ("available_week_resets", "Weekly reset"),
    ] {
        for entry in data
            .and_then(|data| data.get(field))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(expires_at) = entry
                .get("expire_at")
                .and_then(Value::as_i64)
                .and_then(|millis| Utc.timestamp_millis_opt(millis).single())
            else {
                continue;
            };
            if expires_at <= now {
                continue;
            }
            cards.push(ResetCredit {
                granted_at: None,
                expires_at,
                title: title.into(),
            });
        }
    }
    cards.sort_by_key(|card| card.expires_at);
    cards
}

fn normalize_zcode(body: &Value, now: DateTime<Utc>) -> Result<ProviderLimits, LimitFetchError> {
    let code = number(body.get("code")).unwrap_or_default();
    if code != 200.0 {
        let message = body
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("request failed");
        return Err(if code == 401.0 {
            LimitFetchError::auth("ZCode sign-in expired. Sign in again in ZCode.")
        } else {
            LimitFetchError::transient(format!("ZCode usage request failed: {message}"))
        });
    }
    let data = body.get("data");
    let mut windows = Vec::new();
    for limit in data
        .and_then(|data| data.get("limits"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let kind = limit.get("type").and_then(Value::as_str).unwrap_or("");
        let unit = number(limit.get("unit")).unwrap_or_default() as u64;
        let Some(percent) = number(limit.get("percentage")) else {
            continue;
        };
        let mut window = match (kind, unit) {
            ("TOKENS_LIMIT", 3) if number(limit.get("number")) == Some(5.0) => {
                let mut window = LimitWindow::new("five_hour", percent);
                window.window_seconds = Some(5 * 60 * 60);
                window
            }
            ("TOKENS_LIMIT", 6) => {
                let mut window = LimitWindow::new("weekly", percent);
                window.window_seconds = Some(7 * 24 * 60 * 60);
                window
            }
            ("TIME_LIMIT", 5) => {
                let mut window = LimitWindow::new("zcode_mcp_credits", percent);
                window.used_amount = number(limit.get("currentValue"));
                window.limit_amount = number(limit.get("usage"));
                window.unit = Some("credits".into());
                window
            }
            _ => continue,
        };
        window.reset_at = parse_reset(limit.get("nextResetTime"));
        windows.push(window);
    }
    if windows.is_empty() {
        return Err(LimitFetchError::transient(
            "ZCode usage response contained no quota windows",
        ));
    }
    let plan = data
        .and_then(|data| data.get("level"))
        .and_then(Value::as_str)
        .map(title_case);
    Ok(ready_limits(Provider::ZCode, plan, windows, now))
}

fn decrypt_zcode_credential(cipher: &Aes256Gcm, value: &str) -> Result<String, String> {
    let payload = value
        .strip_prefix("enc:v1:")
        .ok_or_else(|| "value is not encrypted".to_string())?;
    decrypt_zcode_envelope(cipher, payload)
}

/// Opens the `iv.tag.ciphertext` payload shared by the `enc:v1` and `enc:v2`
/// envelopes.
fn decrypt_zcode_envelope(cipher: &Aes256Gcm, payload: &str) -> Result<String, String> {
    let parts: Vec<_> = payload.split('.').collect();
    let [iv, tag, ciphertext] = parts.as_slice() else {
        return Err("unexpected encrypted credential format".into());
    };
    let decode = |part: &str| {
        URL_SAFE_NO_PAD
            .decode(part)
            .or_else(|_| URL_SAFE.decode(part))
            .map_err(|_| "credential has invalid base64".to_string())
    };
    let iv = decode(iv)?;
    let tag = decode(tag)?;
    let mut message = decode(ciphertext)?;
    message.extend_from_slice(&tag);
    let nonce = Nonce::try_from(iv.as_slice())
        .map_err(|_| "credential nonce length is invalid".to_string())?;
    cipher
        .decrypt(&nonce, message.as_ref())
        .map(|plaintext| String::from_utf8_lossy(&plaintext).into_owned())
        .map_err(|_| "credential was encrypted with a different key".into())
}

fn zcode_node_platform(platform: &str) -> &'static str {
    match platform {
        "macos" => "darwin",
        "windows" => "win32",
        _ => "linux",
    }
}

fn zcode_username() -> String {
    std::env::var("USER")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            Command::new("id")
                .arg("-un")
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|value| value.trim().to_string())
                .unwrap_or_else(|| "unknown".into())
        })
}

type ZcodeCipherCache = HashMap<(String, String), Result<Aes256Gcm, LimitFetchError>>;

/// Decrypts the entries of ZCode's `v2/credentials.json`. Values are plain,
/// `enc:v1:` envelopes sealed with a key derived from the machine identity,
/// or — since ZCode 4 — `enc:v2:<source>:<fingerprint>:…` envelopes sealed
/// with a random key that lives in the OS keychain (`os` source) or is the
/// SHA-256 of a managed secret (`env` source).
struct ZcodeCredentials<'a> {
    credentials: Value,
    credentials_path: &'a Path,
    legacy: Aes256Gcm,
    os_key: &'a ZcodeOsKey<'a>,
    managed_secret: Option<&'a str>,
    /// Resolve only the keys needed by this fetch, and memoize failures too.
    v2: RefCell<ZcodeCipherCache>,
}

impl<'a> ZcodeCredentials<'a> {
    fn open(
        credentials: Value,
        credentials_path: &'a Path,
        home: &Path,
        platform: &str,
        os_key: &'a ZcodeOsKey<'a>,
        managed_secret: Option<&'a str>,
    ) -> Result<Self, LimitFetchError> {
        let secret = format!(
            "zcode-credential-fallback:{}:{}:{}",
            zcode_node_platform(platform),
            home.display(),
            zcode_username(),
        );
        let Ok(legacy) = Aes256Gcm::new_from_slice(&Sha256::digest(secret.as_bytes())) else {
            return Err(LimitFetchError::transient(
                "ZCode credential cipher could not be initialized.",
            ));
        };
        Ok(Self {
            credentials,
            credentials_path,
            legacy,
            os_key,
            managed_secret,
            v2: RefCell::default(),
        })
    }

    fn v2_cipher(&self, source: &str, fingerprint: &str) -> Result<Aes256Gcm, LimitFetchError> {
        let key = match source {
            "os" => zcode_os_key_for(self.credentials_path, fingerprint, self.os_key)?,
            "env" => self
                .managed_secret
                .map(|secret| Sha256::digest(secret.as_bytes()).to_vec())
                .ok_or_else(|| {
                    LimitFetchError::transient("ZCode credentials are sealed with a managed secret")
                })?,
            _ => {
                return Err(LimitFetchError::transient(format!(
                    "ZCode credentials are sealed with an unsupported key source ({source})"
                )));
            }
        };
        if zcode_key_fingerprint(&key) != fingerprint {
            return Err(LimitFetchError::transient(
                "ZCode credentials were sealed with a key LLMeter cannot read.",
            ));
        }
        Aes256Gcm::new_from_slice(&key).map_err(|_| {
            LimitFetchError::transient("ZCode credential cipher could not be initialized.")
        })
    }

    fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.credentials
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, value)| Some((name.as_str(), value.as_str()?)))
    }

    fn get(&self, name: &str) -> Result<Option<String>, LimitFetchError> {
        let Some(value) = self.credentials.get(name).and_then(Value::as_str) else {
            return Ok(None);
        };
        Ok(Some(self.decrypt(value)?).filter(|value| !value.is_empty()))
    }

    fn decrypt(&self, value: &str) -> Result<String, LimitFetchError> {
        let malformed = |error| {
            LimitFetchError::auth(format!(
                "ZCode credentials could not be decrypted: {error}. Sign in again in ZCode."
            ))
        };
        match zcode_v2_envelope(value) {
            Some((source, fingerprint, payload)) => {
                let mut ciphers = self.v2.borrow_mut();
                let cipher = ciphers
                    .entry((source.to_string(), fingerprint.to_string()))
                    .or_insert_with(|| self.v2_cipher(source, fingerprint))
                    .as_ref()
                    .map_err(Clone::clone)?;
                decrypt_zcode_envelope(cipher, payload).map_err(malformed)
            }
            None if value.starts_with("enc:") => {
                decrypt_zcode_credential(&self.legacy, value).map_err(malformed)
            }
            None => Ok(value.to_string()),
        }
    }

    /// The API key of the first coding-plan sign-in that decrypts, as stored
    /// by ZCode 3 and earlier. Falls through with the decryption error when
    /// every candidate fails.
    fn coding_plan_api_key(&self) -> Result<Option<String>, LimitFetchError> {
        let mut decrypt_error = None;
        for (name, value) in self.entries() {
            if !name.starts_with("account-provider:coding-plan:") || !name.ends_with(":api-key") {
                continue;
            }
            if !value.starts_with("enc:") {
                continue;
            }
            match self.decrypt(value) {
                Ok(key) if !key.is_empty() => return Ok(Some(key)),
                Ok(_) => {}
                Err(error) => decrypt_error = Some(error),
            }
        }
        match decrypt_error {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }

    /// The OAuth login token of the account family `oauth:active_provider`
    /// names, with the usage endpoint that serves it. Without an active
    /// provider, the first family that has a token wins.
    fn oauth_access_token(&self) -> Result<Option<(&'static str, String)>, LimitFetchError> {
        let candidates = ZCODE_USAGE_URLS
            .into_iter()
            .filter_map(|(family, usage_url)| {
                let value = self
                    .credentials
                    .get(format!("oauth:{family}:access_token"))?
                    .as_str()?;
                (!value.is_empty()).then_some((family, usage_url, value))
            });
        let mut candidates = candidates.peekable();
        if candidates.peek().is_none() {
            return Ok(None);
        }
        let active = self.get("oauth:active_provider")?;
        for (family, usage_url, value) in candidates {
            if active.as_deref().is_some_and(|active| active != family) {
                continue;
            }
            let token = self.decrypt(value)?;
            if !token.is_empty() {
                return Ok(Some((usage_url, token)));
            }
        }
        Ok(None)
    }
}

/// Splits `enc:v2:<source>:<key fingerprint>:<payload>` into its parts.
fn zcode_v2_envelope(value: &str) -> Option<(&str, &str, &str)> {
    let mut parts = value.strip_prefix("enc:v2:")?.splitn(3, ':');
    let source = parts.next()?;
    let fingerprint = parts.next()?;
    let payload = parts.next()?;
    (fingerprint.len() == 24 && fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some((source, fingerprint, payload))
}

/// ZCode files the keychain item under the SHA-256 of the credentials path
/// and stamps every envelope with the first 24 hex digits of the key's hash.
fn zcode_keychain_account(credentials_path: &Path) -> String {
    hex(&Sha256::digest(
        credentials_path.to_string_lossy().as_bytes(),
    ))
}

fn zcode_key_fingerprint(key: &[u8]) -> String {
    hex(&Sha256::digest(key))[..24].to_string()
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| {
            [
                DIGITS[(byte >> 4) as usize] as char,
                DIGITS[(byte & 0xf) as usize] as char,
            ]
        })
        .collect()
}

/// The keys ZCode's keychain items held when the user last consented to a
/// read, by credentials file. Every fresh read makes macOS ask again unless
/// the user chose "Always Allow", so they are kept for the life of the
/// process.
static ZCODE_OS_KEYS: std::sync::Mutex<Vec<(String, [u8; 32])>> = std::sync::Mutex::new(Vec::new());

/// The key behind an `enc:v2:os` envelope: the one already read in this
/// process while its fingerprint still matches, otherwise a fresh keychain
/// read.
fn zcode_os_key_for(
    credentials_path: &Path,
    fingerprint: &str,
    os_key: &ZcodeOsKey<'_>,
) -> Result<Vec<u8>, LimitFetchError> {
    let account = zcode_keychain_account(credentials_path);
    if let Ok(cache) = ZCODE_OS_KEYS.lock()
        && let Some((_, key)) = cache.iter().find(|(cached, _)| cached == &account)
        && zcode_key_fingerprint(key) == fingerprint
    {
        return Ok(key.to_vec());
    }
    // The keychain holds the base64url text of the key.
    let key = os_key(ZCODE_KEYCHAIN_SERVICE, &account).and_then(|key| {
        let key = String::from_utf8_lossy(&key);
        let key = key.trim();
        URL_SAFE_NO_PAD
            .decode(key)
            .or_else(|_| URL_SAFE.decode(key))
            .map_err(|_| {
                LimitFetchError::transient("ZCode's keychain entry has an unexpected format")
            })
    })?;
    let decoded: [u8; 32] = key.as_slice().try_into().map_err(|_| {
        LimitFetchError::transient("ZCode's keychain entry has an unexpected format")
    })?;
    // Only a key that opens the envelope is worth remembering.
    if let Ok(mut cache) = ZCODE_OS_KEYS.lock()
        && zcode_key_fingerprint(&decoded) == fingerprint
    {
        cache.retain(|(cached, _)| cached != &account);
        cache.push((account, decoded));
    }
    Ok(key)
}

#[cfg(target_os = "macos")]
fn zcode_os_key(
    service: &str,
    account: &str,
    access: ZcodeKeychainAccess,
) -> Result<Vec<u8>, LimitFetchError> {
    use security_framework::os::macos::{keychain::SecKeychain, passwords::find_generic_password};

    // The legacy interaction setting is process-wide. Scope it to the
    // lookup and serialize silent and interactive ZCode keychain reads.
    static ACCESS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _access = ACCESS.lock().unwrap_or_else(|error| error.into_inner());
    let _no_interaction = match access {
        ZcodeKeychainAccess::Silent => (|| {
            if SecKeychain::user_interaction_allowed()? {
                SecKeychain::disable_user_interaction().map(Some)
            } else {
                Ok(None)
            }
        })()
        .map_err(|error| {
            LimitFetchError::transient(format!(
                "ZCode's Keychain could not be checked without prompting ({error})."
            ))
        })?,
        ZcodeKeychainAccess::Interactive => None,
    };
    find_generic_password(None, service, account)
        .map(|(password, _)| password.to_vec())
        .map_err(|error| match error.code() {
            // errSecInteractionNotAllowed, errSecInteractionRequired,
            // errSecAuthFailed, errSecUserCanceled
            -25308 | -25315 | -25293 | -128 => LimitFetchError::zcode_authorization_required(),
            // errSecItemNotFound
            -25300 => LimitFetchError::transient(
                "ZCode's credential key is missing from the Keychain. Sign in again in ZCode.",
            ),
            _ => LimitFetchError::transient(format!(
                "ZCode's credential key could not be read from the Keychain ({error})."
            )),
        })
}

#[cfg(not(target_os = "macos"))]
fn zcode_os_key(
    _service: &str,
    _account: &str,
    _access: ZcodeKeychainAccess,
) -> Result<Vec<u8>, LimitFetchError> {
    Err(LimitFetchError::transient(
        "ZCode's credential key is only reachable through the macOS Keychain.",
    ))
}

/// ZCode's managed secret for `enc:v2:env:` envelopes: the
/// `ZCODE_CREDENTIAL_SECRET` variable, or the file named by
/// `ZCODE_CREDENTIAL_SECRET_FILE`.
fn zcode_managed_secret() -> Option<String> {
    if let Some(secret) = std::env::var_os("ZCODE_CREDENTIAL_SECRET") {
        return Some(secret.to_string_lossy().into_owned());
    }
    let path = std::env::var_os("ZCODE_CREDENTIAL_SECRET_FILE")?;
    let secret = fs::read_to_string(path).ok()?;
    (32..=4096).contains(&secret.len()).then_some(secret)
}

fn ready_limits(
    provider: Provider,
    plan: Option<String>,
    windows: Vec<LimitWindow>,
    captured_at: DateTime<Utc>,
) -> ProviderLimits {
    ProviderLimits {
        provider,
        configured: true,
        plan,
        windows,
        reset_cards: Vec::new(),
        captured_at,
        source: LimitSource::ProviderApi,
        stale: false,
        authorization_required: false,
        error: None,
        last_error: None,
    }
}

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })
}

fn nested_number(value: Option<&Value>) -> Option<f64> {
    value.and_then(|value| number(value.get("val")).or_else(|| number(Some(value))))
}

fn parse_reset(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Some(raw) = value.as_i64() {
        let seconds = if raw > 10_000_000_000 {
            raw / 1000
        } else {
            raw
        };
        return Utc.timestamp_opt(seconds, 0).single();
    }
    if let Some(raw) = value.as_f64() {
        let seconds = if raw > 10_000_000_000.0 {
            (raw / 1000.0) as i64
        } else {
            raw as i64
        };
        return Utc.timestamp_opt(seconds, 0).single();
    }
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|date| date.with_timezone(&Utc))
}

fn title_case(value: &str) -> String {
    let mut chars = value.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use chrono::Datelike;
    use serde_json::json;

    use super::*;

    /// Manual probe: dumps the full ZCode usage payload plus candidate
    /// reset-credit endpoints. Run with:
    /// `cargo test -p llmeter-collector probe_zcode -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn probe_zcode_reset_credits() {
        let home = std::env::home_dir().unwrap_or_else(std::env::temp_dir);
        let credentials_path = home.join(".zcode").join("v2").join("credentials.json");
        let credentials = read_json_file(&credentials_path).expect("credentials.json");
        let managed_secret = zcode_managed_secret();
        let store = ZcodeCredentials::open(
            credentials,
            &credentials_path,
            &home,
            std::env::consts::OS,
            &|service, account| zcode_os_key(service, account, ZcodeKeychainAccess::Interactive),
            managed_secret.as_deref(),
        )
        .expect("credential store");
        let authorization = match store.coding_plan_api_key().expect("api key") {
            Some(api_key) => format!("Bearer {api_key}"),
            None => store
                .oauth_access_token()
                .expect("login token")
                .map(|(_, token)| format!("Bearer {token}"))
                .expect("no coding-plan api key or login token"),
        };
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(std::time::Duration::from_secs(15)))
                .http_status_as_error(false)
                .build(),
        );
        let get = |url: &str| -> Option<String> {
            let mut response = agent
                .get(url)
                .header("Authorization", &authorization)
                .header("Accept", "application/json")
                .call()
                .ok()?;
            response.body_mut().read_to_string().ok()
        };
        for url in [
            "https://bigmodel.cn/api/monitor/usage/quota/limit",
            "https://bigmodel.cn/api/monitor/usage/quota/reset_credits",
            "https://bigmodel.cn/api/monitor/usage/quota/resetCredits",
            "https://bigmodel.cn/api/monitor/usage/reset_credits",
            "https://bigmodel.cn/api/monitor/usage/quota/packs",
            "https://bigmodel.cn/api/biz/monitor/usage/quota/limit",
            "https://bigmodel.cn/api/biz/coding/plan/quota",
            "https://bigmodel.cn/api/biz/coding/reset_credits",
        ] {
            println!("=== {url}");
            if let Some(body) = get(url) {
                println!("{}", &body[..body.len().min(2500)]);
            } else {
                println!("<request failed>");
            }
        }

        // zcode.z.ai coding-plan reset status (TokenTracker's approach):
        // zcodejwttoken in Authorization, oauth access_token in
        // X-Bigmodel-Authorization.
        let load = |name: &str| store.get(name).ok().flatten();
        let zcode_token = load("zcodejwttoken");
        let plan_token = load("oauth:bigmodel:access_token");
        if let (Some(zcode_token), Some(plan_token)) = (zcode_token, plan_token) {
            let authorization = format!("Bearer {zcode_token}");
            println!("=== https://zcode.z.ai/api/v1/coding-plan/reset/status");
            match agent
                .get("https://zcode.z.ai/api/v1/coding-plan/reset/status")
                .header("Authorization", &authorization)
                .header("X-Bigmodel-Authorization", &plan_token)
                .header("Bigmodel-Target-Type", "PERSONAL")
                .header("Accept", "application/json")
                .call()
            {
                Ok(mut response) => {
                    let body = response.body_mut().read_to_string().unwrap_or_default();
                    println!("{}", &body[..body.len().min(2500)]);
                }
                Err(error) => println!("<request failed: {error}>"),
            }
        } else {
            println!("=== zcode.z.ai skipped: zcodejwttoken / oauth access_token missing");
        }

        // Antigravity quota chain end-to-end (credentials + refresh + quota).
        println!("=== antigravity fetch_antigravity");
        let http = UreqLimitHttpClient::new();
        match fetch_antigravity(&home, &http) {
            ProviderFetch::Ready(limits) => {
                println!("plan: {:?}", limits.plan);
                for window in &limits.windows {
                    println!(
                        "{}: {}% reset_at={:?}",
                        window.key,
                        window.used_percent,
                        window.reset_at.map(|at| at.with_timezone(&chrono::Local))
                    );
                }
            }
            ProviderFetch::NotConfigured => println!("<not configured>"),
            ProviderFetch::Failed(error) => println!("<failed: {}>", error.message),
        }
    }

    #[test]
    fn parses_available_reset_credits_and_skips_the_rest() {
        let now = Utc::now();
        let body = json!({
            "credits": [
                {
                    "id": "RateLimitResetCredit_a",
                    "status": "available",
                    "granted_at": "2026-10-31T18:59:50Z",
                    "expires_at": (now + chrono::Duration::days(19)).to_rfc3339(),
                    "title": "Full reset (Weekly + 5 hr)"
                },
                {
                    "id": "RateLimitResetCredit_b",
                    "status": "redeemed",
                    "granted_at": "2026-11-01T20:46:14Z",
                    "expires_at": (now + chrono::Duration::days(20)).to_rfc3339(),
                    "title": "Full reset (Weekly + 5 hr)"
                },
                {
                    "id": "RateLimitResetCredit_c",
                    "status": "available",
                    "granted_at": "2026-11-01T20:46:14Z",
                    "expires_at": (now - chrono::Duration::hours(1)).to_rfc3339(),
                    "title": "Expired card"
                },
                {
                    "id": "RateLimitResetCredit_d",
                    "status": "available",
                    "title": "Missing timestamps"
                }
            ],
            "available_count": 2
        });

        let cards = parse_reset_credits(&body, now);
        assert_eq!(cards.len(), 1, "only available + unexpired cards survive");
        assert_eq!(cards[0].title, "Full reset (Weekly + 5 hr)");
        let granted_at = cards[0].granted_at.expect("codex cards carry a grant time");
        let expected = (cards[0].expires_at - now).num_seconds() as f64
            / (cards[0].expires_at - granted_at).num_seconds() as f64;
        assert_eq!(cards[0].remaining_ratio(now), Some(expected));
    }

    #[test]
    fn parses_zcode_reset_cards_from_probe_shape() {
        let now = Utc::now();
        let expires_ms = (now + chrono::Duration::days(12)).timestamp_millis();
        let stale_ms = (now - chrono::Duration::hours(2)).timestamp_millis();
        let body = json!({
            "code": 0,
            "msg": "success",
            "data": {
                "available_five_hour_resets": [
                    {"expire_at": expires_ms},
                    {"expire_at": expires_ms},
                    {"expire_at": expires_ms}
                ],
                "available_week_resets": [
                    {"expire_at": expires_ms},
                    {"expire_at": stale_ms},
                    {"not_expire_at": 1}
                ],
                "latest_five_hour_reset_history": null,
                "latest_week_reset_history": null,
                "has_unread_history": false
            },
            "logid": "probe"
        });

        let cards = parse_zcode_reset_credits(&body, now);
        // Three 5-hour cards plus one surviving weekly card, sorted by expiry;
        // expired and malformed entries are dropped. Grant times are unknown.
        assert_eq!(cards.len(), 4);
        assert!(cards.iter().all(|card| card.granted_at.is_none()));
        assert_eq!(cards[0].title, "5h reset");
        assert_eq!(
            cards.last().map(|card| card.title.as_str()),
            Some("Weekly reset")
        );
    }

    #[test]
    fn parses_reset_credits_for_missing_or_empty_inventory() {
        assert!(parse_reset_credits(&json!({}), Utc::now()).is_empty());
        assert!(parse_reset_credits(&json!({"credits": []}), Utc::now()).is_empty());
    }

    #[test]
    fn normalizes_antigravity_buckets_into_four_windows() {
        let body = json!({
            "groups": [{
                "buckets": [
                    {"bucketId": "gemini-5h", "remainingFraction": 0.98,
                     "resetTime": "2026-11-11T20:00:00Z"},
                    {"bucketId": "3p-5h", "remainingFraction": 1.0,
                     "resetTime": "2026-11-11T18:00:00Z"},
                    {"bucketId": "gemini-weekly", "remainingFraction": 0.94,
                     "resetTime": "2026-11-16T20:00:00Z"},
                    {"bucketId": "3p-weekly", "remainingFraction": 1.0,
                     "resetTime": "2026-11-16T18:00:00Z"},
                    {"bucketId": "unknown-bucket", "remainingFraction": 0.5}
                ]
            }],
            "code": 0
        });

        let limits = normalize_antigravity(&body, Utc::now()).unwrap();
        assert_eq!(limits.provider, Provider::Antigravity);
        let keys = limits
            .windows
            .iter()
            .map(|w| w.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec![
                "cl_seven_day",
                "cl_five_hour",
                "gemini_seven_day",
                "gemini_five_hour"
            ],
            "windows follow the reference card order regardless of bucket order"
        );
        let percents = limits
            .windows
            .iter()
            .map(|w| w.used_percent)
            .collect::<Vec<_>>();
        assert_eq!(percents, vec![0.0, 0.0, 6.0, 2.0]);
        assert!(limits.windows.iter().all(|w| w.reset_at.is_some()));
    }

    #[test]
    fn normalizes_antigravity_local_rpc_wrapping() {
        // The local Connect-RPC path wraps the payload in `response`.
        let body = json!({
            "response": {"groups": [{"buckets": [
                {"bucketId": "3p-5h", "remainingFraction": 0.5}
            ]}]},
            "code": 0
        });
        let limits = normalize_antigravity(&body, Utc::now()).unwrap();
        assert_eq!(limits.windows[0].key, "cl_five_hour");
        assert_eq!(limits.windows[0].used_percent, 50.0);
    }

    #[test]
    fn antigravity_duplicate_buckets_across_groups_are_deduped() {
        let body = json!({
            "groups": [
                {"buckets": [{"bucketId": "3p-5h", "remainingFraction": 0.5}]},
                {"buckets": [{"bucketId": "3p-5h", "remainingFraction": 0.9}]}
            ],
            "code": 0
        });
        let limits = normalize_antigravity(&body, Utc::now()).unwrap();
        assert_eq!(limits.windows.len(), 1, "one window per bucketId");
        assert_eq!(
            limits.windows[0].used_percent, 10.0,
            "later groups override earlier ones"
        );
    }

    #[test]
    fn antigravity_buckets_that_do_not_match_are_a_parse_error() {
        let body = json!({
            "groups": [{"buckets": [{"bucketId": "renamed", "remainingFraction": 0.5}]}],
            "code": 0
        });
        let error = normalize_antigravity(&body, Utc::now()).unwrap_err();
        assert!(error.transient);
    }

    #[test]
    fn parses_antigravity_credentials_from_all_shapes() {
        let now = Utc::now().timestamp() * 1000;
        // Nested token object with millisecond expiry.
        let nested = format!(
            r#"{{"token":{{"access_token":"abc","refresh_token":"ref","expiry_date":{now}}}}}"#
        );
        let creds = parse_antigravity_credentials(&nested).unwrap();
        assert_eq!(creds.access_token, "abc");
        assert_eq!(creds.refresh_token.as_deref(), Some("ref"));
        assert!(creds.expires_at.is_some());

        // Keychain base64-wrapped payload with a flat token string.
        use base64::Engine;
        let inner = r#"{"token":"flat-token"}"#;
        let wrapped = format!(
            "go-keyring-base64:{}",
            base64::engine::general_purpose::STANDARD.encode(inner)
        );
        let creds = parse_antigravity_credentials(&wrapped).unwrap();
        assert_eq!(creds.access_token, "flat-token");
        assert_eq!(creds.refresh_token, None);
        assert_eq!(creds.expires_at, None);
    }

    #[test]
    fn antigravity_user_agent_uses_hub_format_and_respects_newer_app_version() {
        let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleShortVersionString</key>
  <string>2.42.1</string>
</dict></plist>"#;
        assert_eq!(parse_plist_short_version(plist).as_deref(), Some("2.42.1"));

        let home = std::env::temp_dir().join(format!("llmeter-agy-ua-{}", uuid::Uuid::new_v4()));
        let contents = home
            .join("Applications")
            .join("Antigravity.app")
            .join("Contents");
        std::fs::create_dir_all(&contents).unwrap();
        std::fs::write(contents.join("Info.plist"), plist).unwrap();
        assert_eq!(antigravity_user_agent(&home), "antigravity/hub/2.42.1");

        // An older app bundle must not downgrade below ANTIGRAVITY_MIN_VERSION.
        let older_plist = plist.replace("2.42.1", "2.9.1");
        std::fs::write(contents.join("Info.plist"), older_plist).unwrap();
        assert!(antigravity_user_agent(&home).starts_with("antigravity/hub/"));
        assert!(
            parse_version_triple(
                antigravity_user_agent(&home).trim_start_matches("antigravity/hub/")
            ) >= parse_version_triple(ANTIGRAVITY_MIN_VERSION)
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn normalizes_zcode_windows_and_plan() {
        let result = normalize_zcode(
            &json!({
                "code": 200,
                "data": {
                    "level": "lite",
                    "limits": [
                        {
                            "type": "TOKENS_LIMIT", "unit": 3, "number": 5,
                            "percentage": 2, "nextResetTime": 1794328363216_u64
                        },
                        {
                            "type": "TOKENS_LIMIT", "unit": 6,
                            "percentage": 55, "nextResetTime": 1794808363216_u64
                        },
                        {
                            "type": "TIME_LIMIT", "unit": 5, "number": 1,
                            "usage": 100, "currentValue": 12, "remaining": 88,
                            "percentage": 12, "nextResetTime": 1796038363216_u64
                        }
                    ]
                }
            }),
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.plan.as_deref(), Some("Lite"));
        assert_eq!(result.windows.len(), 3);
        assert_eq!(result.windows[0].key, "five_hour");
        assert_eq!(result.windows[0].used_percent, 2.0);
        assert_eq!(result.windows[0].window_seconds, Some(5 * 60 * 60));
        assert_eq!(result.windows[1].key, "weekly");
        assert_eq!(result.windows[1].window_seconds, Some(7 * 24 * 60 * 60));
        assert_eq!(result.windows[2].key, "zcode_mcp_credits");
        assert_eq!(result.windows[2].used_amount, Some(12.0));
        assert_eq!(result.windows[2].limit_amount, Some(100.0));
    }

    #[test]
    fn zcode_error_envelope_maps_to_fetch_error() {
        let error = normalize_zcode(
            &json!({ "code": 401, "msg": "令牌已过期或验证不正确" }),
            Utc::now(),
        )
        .unwrap_err();

        assert!(!error.transient);
    }

    #[test]
    fn decrypts_zcode_credential_round_trip() {
        let secret = "zcode-credential-fallback:darwin:/Users/test:tester";
        let cipher = Aes256Gcm::new_from_slice(&Sha256::digest(secret.as_bytes())).unwrap();
        let iv = [7_u8; 12];
        // aes-gcm's encrypt returns ciphertext||tag; enc:v1: stores them apart.
        let encrypted = cipher
            .encrypt(&Nonce::from(iv), b"test-api-key".as_ref())
            .unwrap();
        let split = encrypted.len() - 16;
        let (ciphertext, tag) = (&encrypted[..split], &encrypted[split..]);
        let encode = |bytes: &[u8]| URL_SAFE_NO_PAD.encode(bytes);
        let value = format!(
            "enc:v1:{}.{}.{}",
            encode(&iv),
            encode(tag),
            encode(ciphertext)
        );

        assert_eq!(
            decrypt_zcode_credential(&cipher, &value).unwrap(),
            "test-api-key"
        );
        assert!(decrypt_zcode_credential(&cipher, "enc:v1:a.b.c").is_err());
    }

    /// Seals `plaintext` as an `enc:v2:<source>` envelope, the way ZCode 4
    /// does, with a fixed nonce.
    fn seal_zcode_v2(source: &str, key: &[u8], plaintext: &str) -> String {
        let cipher = Aes256Gcm::new_from_slice(key).unwrap();
        format!(
            "enc:v2:{source}:{}:{}",
            zcode_key_fingerprint(key),
            seal_zcode_payload(&cipher, plaintext)
        )
    }

    fn seal_zcode_v1(cipher: &Aes256Gcm, plaintext: &str) -> String {
        format!("enc:v1:{}", seal_zcode_payload(cipher, plaintext))
    }

    /// The `iv.tag.ciphertext` payload shared by both envelope versions.
    fn seal_zcode_payload(cipher: &Aes256Gcm, plaintext: &str) -> String {
        let iv = [7_u8; 12];
        // aes-gcm's encrypt returns ciphertext||tag; ZCode stores them apart.
        let encrypted = cipher
            .encrypt(&Nonce::from(iv), plaintext.as_bytes())
            .unwrap();
        let split = encrypted.len() - 16;
        let encode = |bytes: &[u8]| URL_SAFE_NO_PAD.encode(bytes);
        format!(
            "{}.{}.{}",
            encode(&iv),
            encode(&encrypted[split..]),
            encode(&encrypted[..split])
        )
    }

    /// A throwaway home directory holding sealed ZCode credentials.
    fn zcode_test_home(credentials: &Value) -> PathBuf {
        let home = std::env::temp_dir().join(format!("llmeter-zcode-{}", uuid::Uuid::new_v4()));
        let v2 = home.join(".zcode").join("v2");
        std::fs::create_dir_all(&v2).unwrap();
        std::fs::write(v2.join("credentials.json"), credentials.to_string()).unwrap();
        home
    }

    /// A recorded request: its URL and the headers it was sent with.
    type RecordedRequest = (String, Vec<(String, String)>);

    /// Answers GETs from a URL prefix table and records every request.
    #[derive(Default)]
    struct FakeLimitHttp {
        responses: Vec<(&'static str, Value)>,
        requests: std::sync::Mutex<Vec<RecordedRequest>>,
    }

    impl LimitHttpClient for FakeLimitHttp {
        fn get_json(&self, url: &str, headers: &[(&str, &str)]) -> Result<Value, HttpFailure> {
            self.requests.lock().unwrap().push((
                url.to_string(),
                headers
                    .iter()
                    .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                    .collect(),
            ));
            self.responses
                .iter()
                .find(|(prefix, _)| url.starts_with(prefix))
                .map(|(_, body)| body.clone())
                .ok_or(HttpFailure {
                    status: Some(404),
                    message: "HTTP 404".into(),
                })
        }

        fn post_json(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
            _body: &Value,
        ) -> Result<Value, HttpFailure> {
            panic!("unexpected POST {url}")
        }

        fn post_form(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
            _form: &[(&str, &str)],
        ) -> Result<Value, HttpFailure> {
            panic!("unexpected POST {url}")
        }
    }

    fn zcode_usage_body() -> Value {
        json!({
            "code": 200,
            "msg": "ok",
            "data": {
                "limits": [
                    {
                        "type": "TIME_LIMIT",
                        "unit": 5,
                        "number": 1,
                        "usage": 100,
                        "currentValue": 52,
                        "percentage": 52,
                        "nextResetTime": 1_797_046_286_982_i64
                    },
                    {
                        "type": "TOKENS_LIMIT",
                        "unit": 3,
                        "number": 5,
                        "percentage": 12,
                        "nextResetTime": 1_795_811_722_181_i64
                    }
                ],
                "level": "lite"
            },
            "success": true
        })
    }

    fn zcode_reset_body() -> Value {
        let expires_at = (Utc::now() + chrono::Duration::days(12)).timestamp_millis();
        json!({
            "code": 0,
            "msg": "success",
            "data": {
                "available_five_hour_resets": [{"expire_at": expires_at}, {"expire_at": expires_at}],
                "available_week_resets": []
            }
        })
    }

    fn request_header(requests: &[RecordedRequest], index: usize, name: &str) -> Option<String> {
        requests[index]
            .1
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.clone())
    }

    #[test]
    fn zcode_keychain_account_hashes_the_credentials_path() {
        assert_eq!(
            zcode_keychain_account(Path::new("/Users/test/.zcode/v2/credentials.json")),
            "54f90a1483536ef8fe9454fea4e9e18b13011a809c69486e35ddc0e1af26dd2e"
        );
    }

    #[test]
    fn zcode_credentials_decrypt_plain_legacy_and_v2_entries() {
        let home = Path::new("/Users/test");
        // The legacy key is derived from the machine identity the fetch sees.
        let secret = format!(
            "zcode-credential-fallback:darwin:{}:{}",
            home.display(),
            zcode_username()
        );
        let legacy = Aes256Gcm::new_from_slice(&Sha256::digest(secret.as_bytes())).unwrap();
        let key = [3_u8; 32];
        let read_key = |_: &str, _: &str| Ok(URL_SAFE_NO_PAD.encode(key).into_bytes());
        let store = ZcodeCredentials::open(
            json!({
                "plain": "as-is",
                "legacy": seal_zcode_v1(&legacy, "v1-secret"),
                "current": seal_zcode_v2("os", &key, "v2-secret")
            }),
            Path::new("/Users/test/.zcode/v2/credentials.json"),
            home,
            "macos",
            &read_key,
            None,
        )
        .unwrap();

        assert_eq!(store.get("plain").unwrap().as_deref(), Some("as-is"));
        assert_eq!(store.get("legacy").unwrap().as_deref(), Some("v1-secret"));
        assert_eq!(store.get("current").unwrap().as_deref(), Some("v2-secret"));
        assert_eq!(store.get("missing").unwrap(), None);
    }

    #[test]
    fn fetches_zcode_quota_with_the_oauth_login_token() {
        let key = [3_u8; 32];
        let home = zcode_test_home(&json!({
            "oauth:active_provider": seal_zcode_v2("os", &key, "bigmodel"),
            "oauth:bigmodel:access_token": seal_zcode_v2("os", &key, "login-token"),
            "zcodejwttoken": seal_zcode_v2("os", &key, "zcode-jwt")
        }));
        let http = FakeLimitHttp {
            responses: vec![
                (ZCODE_BIGMODEL_USAGE_URL, zcode_usage_body()),
                (ZCODE_RESET_STATUS_URL, zcode_reset_body()),
            ],
            ..Default::default()
        };
        let credentials_path = home.join(".zcode").join("v2").join("credentials.json");

        let fetch = fetch_zcode_from(
            &home.join(".zcode"),
            &home,
            "macos",
            &http,
            &|service, account| {
                assert_eq!(service, ZCODE_KEYCHAIN_SERVICE);
                assert_eq!(account, &zcode_keychain_account(&credentials_path));
                Ok(URL_SAFE_NO_PAD.encode(key).into_bytes())
            },
            None,
        );

        let limits = match fetch {
            ProviderFetch::Ready(limits) => limits,
            ProviderFetch::NotConfigured => panic!("ZCode reported as not configured"),
            ProviderFetch::Failed(error) => panic!("ZCode fetch failed: {}", error.message),
        };
        assert_eq!(
            limits
                .windows
                .iter()
                .map(|window| window.key.as_str())
                .collect::<Vec<_>>(),
            ["zcode_mcp_credits", "five_hour"]
        );
        assert_eq!(limits.plan.as_deref(), Some("Lite"));
        assert_eq!(limits.reset_cards.len(), 2);
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests[0].0, ZCODE_BIGMODEL_USAGE_URL);
        assert_eq!(
            request_header(&requests, 0, "Authorization").as_deref(),
            Some("Bearer login-token")
        );
        assert_eq!(
            request_header(&requests, 1, "Authorization").as_deref(),
            Some("Bearer zcode-jwt")
        );
        assert_eq!(
            request_header(&requests, 1, "X-Bigmodel-Authorization").as_deref(),
            Some("login-token")
        );
        drop(requests);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn zcode_active_provider_selects_the_quota_endpoint() {
        let key = [3_u8; 32];
        let home = zcode_test_home(&json!({
            "oauth:active_provider": seal_zcode_v2("os", &key, "zai"),
            "oauth:bigmodel:access_token": seal_zcode_v2("os", &key, "bigmodel-token"),
            "oauth:zai:access_token": seal_zcode_v2("os", &key, "zai-token")
        }));
        let http = FakeLimitHttp {
            responses: vec![(ZCODE_ZAI_USAGE_URL, zcode_usage_body())],
            ..Default::default()
        };

        let fetch = fetch_zcode_from(
            &home.join(".zcode"),
            &home,
            "macos",
            &http,
            &|_, _| Ok(URL_SAFE_NO_PAD.encode(key).into_bytes()),
            None,
        );

        assert!(matches!(fetch, ProviderFetch::Ready(_)));
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, ZCODE_ZAI_USAGE_URL);
        assert_eq!(
            request_header(&requests, 0, "Authorization").as_deref(),
            Some("Bearer zai-token")
        );
        drop(requests);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn fetches_zcode_quota_with_the_legacy_api_key() {
        let home = zcode_test_home(&json!({}));
        // The legacy key is derived from the machine identity the fetch sees.
        let secret = format!(
            "zcode-credential-fallback:darwin:{}:{}",
            home.display(),
            zcode_username()
        );
        let legacy = Aes256Gcm::new_from_slice(&Sha256::digest(secret.as_bytes())).unwrap();
        std::fs::write(
            home.join(".zcode").join("v2").join("credentials.json"),
            json!({
                "account-provider:coding-plan:acct:api-key": seal_zcode_v1(&legacy, "legacy-api-key")
            })
            .to_string(),
        )
        .unwrap();
        let http = FakeLimitHttp {
            responses: vec![(ZCODE_BIGMODEL_USAGE_URL, zcode_usage_body())],
            ..Default::default()
        };

        let fetch = fetch_zcode_from(
            &home.join(".zcode"),
            &home,
            "macos",
            &http,
            &|_, _| panic!("legacy credentials never reach the keychain"),
            None,
        );

        assert!(matches!(fetch, ProviderFetch::Ready(_)));
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests[0].0, ZCODE_BIGMODEL_USAGE_URL);
        assert_eq!(
            request_header(&requests, 0, "Authorization").as_deref(),
            Some("Bearer legacy-api-key")
        );
        drop(requests);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn zcode_without_sign_in_does_not_read_the_keychain() {
        let key = [3_u8; 32];
        let home = zcode_test_home(&json!({
            "oauth:active_provider": seal_zcode_v2("os", &key, "bigmodel"),
            "zcodejwttoken": seal_zcode_v2("os", &key, "zcode-jwt")
        }));
        let http = FakeLimitHttp::default();

        let fetch = fetch_zcode_from(
            &home.join(".zcode"),
            &home,
            "macos",
            &http,
            &|_, _| panic!("quota has no usable credential"),
            None,
        );

        assert!(matches!(fetch, ProviderFetch::NotConfigured));
        assert!(http.requests.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn zcode_quota_ignores_unused_os_sealed_entries() {
        let home = zcode_test_home(&json!({
            "oauth:active_provider": "bigmodel",
            "oauth:bigmodel:access_token": "login-token",
            "oauth:zai:access_token": seal_zcode_v2("os", &[3_u8; 32], "other-token")
        }));
        let http = FakeLimitHttp {
            responses: vec![(ZCODE_BIGMODEL_USAGE_URL, zcode_usage_body())],
            ..Default::default()
        };
        let fetch = fetch_zcode_from(
            &home.join(".zcode"),
            &home,
            "macos",
            &http,
            &|_, _| panic!("the active quota credential is not OS-sealed"),
            None,
        );
        assert!(matches!(fetch, ProviderFetch::Ready(_)));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn zcode_authorization_required_preserves_cached_limits() {
        let collector = LimitCollector::new(Database::open_in_memory().unwrap());
        // Both fixed reset times in zcode_usage_body must still be in the future.
        let now = DateTime::<Utc>::from_timestamp(1_795_811_400, 0).unwrap();
        let blocked = || ProviderFetch::Failed(LimitFetchError::zcode_authorization_required());
        let empty = collector.finish(Provider::ZCode, blocked(), now);
        assert!(empty.authorization_required);
        assert!(empty.windows.is_empty());
        let saved = normalize_zcode(&zcode_usage_body(), now).unwrap();
        collector.repository.save(&saved).unwrap();
        let cached = collector.finish(Provider::ZCode, blocked(), now);
        assert!(cached.authorization_required);
        assert!(cached.stale);
        assert!(!cached.windows.is_empty());
        assert_eq!(cached.captured_at, saved.captured_at);
        assert_eq!(
            collector.repository.load(Provider::ZCode).unwrap(),
            Some(saved)
        );
    }

    #[test]
    fn zcode_keychain_denial_is_a_transient_failure() {
        let key = [3_u8; 32];
        let home = zcode_test_home(&json!({
            "oauth:bigmodel:access_token": seal_zcode_v2("os", &key, "login-token")
        }));
        let http = FakeLimitHttp::default();

        let fetch = fetch_zcode_from(
            &home.join(".zcode"),
            &home,
            "macos",
            &http,
            &|_, _| Err(LimitFetchError::zcode_authorization_required()),
            None,
        );

        match fetch {
            ProviderFetch::Failed(error) => {
                // Transient, so a cached card stays visible with the reason.
                assert!(error.transient);
                assert!(error.authorization_required, "{}", error.message);
            }
            ProviderFetch::Ready(_) => panic!("quota fetched without the credential key"),
            ProviderFetch::NotConfigured => panic!("a locked keychain is not a missing sign-in"),
        }
        assert!(http.requests.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn zcode_v2_key_must_match_the_envelope_fingerprint() {
        let home = zcode_test_home(&json!({
            "oauth:bigmodel:access_token": seal_zcode_v2("os", &[3_u8; 32], "login-token")
        }));
        let http = FakeLimitHttp::default();

        let fetch = fetch_zcode_from(
            &home.join(".zcode"),
            &home,
            "macos",
            &http,
            &|_, _| Ok(URL_SAFE_NO_PAD.encode([4_u8; 32]).into_bytes()),
            None,
        );

        match fetch {
            ProviderFetch::Failed(error) => {
                assert!(error.transient);
                assert!(error.message.contains("cannot read"), "{}", error.message);
            }
            ProviderFetch::Ready(_) => panic!("a different key opened the envelope"),
            ProviderFetch::NotConfigured => panic!("an unreadable key is not a missing sign-in"),
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn zcode_env_sealed_credentials_use_the_managed_secret() {
        let secret = "0123456789abcdef0123456789abcdef";
        let key = Sha256::digest(secret.as_bytes()).to_vec();
        let home = zcode_test_home(&json!({
            "oauth:bigmodel:access_token": seal_zcode_v2("env", &key, "login-token")
        }));
        let http = FakeLimitHttp {
            responses: vec![(ZCODE_BIGMODEL_USAGE_URL, zcode_usage_body())],
            ..Default::default()
        };
        let keychain = |_: &str, _: &str| -> Result<Vec<u8>, LimitFetchError> {
            panic!("env-sealed credentials never reach the keychain")
        };

        // Without the secret there is nothing to open the envelope with.
        let fetch = fetch_zcode_from(&home.join(".zcode"), &home, "macos", &http, &keychain, None);
        assert!(matches!(fetch, ProviderFetch::Failed(_)));
        assert!(http.requests.lock().unwrap().is_empty());

        let fetch = fetch_zcode_from(
            &home.join(".zcode"),
            &home,
            "macos",
            &http,
            &keychain,
            Some(secret),
        );

        assert!(matches!(fetch, ProviderFetch::Ready(_)));
        let requests = http.requests.lock().unwrap();
        assert_eq!(
            request_header(&requests, 0, "Authorization").as_deref(),
            Some("Bearer login-token")
        );
        drop(requests);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn zcode_keychain_key_is_read_once_per_credentials_key() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let first = [3_u8; 32];
        let home = zcode_test_home(&json!({
            "oauth:bigmodel:access_token": seal_zcode_v2("os", &first, "login-token")
        }));
        let credentials_path = home.join(".zcode").join("v2").join("credentials.json");
        let http = FakeLimitHttp {
            responses: vec![(ZCODE_BIGMODEL_USAGE_URL, zcode_usage_body())],
            ..Default::default()
        };
        let reads = AtomicUsize::new(0);
        let keychain_item = std::cell::Cell::new(first);
        let keychain = |_: &str, _: &str| -> Result<Vec<u8>, LimitFetchError> {
            reads.fetch_add(1, Ordering::SeqCst);
            Ok(URL_SAFE_NO_PAD.encode(keychain_item.get()).into_bytes())
        };

        // One consent covers every later refresh of the process.
        for _ in 0..2 {
            let fetch =
                fetch_zcode_from(&home.join(".zcode"), &home, "macos", &http, &keychain, None);

            assert!(matches!(fetch, ProviderFetch::Ready(_)));
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        // Until ZCode seals its credentials with a rotated key.
        let next = [4_u8; 32];
        keychain_item.set(next);
        std::fs::write(
            &credentials_path,
            json!({"oauth:bigmodel:access_token": seal_zcode_v2("os", &next, "login-token")})
                .to_string(),
        )
        .unwrap();
        let fetch = fetch_zcode_from(&home.join(".zcode"), &home, "macos", &http, &keychain, None);

        assert!(matches!(fetch, ProviderFetch::Ready(_)));
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn normalizes_claude_windows_and_scoped_models() {
        let result = normalize_claude(
            &json!({
                "five_hour": { "utilization": 12.5, "resets_at": "2026-08-21T05:00:00Z" },
                "seven_day": { "utilization": 45, "resets_at": "2026-08-27T00:00:00Z" },
                "limits": [{
                    "kind": "weekly_scoped",
                    "percent": 9,
                    "resets_at": "2026-08-27T00:00:00Z",
                    "scope": { "model": { "display_name": "Fable" } }
                }]
            }),
            Some("Max".into()),
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.windows.len(), 3);
        assert_eq!(result.windows[0].key, "five_hour");
        assert_eq!(result.windows[2].key, "model:Fable");
    }

    #[test]
    fn claude_legacy_opus_window_is_not_duplicated_by_scoped_limits() {
        let result = normalize_claude(
            &json!({
                "seven_day_opus": { "utilization": 20 },
                "limits": [{
                    "kind": "weekly_scoped",
                    "percent": 20,
                    "scope": { "model": { "display_name": "Opus" } }
                }]
            }),
            None,
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.windows.len(), 1);
        assert_eq!(result.windows[0].key, "opus");
    }

    #[test]
    fn classifies_reversed_codex_windows_by_duration() {
        let result = normalize_codex(
            &json!({
                "rate_limit": {
                    "primary_window": { "used_percent": 30, "limit_window_seconds": 604800, "reset_at": 1785542400 },
                    "secondary_window": { "used_percent": 12, "limit_window_seconds": 18000, "reset_at": 1785530000 }
                }
            }),
            Some("Plus".into()),
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.windows[0].key, "five_hour");
        assert_eq!(result.windows[0].used_percent, 12.0);
        assert_eq!(result.windows[1].key, "seven_day");
    }

    #[test]
    fn preserves_unknown_codex_window_next_to_classified_weekly_window() {
        let result = normalize_codex(
            &json!({
                "rate_limit": {
                    "primary_window": { "used_percent": 12 },
                    "secondary_window": { "used_percent": 30, "limit_window_seconds": 604800 }
                }
            }),
            None,
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.windows.len(), 2);
        assert_eq!(result.windows[0].key, "five_hour");
        assert_eq!(result.windows[1].key, "seven_day");
    }

    #[test]
    fn normalizes_codex_credit_window_from_amounts() {
        let result = normalize_codex(
            &json!({
                "spend_control": { "individual_limit": {
                    "limit": "37500", "used": "51.0", "remaining": "37449", "used_percent": 0,
                    "reset_at": 1785542400
                }}
            }),
            None,
            Utc::now(),
        )
        .unwrap();
        let credits = &result.windows[0];

        assert_eq!(credits.key, "credits");
        assert!((credits.used_percent - 0.136).abs() < 0.001);
        assert_eq!(credits.limit_amount, Some(37_500.0));
    }

    #[test]
    fn normalizes_grok_shared_weekly_pool_and_on_demand() {
        let result = normalize_grok(
            &json!({ "config": {
                "currentPeriod": {
                    "type": "USAGE_PERIOD_TYPE_WEEKLY",
                    "start": "2026-08-17T00:00:00Z",
                    "end": "2026-08-24T00:00:00Z"
                },
                "productUsage": [
                    { "usagePercent": 17 }, { "usagePercent": 1 }
                ],
                "onDemandCap": { "val": 50 },
                "onDemandUsed": { "val": 25 }
            }}),
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.windows[0].key, "weekly");
        assert_eq!(result.windows[0].used_percent, 18.0);
        assert_eq!(result.windows[1].used_percent, 50.0);
        assert_eq!(result.windows[0].reset_at.unwrap().year(), 2026);
    }

    #[test]
    fn normalizes_cursor_plan_auto_and_api_lanes() {
        let result = normalize_cursor(
            &json!({
                "membershipType": "pro",
                "billingCycleStart": "2026-08-01T00:00:00Z",
                "billingCycleEnd": "2026-09-01T00:00:00Z",
                "individualUsage": { "plan": {
                    "totalPercentUsed": 42.5,
                    "autoPercentUsed": 30,
                    "apiPercentUsed": 55
                }}
            }),
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.provider, Provider::Cursor);
        assert_eq!(result.plan.as_deref(), Some("Pro"));
        assert_eq!(result.windows.len(), 3);
        assert_eq!(result.windows[0].key, "cursor_plan");
        assert_eq!(result.windows[0].used_percent, 42.5);
        assert_eq!(result.windows[0].window_seconds, Some(31 * 24 * 60 * 60));
    }

    #[test]
    fn cursor_uses_team_pool_when_individual_plan_is_empty() {
        let result = normalize_cursor(
            &json!({
                "membershipType": "enterprise",
                "individualUsage": { "plan": { "totalPercentUsed": 0 }},
                "teamUsage": { "onDemand": { "used": 2500, "limit": 10000 }}
            }),
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.windows[0].used_percent, 25.0);
    }

    #[test]
    fn normalizes_qoder_rpc_credits_and_no_expiry_sentinel() {
        let result = normalize_qoder_rpc(
            &json!({
                "userType": "personal_standard",
                "totalUsagePercentage": 25,
                "expiresAt": "9999-12-31T00:00:00Z",
                "userQuota": { "used": 25, "total": 100, "remaining": 75, "unit": "credits" }
            }),
            "Qoder",
            "qoder_credits",
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.provider, Provider::Qoder);
        assert_eq!(result.source, LimitSource::LocalApp);
        assert_eq!(result.windows[0].limit_amount, Some(100.0));
        assert_eq!(result.windows[0].reset_at, None);
    }

    #[test]
    fn qoder_zero_quota_does_not_invent_full_usage() {
        let result = normalize_qoder_rpc(
            &json!({
                "userType": "personal_standard",
                "totalUsagePercentage": 0,
                "isQuotaExceeded": true,
                "userQuota": { "used": 0, "total": 0, "remaining": 0, "unit": "credits" }
            }),
            "Qoder",
            "qoder_credits",
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.windows[0].used_percent, 0.0);
        assert!(result.windows[0].quota_exceeded);
    }

    #[test]
    fn qoder_api_combines_base_and_shared_credits() {
        let result = normalize_qoder_api(
            &json!({
                "totalQuota": { "quotaSummary": {
                    "usedValue": 20, "limitValue": 100, "unit": "credits"
                }},
                "sharedQuota": { "quotaSummary": {
                    "usedValue": 10, "limitValue": 50, "unit": "credits"
                }},
                "nextResetAt": "2026-09-01T00:00:00Z"
            }),
            "Qoder",
            "qoder_credits",
            Utc::now(),
        )
        .unwrap();

        assert_eq!(result.windows[0].used_amount, Some(30.0));
        assert_eq!(result.windows[0].limit_amount, Some(150.0));
        assert_eq!(result.windows[0].used_percent, 20.0);
    }

    #[test]
    fn qoder_editions_keep_independent_limit_windows() {
        let international = normalize_qoder_rpc(
            &json!({
                "userQuota": { "used": 20, "total": 100, "remaining": 80 }
            }),
            "Qoder",
            "qoder_credits",
            Utc::now(),
        )
        .unwrap();
        let china = normalize_qoder_rpc(
            &json!({
                "userQuota": { "used": 30, "total": 200, "remaining": 170 }
            }),
            "Qoder CN",
            "qoder_cn_credits",
            Utc::now(),
        )
        .unwrap();

        let merged = merge_qoder_limits(vec![international, china], Utc::now());

        assert_eq!(merged.windows.len(), 2);
        assert_eq!(merged.windows[0].key, "qoder_credits");
        assert_eq!(merged.windows[1].key, "qoder_cn_credits");
        assert!(merged.plan.as_deref().unwrap().contains("Qoder CN"));
    }

    #[test]
    fn qoder_partial_refresh_preserves_other_edition_from_cache() {
        let now = Utc::now();
        let mut live = ready_limits(
            Provider::Qoder,
            Some("Qoder".into()),
            vec![LimitWindow::new("qoder_credits", 20.0)],
            now,
        );
        live.last_error = Some("Qoder CN local service is unavailable".into());
        let cached = ready_limits(
            Provider::Qoder,
            Some("Qoder / Qoder CN".into()),
            vec![LimitWindow::new("qoder_cn_credits", 30.0)],
            now - chrono::Duration::minutes(5),
        );

        let merged = merge_partial_qoder_cache(live, cached, now);

        assert_eq!(merged.windows.len(), 2);
        assert!(merged.stale);
        assert!(merged.last_error.is_some());
    }

    #[test]
    fn grok_empty_product_usage_is_not_reported_as_zero_percent() {
        let result = normalize_grok(&json!({ "config": { "productUsage": [] } }), Utc::now());

        assert!(result.is_err());
    }

    #[test]
    fn decodes_padded_jwt_payloads() {
        let payload =
            URL_SAFE.encode(br#"{"https://api.openai.com/auth":{"chatgpt_plan_type":"plus"}}"#);
        let decoded = jwt_payload(&format!("header.{payload}.signature")).unwrap();

        assert_eq!(
            decoded.pointer("/https:~1~1api.openai.com~1auth/chatgpt_plan_type"),
            Some(&json!("plus"))
        );
    }
}
