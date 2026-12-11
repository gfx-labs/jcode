//! Shared Jev typed Decisions transport, separate from chat completions.
//!
//! Configured hosted routes retain explicit endpoint and model overrides.
//! Subscription/BYOK selections bind credentials to provider endpoints. The Jcode route uses
//! the configured trusted account gateway, and checks its live purpose-specific
//! capability before each evaluation. Credential presence is not entitlement.

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, Response, Url};
use serde_json::{Map, Value, json};
use std::time::Duration;

mod laya;
use laya::{configured_laya_base, laya_endpoint, resolve_laya_with, should_bypass_proxy};

/// Privacy-safe classification for continuous listeners, independent of diagnostic text.
#[derive(Clone, Copy, Debug)]
pub enum DecisionTransportFailure {
    Network,
    Http(u16),
}

impl std::fmt::Display for DecisionTransportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network => f.write_str("Jev network request failed"),
            Self::Http(status) => write!(f, "Jev returned HTTP {status}"),
        }
    }
}
impl std::error::Error for DecisionTransportFailure {}

const PROVIDER_ENV: &str = "JCODE_MEMORY_JEV_PROVIDER";
const BROWSER_PROVIDER_ENV: &str = "JCODE_BROWSER_JEV_PROVIDER";
const VOICE_PROVIDER_ENV: &str = "JCODE_VOICE_JEV_PROVIDER";
const LAYA_BASE_URL_ENV: &str = "JCODE_LAYA_BASE_URL";
const LAYA_DEFAULT_BASE: &str = "http://127.0.0.1:8080";
pub const DEFAULT_MEMORY_JEV_MODEL: &str = "typesafe/jev-1.13";
const MAX_REQUEST_BYTES: usize = 80 * 1024;
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_ME_BYTES: usize = 16 * 1024;
pub(crate) const MAX_QUESTIONS: usize = 24;
/// Typesafe direct accepts far more (256 verified live on 2026-09-23). A voice
/// request has at most 26 questions, so it always fits in one round trip.
const TYPESAFE_MAX_QUESTIONS: usize = 64;

/// Typesafe latency is bimodal and sticky per connection: a connection is
/// served in ~150ms or 2-12s (measured live 2026-09-23). Voice waits on this
/// before inserting or sending, so duplicates on fresh connections race the
/// primary. Decisions are side-effect-free and cost fractions of a cent.
#[cfg(not(test))]
const VOICE_HEDGE_DELAYS: [Duration; 3] = [
    Duration::from_millis(300),
    Duration::from_millis(700),
    Duration::from_millis(1500),
];
#[cfg(test)]
const VOICE_HEDGE_DELAYS: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(150),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JevPurpose {
    Memory,
    Browser,
    Swarm,
    Voice,
}

impl JevPurpose {
    fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Browser => "browser",
            Self::Swarm => "swarm",
            Self::Voice => "voice",
        }
    }

    fn capability(self) -> &'static str {
        match self {
            Self::Memory => "memory_jev",
            Self::Browser => "browser_jev",
            Self::Swarm => unreachable!("configured-only Jev purpose"),
            // Voice uses the gateway's existing typed noul contract.
            Self::Voice => "memory_jev",
        }
    }

    fn selector_with(
        self,
        env: impl FnOnce(&str) -> Result<String, std::env::VarError>,
        memory_default: impl FnOnce() -> String,
    ) -> Result<String> {
        let key = match self {
            Self::Memory => PROVIDER_ENV,
            Self::Browser => BROWSER_PROVIDER_ENV,
            Self::Swarm => {
                bail!("This Jev purpose requires configured hosted settings")
            }
            Self::Voice => VOICE_PROVIDER_ENV,
        };
        match env(key) {
            Ok(value) => Ok(value),
            Err(std::env::VarError::NotPresent) => Ok(match self {
                Self::Memory => memory_default(),
                Self::Browser => "auto".into(),
                Self::Swarm => unreachable!("configured-only Jev purpose"),
                Self::Voice => "auto".into(),
            }),
            Err(_) => bail!("{key} must contain a valid provider name"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JevProvider {
    OpenRouter,
    TypeSafe,
    /// Hosted OpenJev (api.openjev.sh), wire compatible with TypeSafe's
    /// `/v1/systemone`. Explicit selection only, never part of `auto`.
    OpenJev,
    Laya,
    Aimlapi,
    Jcode,
}

impl JevProvider {
    fn name(self) -> &'static str {
        match self {
            Self::OpenRouter => "openrouter",
            Self::TypeSafe => "typesafe",
            Self::OpenJev => "openjev",
            Self::Laya => "laya",
            Self::Aimlapi => "aimlapi",
            Self::Jcode => "jcode",
        }
    }

    fn credentials(self) -> (&'static str, &'static str) {
        match self {
            Self::OpenRouter => ("OPENROUTER_API_KEY", "openrouter.env"),
            Self::TypeSafe => ("TYPESAFE_API_KEY", "typesafe.env"),
            Self::OpenJev => ("OPENJEV_API_KEY", "openjev.env"),
            Self::Laya => ("LAYA_API_KEY", "laya.env"),
            Self::Aimlapi => ("AIMLAPI_API_KEY", "aimlapi.env"),
            Self::Jcode => (
                crate::subscription_catalog::JCODE_API_KEY_ENV,
                crate::subscription_catalog::JCODE_ENV_FILE,
            ),
        }
    }

    fn max_questions(self) -> usize {
        match self {
            // OpenJev accepted 128 questions per request (verified 2026-10-02).
            Self::TypeSafe | Self::OpenJev | Self::Laya => TYPESAFE_MAX_QUESTIONS,
            _ => MAX_QUESTIONS,
        }
    }

    fn model(self) -> &'static str {
        match self {
            Self::OpenRouter | Self::Jcode => DEFAULT_MEMORY_JEV_MODEL,
            Self::TypeSafe => "jev-latest",
            Self::OpenJev => "openjev",
            Self::Laya => "laya-latest",
            Self::Aimlapi => "typesafe/jev",
        }
    }

    fn endpoint(self, gateway_base: &str) -> Result<String> {
        Ok(match self {
            Self::OpenRouter => "https://openrouter.ai/api/alpha/decisions".into(),
            Self::TypeSafe => "https://api.typesafe.ai/v1/systemone".into(),
            Self::OpenJev => "https://api.openjev.sh/v1/systemone".into(),
            Self::Laya => laya_endpoint(gateway_base)?,
            Self::Aimlapi => "https://api.aimlapi.com/v1/decisions".into(),
            Self::Jcode => format!("{}/decisions", trusted_gateway_base(gateway_base)?),
        })
    }
}

fn configured_model_override(purpose: JevPurpose) -> Option<String> {
    let (env, configured) = match purpose {
        JevPurpose::Memory => (
            "JCODE_MEMORY_JEV_MODEL",
            crate::config::config().agents.memory_jev_model.clone(),
        ),
        JevPurpose::Browser => (
            "JCODE_BROWSER_JEV_MODEL",
            crate::config::config().agents.browser_jev_model.clone(),
        ),
        JevPurpose::Voice => (
            "JCODE_VOICE_JEV_MODEL",
            crate::config::config().agents.voice_jev_model.clone(),
        ),
        JevPurpose::Swarm => return None,
    };
    resolve_model_override(jcode_env::var(env).ok(), configured)
}

fn resolve_model_override(
    environment: Option<String>,
    configured: Option<String>,
) -> Option<String> {
    environment
        .or(configured)
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
}

fn resolve_jev_model(purpose: JevPurpose, provider: JevProvider) -> String {
    configured_model_override(purpose).unwrap_or_else(|| provider.model().to_string())
}

/// The browser fallback label is shown when no decision request can be created.
pub fn browser_jev_model_label() -> String {
    resolve_jev_model(JevPurpose::Browser, JevProvider::OpenRouter)
}

/// Do not derive Debug: this contains a provider secret.
#[derive(Clone)]
pub struct JevClient {
    client: Client,
    /// Voice only. Typesafe speed is sticky per connection (a slow connection
    /// stays slow), so each hedge needs its own client and connection.
    hedge_clients: Vec<Client>,
    purpose: JevPurpose,
    provider: JevProvider,
    model_id: String,
    api_key: String,
    endpoint: String,
    me_endpoint: Option<String>,
}

impl JevClient {
    /// A configured credential route exists. This is not a health or entitlement
    /// probe. In particular, Jcode entitlement is checked live by `evaluate`.
    pub fn available() -> bool {
        Self::resolve(JevPurpose::Memory).is_ok()
    }

    pub fn new() -> Result<Self> {
        Self::for_purpose(JevPurpose::Memory)
    }

    /// Explicit browser routing opts into subscription/BYOK selection. Otherwise
    /// honor the shared hosted configuration, including its fail-closed policy.
    /// Memory configuration never overrides the browser route.
    pub fn for_browser() -> Result<Self> {
        if jcode_env::var_os(BROWSER_PROVIDER_ENV).is_some() {
            Self::for_purpose(JevPurpose::Browser)
        } else {
            let config = &crate::config::config().agents.jev;
            let settings = resolve_with_timeout(config, Duration::from_secs(25))?;
            Self::for_browser_settings(settings, &config.provider)
        }
    }

    /// Construct an explicitly configured browser route without probing or
    /// falling back to any other account. A valid hosted credential is required.
    pub fn for_browser_settings(settings: ResolvedJev, provider: &str) -> Result<Self> {
        Self::configured(settings, provider, JevPurpose::Browser)
    }

    /// Construct a configured hosted route for typed swarm decisions.
    /// Subscription routing is not supported for this purpose.
    pub fn for_swarm_settings(settings: ResolvedJev, provider: &str) -> Result<Self> {
        Self::configured(settings, provider, JevPurpose::Swarm)
    }

    fn configured(settings: ResolvedJev, provider: &str, purpose: JevPurpose) -> Result<Self> {
        let provider = match provider.trim().to_ascii_lowercase().as_str() {
            "typesafe" => JevProvider::TypeSafe,
            "openrouter" => JevProvider::OpenRouter,
            "openjev" => JevProvider::OpenJev,
            _ => bail!("Invalid configured Jev provider"),
        };
        let api_key = validated_credential(settings.api_key.as_deref())?;
        let client = client_builder_for(should_bypass_proxy(provider, &settings.endpoint))
            .timeout(settings.timeout)
            .build()
            .map_err(|_| anyhow!("Could not initialize the Jev decision client"))?;
        Ok(Self {
            client,
            purpose,
            provider,
            api_key,
            endpoint: settings.endpoint,
            me_endpoint: None,
            model_id: settings.model,
            hedge_clients: Vec::new(),
        })
    }

    /// Voice uses included Jcode access (whose gateway uses Typesafe directly),
    /// then Typesafe BYOK when no Jcode credential exists. Other provider keys and
    /// memory/browser configuration are ignored. JCODE_VOICE_JEV_PROVIDER may
    /// explicitly select typesafe or jcode. Evaluation never changes accounts.
    pub fn for_voice() -> Result<Self> {
        Self::for_purpose(JevPurpose::Voice)
    }

    fn for_purpose(purpose: JevPurpose) -> Result<Self> {
        let (provider, api_key, endpoint, me_endpoint) = Self::resolve(purpose)?;
        let bypass_proxy = should_bypass_proxy(provider, &endpoint);
        let build = || {
            client_builder_for(bypass_proxy)
                .build()
                .map_err(|_| anyhow!("Could not initialize the Jev decision client"))
        };
        let client = build()?;
        let hedge_clients = if purpose == JevPurpose::Voice {
            VOICE_HEDGE_DELAYS
                .iter()
                .map(|_| build())
                .collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        Ok(Self {
            client,
            hedge_clients,
            purpose,
            provider,
            model_id: resolve_jev_model(purpose, provider),
            api_key,
            endpoint,
            me_endpoint,
        })
    }

    fn resolve(purpose: JevPurpose) -> Result<(JevProvider, String, String, Option<String>)> {
        let selector = purpose.selector_with(
            |key| jcode_env::var(key),
            || crate::config::config().agents.memory_jev_provider.clone(),
        )?;
        // Unlike the API-key helper, this does not consult registered
        // cross-provider fallback resolvers or the shared compatible slot.
        let load = |env: &str, file: &str| {
            crate::provider_catalog::load_env_value_from_env_or_config(env, file)
        };
        let (provider, api_key) = if purpose == JevPurpose::Voice {
            resolve_voice_with(&selector, load)?
        } else {
            resolve_with(&selector, load)?
        };
        let base = match provider {
            JevProvider::Jcode => crate::subscription_api::configured_api_base(),
            JevProvider::Laya => configured_laya_base(),
            _ => String::new(),
        };
        let endpoint = provider.endpoint(&base)?;
        let me_endpoint = if provider == JevProvider::Jcode {
            Some(format!("{}/me", trusted_gateway_base(&base)?))
        } else {
            None
        };
        Ok((provider, api_key, endpoint, me_endpoint))
    }

    pub fn provider_name(&self) -> &str {
        self.provider.name()
    }

    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    /// Largest question batch this route accepts in one request.
    pub(crate) fn max_questions(&self) -> usize {
        self.provider.max_questions()
    }

    /// Return the full typed Decisions response, including provider usage.
    /// Never retries using another provider or account after an auth/billing
    /// failure. Callers own the relevance threshold and uncertainty policy.
    pub async fn evaluate(&self, state: Value, questions: Map<String, Value>) -> Result<Value> {
        self.evaluate_policy(state, questions, true).await
    }

    /// A single bounded classification, with no hedging or transient retries.
    /// Retains the same provider binding, entitlement and typed-answer checks.
    pub async fn evaluate_once(
        &self,
        state: Value,
        questions: Map<String, Value>,
    ) -> Result<Value> {
        self.evaluate_policy(state, questions, false).await
    }

    async fn evaluate_policy(
        &self,
        state: Value,
        questions: Map<String, Value>,
        retry: bool,
    ) -> Result<Value> {
        let body = request_body_with_model(
            self.purpose,
            self.provider,
            &self.model_id,
            state,
            &questions,
        )?;
        if let Some(endpoint) = &self.me_endpoint {
            let response = self
                .client
                .get(endpoint)
                .bearer_auth(&self.api_key)
                .timeout(crate::subscription_api::ME_FETCH_TIMEOUT)
                .send()
                .await
                .map_err(|_| {
                    anyhow!(DecisionTransportFailure::Network).context(format!(
                        "Could not verify Jcode {} entitlement; try again later",
                        self.purpose.name()
                    ))
                })?;
            let me = read_response(response, MAX_ME_BYTES, self.provider).await?;
            ensure!(
                me["capabilities"]
                    .get(self.purpose.capability())
                    .and_then(Value::as_bool)
                    == Some(true),
                "Jcode Jev {} is unavailable for this account or gateway. An active entitled subscription and a gateway with {} support are required. Configure a Jev BYOK provider to use your own account.",
                self.purpose.name(),
                self.purpose.capability()
            );
        }
        if retry && self.purpose == JevPurpose::Voice {
            let request_bytes = body.len();
            let value = self.send_hedged(body, &questions).await?;
            self.log_usage(questions.len(), request_bytes, &value);
            return Ok(value);
        }
        let request_bytes = body.len();
        let value = if retry {
            self.send(&self.endpoint, body).await?
        } else {
            let response = self
                .send_once(&self.client, &self.endpoint, body.into())
                .await?;
            read_response(response, MAX_RESPONSE_BYTES, self.provider).await?
        };
        validate_answers(&value, &questions).with_context(|| {
            format!(
                "Jev model '{}' returned an incompatible Decisions response",
                self.model_id
            )
        })?;
        self.log_usage(questions.len(), request_bytes, &value);
        Ok(value)
    }

    /// Content-free accounting for accepted responses only (failed, retried,
    /// and losing hedge attempts are not logged), so request volume and
    /// provider-reported token usage can be attributed per purpose.
    fn log_usage(&self, questions: usize, request_bytes: usize, response: &Value) {
        crate::logging::info(&usage_log_line(
            self.purpose,
            self.provider,
            questions,
            request_bytes,
            response,
        ));
    }

    /// Send once, then again on a fresh connection after each
    /// [`VOICE_HEDGE_DELAYS`] step while nothing has answered. The first valid
    /// answer wins and the rest are dropped. A primary failure returns at once,
    /// so auth/billing errors are never duplicated. Hedge failures are ignored
    /// while any other attempt is still pending.
    async fn send_hedged(&self, body: Vec<u8>, questions: &Map<String, Value>) -> Result<Value> {
        use futures::StreamExt;
        // All attempts send identical immutable wire bytes. Share their backing
        // rather than copying the full request for every hedge and retry.
        let body = bytes::Bytes::from(body);
        let attempt = |client: &Client, delay: Duration, primary: bool| {
            let body = body.clone();
            let client = client.clone();
            async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let result = async {
                    let value = self.send_with(&client, &self.endpoint, body).await?;
                    validate_answers(&value, questions).with_context(|| {
                        format!(
                            "Jev model '{}' returned an incompatible Decisions response",
                            self.model_id
                        )
                    })?;
                    Ok::<_, anyhow::Error>(value)
                }
                .await;
                (primary, result)
            }
        };
        let mut attempts = futures::stream::FuturesUnordered::new();
        attempts.push(attempt(&self.client, Duration::ZERO, true));
        for (client, delay) in self.hedge_clients.iter().zip(VOICE_HEDGE_DELAYS) {
            attempts.push(attempt(client, delay, false));
        }
        let mut hedge_error = None;
        while let Some((primary, result)) = attempts.next().await {
            match result {
                Ok(value) => return Ok(value),
                Err(error) if primary => return Err(error),
                Err(error) => hedge_error = Some(error),
            }
        }
        Err(hedge_error.unwrap_or_else(|| anyhow!("Jev decision request failed")))
    }

    async fn send(&self, endpoint: &str, body: Vec<u8>) -> Result<Value> {
        self.send_with(&self.client, endpoint, body.into()).await
    }

    /// Decisions requests are side-effect-free classifications, so transient
    /// overload responses (429/502/503/504/529) are retried with a short bounded
    /// backoff on the same provider and account. Auth, billing, redirect, and
    /// other failures are never retried and never fall back to another account.
    async fn send_with(
        &self,
        client: &Client,
        endpoint: &str,
        body: bytes::Bytes,
    ) -> Result<Value> {
        let mut attempt = 0;
        let limiter = rate_limiter(self.provider);
        let max_retries = match limiter {
            Some(_) => RATE_LIMITED_MAX_RETRIES,
            None => TRANSIENT_RETRY_DELAYS.len(),
        };
        loop {
            let response = match limiter {
                Some(limiter) => {
                    // Hold a concurrency slot only while the request is in flight,
                    // never during backoff sleeps.
                    let _permit = limiter.acquire().await;
                    self.send_once(client, endpoint, body.clone()).await?
                }
                None => self.send_once(client, endpoint, body.clone()).await?,
            };
            let status = response.status().as_u16();
            // A long Retry-After means a plan quota (hours), not overload.
            // Retrying cannot succeed, so surface the upgrade prompt at once.
            let long_wait = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .is_some_and(|secs| Duration::from_secs(secs) > MAX_RETRY_AFTER);
            if attempt < max_retries && is_transient_status(status) && !long_wait {
                let server_delay = retry_after(&response);
                let delay = match limiter {
                    Some(limiter) => {
                        // Retry-After is a floor; exponential backoff with jitter
                        // spreads concurrent callers so they do not retry in lockstep.
                        let delay =
                            rate_limited_backoff(attempt).max(server_delay.unwrap_or_default());
                        if status == 429 {
                            // Pause every OpenJev caller in this process, not just this one.
                            limiter.cool_down(server_delay.unwrap_or(delay));
                        }
                        delay
                    }
                    None => server_delay.unwrap_or(TRANSIENT_RETRY_DELAYS[attempt]),
                };
                attempt += 1;
                crate::logging::info(&format!(
                    "Jev {} returned HTTP {status}; retry {attempt}/{} in {}ms",
                    self.provider.name(),
                    max_retries,
                    delay.as_millis()
                ));
                tokio::time::sleep(delay).await;
                continue;
            }
            if status == 400 || status == 404 {
                bail!(
                    "Jev request for model '{}' returned HTTP {status}; verify the model supports the selected Decisions endpoint",
                    self.model_id
                );
            }
            return read_response(response, MAX_RESPONSE_BYTES, self.provider).await;
        }
    }

    async fn send_once(
        &self,
        client: &Client,
        endpoint: &str,
        body: bytes::Bytes,
    ) -> Result<Response> {
        let mut request = client
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        if self.provider == JevProvider::Jcode && self.purpose == JevPurpose::Browser {
            // The gateway budgets browser handoffs separately so background
            // memory recall cannot exhaust interactive browsing.
            request = request.header("X-Jcode-Jev-Purpose", "browser");
        }
        if self.provider == JevProvider::OpenRouter {
            request = request.header("HTTP-Referer", "https://jcode.sh").header(
                "X-Title",
                match self.purpose {
                    JevPurpose::Memory => "Jcode Memory",
                    JevPurpose::Browser => "Jcode Browser",
                    JevPurpose::Swarm => "Jcode Swarm",
                    JevPurpose::Voice => "Jcode Voice",
                },
            );
        }
        request.send().await.map_err(|_| {
            anyhow!(DecisionTransportFailure::Network)
                .context("Jev decision request failed or timed out; check the selected provider")
        })
    }
}

#[cfg(not(test))]
const TRANSIENT_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(600), Duration::from_millis(1800)];
#[cfg(test)]
const TRANSIENT_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(1), Duration::from_millis(1)];
const MAX_RETRY_AFTER: Duration = Duration::from_secs(5);

/// OpenJev's hosted API allows about 6 requests per second per key (bursts of
/// 15 parallel requests saw 429s with `Retry-After: 1`, measured 2026-10-02).
/// Every Jev consumer shares one daemon process, so one process-wide limiter
/// keeps the whole client under the limit with headroom.
const OPENJEV_MAX_IN_FLIGHT: usize = 2;
const OPENJEV_MIN_INTERVAL: Duration = Duration::from_millis(200);
const RATE_LIMITED_MAX_RETRIES: usize = 4;
#[cfg(not(test))]
const RATE_LIMITED_BACKOFF_BASE: Duration = Duration::from_millis(500);
#[cfg(test)]
const RATE_LIMITED_BACKOFF_BASE: Duration = Duration::from_millis(1);

/// Exponential backoff (base, 2x, 4x, ...) plus up to 50% random jitter.
fn rate_limited_backoff(attempt: usize) -> Duration {
    let base = RATE_LIMITED_BACKOFF_BASE * (1u32 << attempt.min(6));
    let jitter = rand::random_range(0.0..0.5);
    base.mul_f64(1.0 + jitter)
}

/// Paces request starts to a minimum interval, caps requests in flight, and
/// lets a 429 push the next allowed start out for every caller.
///
/// Pacing is shared by every jcode process for this user (several daemons,
/// self-dev servers, `jcode run`), because the provider limit is per key, not
/// per process. The next allowed start time lives in a small file under the
/// runtime dir, updated under an exclusive `flock`. If that file cannot be
/// used, pacing falls back to this process only.
struct RateLimiter {
    in_flight: tokio::sync::Semaphore,
    next_start: std::sync::Mutex<std::time::SystemTime>,
    interval: Duration,
    shared: Option<std::path::PathBuf>,
}

type Clock = std::time::SystemTime;

impl RateLimiter {
    fn new(max_in_flight: usize, interval: Duration, shared: Option<std::path::PathBuf>) -> Self {
        Self {
            in_flight: tokio::sync::Semaphore::new(max_in_flight),
            next_start: std::sync::Mutex::new(std::time::UNIX_EPOCH),
            interval,
            shared,
        }
    }

    async fn acquire(&self) -> tokio::sync::SemaphorePermit<'_> {
        let permit = self
            .in_flight
            .acquire()
            .await
            .expect("rate limiter semaphore is never closed");
        let interval = self.interval;
        let wait = self.update(|next, now| {
            let start = next.max(now);
            (
                start + interval,
                start.duration_since(now).unwrap_or_default(),
            )
        });
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        permit
    }

    fn cool_down(&self, delay: Duration) {
        self.update(|next, now| (next.max(now + delay), ()));
    }

    /// Atomically read-modify-write the next allowed start time, shared across
    /// processes when possible. `f(next, now)` returns `(new_next, result)`.
    fn update<T>(&self, f: impl Fn(Clock, Clock) -> (Clock, T)) -> T {
        // The in-process mutex also serializes this process's file access.
        let mut local = self.next_start.lock().unwrap_or_else(|e| e.into_inner());
        let now = Clock::now();
        if let Some(path) = &self.shared {
            match shared_update(path, *local, now, &f) {
                Ok((next, result)) => {
                    *local = next;
                    return result;
                }
                Err(error) => crate::logging::warn(&format!(
                    "Jev rate limiter falling back to per-process pacing: {error}"
                )),
            }
        }
        let (next, result) = f(*local, now);
        *local = next;
        result
    }
}

/// Read, update, and write the shared next-start time under an exclusive lock.
/// The file holds Unix epoch milliseconds as ASCII. The local value is a floor,
/// so a deleted or corrupt file never lets this process exceed its own pacing.
/// Holders never sleep while locked; the critical section is a few syscalls.
#[cfg(unix)]
fn shared_update<T>(
    path: &std::path::Path,
    local: Clock,
    now: Clock,
    f: &impl Fn(Clock, Clock) -> (Clock, T),
) -> std::io::Result<(Clock, T)> {
    use std::io::{Read, Seek, Write};
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    file.lock()?;
    let mut text = String::new();
    let _ = file.read_to_string(&mut text);
    let stored = text
        .trim()
        .parse::<u64>()
        .ok()
        .map(|ms| std::time::UNIX_EPOCH + Duration::from_millis(ms))
        // Ignore values implausibly far ahead (clock jumps, corruption).
        .filter(|at| *at <= now + Duration::from_secs(60))
        .unwrap_or(std::time::UNIX_EPOCH);
    let (next, result) = f(stored.max(local), now);
    let millis = next
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(millis.to_string().as_bytes())?;
    // Dropping the file closes it and releases the lock.
    Ok((next, result))
}

#[cfg(not(unix))]
fn shared_update<T>(
    _path: &std::path::Path,
    _local: Clock,
    _now: Clock,
    _f: &impl Fn(Clock, Clock) -> (Clock, T),
) -> std::io::Result<(Clock, T)> {
    Err(std::io::Error::other("cross-process pacing is unix-only"))
}

fn rate_limiter(provider: JevProvider) -> Option<&'static RateLimiter> {
    static OPENJEV: std::sync::OnceLock<RateLimiter> = std::sync::OnceLock::new();
    (provider == JevProvider::OpenJev).then(|| {
        OPENJEV.get_or_init(|| {
            // Unit tests never share pacing state with a live jcode.
            let shared =
                (!cfg!(test)).then(|| jcode_storage::runtime_dir().join("jcode-openjev-ratelimit"));
            RateLimiter::new(OPENJEV_MAX_IN_FLIGHT, OPENJEV_MIN_INTERVAL, shared)
        })
    })
}

fn is_transient_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504 | 529)
}

/// Honor a short numeric Retry-After. Long waits fail fast instead of
/// stalling the caller beyond the bounded retry budget.
fn retry_after(response: &Response) -> Option<Duration> {
    let secs: u64 = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let delay = Duration::from_secs(secs);
    if cfg!(test) {
        return Some(Duration::from_millis(1));
    }
    (delay <= MAX_RETRY_AFTER).then_some(delay)
}

#[cfg(test)]
fn client_builder() -> reqwest::ClientBuilder {
    client_builder_for(false)
}

fn client_builder_for(bypass_proxy: bool) -> reqwest::ClientBuilder {
    let builder = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(25))
        .redirect(reqwest::redirect::Policy::none());
    if bypass_proxy {
        builder.no_proxy()
    } else {
        builder
    }
}

#[path = "jev/route_resolution.rs"]
mod route_resolution;
use route_resolution::{resolve_voice_with, resolve_with, trusted_gateway_base};
#[cfg(test)]
fn request_body(
    provider: JevProvider,
    state: Value,
    questions: &Map<String, Value>,
) -> Result<Vec<u8>> {
    request_body_for(JevPurpose::Memory, provider, state, questions)
}

#[cfg(test)]
fn request_body_for(
    purpose: JevPurpose,
    provider: JevProvider,
    state: Value,
    questions: &Map<String, Value>,
) -> Result<Vec<u8>> {
    request_body_with_model(purpose, provider, provider.model(), state, questions)
}

/// Build the per-request usage line. Only an allowlist of non-negative integer
/// usage fields is read; any other provider data, including strings, nested
/// objects, and answers, never reaches the log.
fn usage_log_line(
    purpose: JevPurpose,
    provider: JevProvider,
    questions: usize,
    request_bytes: usize,
    response: &Value,
) -> String {
    let token = |key: &str| {
        response
            .get("usage")
            .and_then(|usage| usage.get(key))
            .and_then(Value::as_u64)
            .map_or_else(|| "none".to_string(), |value| value.to_string())
    };
    format!(
        "Jev usage purpose={} provider={} questions={questions} request_bytes={request_bytes} input_tokens={} output_tokens={}",
        purpose.name(),
        provider.name(),
        token("input_tokens"),
        token("output_tokens"),
    )
}

fn request_body_with_model(
    purpose: JevPurpose,
    provider: JevProvider,
    model: &str,
    state: Value,
    questions: &Map<String, Value>,
) -> Result<Vec<u8>> {
    ensure!(
        provider != JevProvider::Jcode
            || matches!(
                purpose,
                JevPurpose::Memory | JevPurpose::Browser | JevPurpose::Voice
            ),
        "Jcode subscription does not support this Jev purpose"
    );

    if purpose == JevPurpose::Browser {
        ensure!(
            questions.len() == 1
                && questions.get("action").is_some_and(|question| {
                    question["type"] == "choice"
                        && question["instructions"]
                            .as_str()
                            .is_some_and(|s| !s.trim().is_empty())
                        && question["criteria"].as_object().is_some_and(|criteria| {
                            (2..=255).contains(&criteria.len())
                                && criteria.values().all(Value::is_string)
                        })
                }),
            "Browser Decisions requires exactly one action choice question with text instructions and 2 to 255 text criteria"
        );
    }
    ensure!(
        state.is_string() || state.is_object() || state.is_array(),
        "Jev state must be text, an object, or an array"
    );
    ensure!(
        (1..=provider.max_questions()).contains(&questions.len()),
        "Jev requests require between 1 and {} questions",
        provider.max_questions()
    );
    for (id, question) in questions {
        ensure!(!id.is_empty() && id.len() <= 64, "Invalid Jev question ID");
        let instructions = &question["instructions"];
        ensure!(
            instructions.is_string() || instructions.is_object() || instructions.is_array(),
            "Jev questions require instructions"
        );
        match question["type"].as_str() {
            Some("noul") => {}
            Some("choice") => {
                let criteria = question["criteria"].as_object();
                ensure!(
                    criteria.is_some_and(|criteria| {
                        (2..=255).contains(&criteria.len())
                            && criteria.values().all(|v| v.is_string() || v.is_null())
                    }),
                    "Jev choice questions require 2 to 255 described options"
                );
            }
            Some("score") => ensure!(
                question["criteria"].as_array().is_some_and(|criteria| {
                    (2..=255).contains(&criteria.len()) && criteria.iter().all(Value::is_string)
                }),
                "Jev score questions require 2 to 255 level descriptions"
            ),
            _ => bail!("Unsupported Jev question type; expected noul, choice, or score"),
        }
        if provider == JevProvider::Jcode && purpose != JevPurpose::Browser {
            ensure!(
                question["type"] == "noul"
                    && instructions.as_str().is_some_and(|s| !s.trim().is_empty())
                    && question["criteria"]["true"].is_string()
                    && question["criteria"]["false"].is_string(),
                "Jcode memory Decisions supports noul questions with text instructions and true/false criteria"
            );
        }
    }
    // String state is accepted by every provider and preserves the existing
    // OpenRouter Decisions wire contract. Direct providers retain structured data.
    let state =
        if matches!(provider, JevProvider::OpenRouter | JevProvider::Jcode) && !state.is_string() {
            Value::String(serde_json::to_string(&state).map_err(|_| anyhow!("Invalid Jev state"))?)
        } else {
            state
        };
    let body = serde_json::to_vec(&json!({
        "model": model, "state": state, "questions": questions
    }))
    .map_err(|_| anyhow!("Could not encode Jev request"))?;
    ensure!(
        body.len() <= MAX_REQUEST_BYTES,
        "Jev request exceeds the bounded context size"
    );
    Ok(body)
}

/// Parse the gateway's plan-quota body. Only trusted, bounded fields are kept,
/// and the upgrade link must be an https jcode.sh URL so a compromised or
/// misconfigured gateway cannot inject an arbitrary link into the UI.
async fn read_quota_exceeded(
    response: Response,
) -> Option<crate::subscription_notice::QuotaExceeded> {
    let bytes = response.bytes().await.ok()?;
    if bytes.len() > 4096 {
        return None;
    }
    let body: Value = serde_json::from_slice(&bytes).ok()?;
    let error = body.get("error")?;
    if error.get("code")?.as_str()? != "quota_exceeded" {
        return None;
    }
    let text = |key: &str| {
        error
            .get(key)
            .and_then(Value::as_str)
            .map(|value| value.chars().take(300).collect::<String>())
    };
    let upgrade_url = text("upgrade_url").filter(|url| {
        url.starts_with("https://jcode.sh/") || url.starts_with("https://www.jcode.sh/")
    });
    Some(crate::subscription_notice::QuotaExceeded {
        feature: text("purpose").unwrap_or_else(|| "decision".into()),
        tier: text("tier"),
        upgrade_tier: text("upgrade_tier"),
        upgrade_url,
        resets_at: text("resets_at"),
    })
}

async fn read_response(
    mut response: Response,
    limit: usize,
    provider: JevProvider,
) -> Result<Value> {
    let status = response.status();
    if !status.is_success() {
        if provider == JevProvider::Jcode && status.as_u16() == 429 {
            if let Some(quota) = read_quota_exceeded(response).await {
                crate::subscription_notice::record(quota.clone());
                return Err(quota.into());
            }
            return Err(anyhow!(DecisionTransportFailure::Http(429)).context(
                "Jev returned HTTP 429: selected provider is rate limited or overloaded; try again later"
            ));
        }
        let hint = match status.as_u16() {
            401 => "selected provider credential is invalid or revoked",
            403 => "selected provider denied access or the account is not entitled",
            402 => "selected provider credits or account spending limit are exhausted",
            404 => "selected gateway does not support this Jev endpoint",
            429 | 529 => "selected provider is rate limited or overloaded; try again later",
            300..=399 => "redirect refused to protect provider credentials",
            _ => "selected provider is unavailable or rejected the request",
        };
        return Err(anyhow!(DecisionTransportFailure::Http(status.as_u16()))
            .context(format!("Jev returned HTTP {}: {hint}", status.as_u16())));
    }
    ensure!(
        !response
            .content_length()
            .is_some_and(|length| length > limit as u64),
        "Jev response exceeds the bounded response size"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| {
        anyhow!(DecisionTransportFailure::Network).context("Could not read Jev response")
    })? {
        ensure!(
            bytes.len().saturating_add(chunk.len()) <= limit,
            "Jev response exceeds the bounded response size"
        );
        bytes.extend_from_slice(&chunk);
    }
    // Never retain serde's diagnostic, which can quote untrusted response data.
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("Jev returned invalid response JSON"))
}

fn validate_answers(value: &Value, questions: &Map<String, Value>) -> Result<()> {
    let answers = value["answers"]
        .as_object()
        .ok_or_else(|| anyhow!("Jev returned no typed answers"))?;
    ensure!(
        answers.len() == questions.len(),
        "Jev returned an incomplete or unexpected answer set"
    );
    for (id, question) in questions {
        let answer = answers
            .get(id)
            .ok_or_else(|| anyhow!("Jev omitted a requested answer"))?;
        ensure!(
            answer["type"] == question["type"],
            "Jev answer type does not match its question"
        );
        if question["type"] == "choice" {
            ensure!(
                answer["choice"].as_str().is_some_and(|choice| {
                    question["criteria"]
                        .as_object()
                        .is_some_and(|criteria| criteria.contains_key(choice))
                }),
                "Jev returned a choice that was not offered"
            );
        }
        if question["type"] == "noul" {
            ensure!(
                answer["noul"]
                    .as_f64()
                    .is_some_and(|v| v.is_finite() && (0.0..=1.0).contains(&v)),
                "Jev returned an invalid noul probability"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    pub(super) fn questions() -> Map<String, Value> {
        json!({"m0": {"type": "noul", "instructions": "Is this memory relevant?", "criteria": {"true": "Useful", "false": "Irrelevant"}}})
            .as_object().unwrap().clone()
    }

    pub(super) fn response() -> Value {
        json!({"answers": {"m0": {"type": "noul", "noul": 0.91}}, "usage": {"input_tokens": 123, "output_tokens": 4}})
    }

    pub(super) fn browser_questions() -> Map<String, Value> {
        json!({"action": {"type": "choice", "instructions": "Choose the next browser action", "criteria": {"click": "Click the button", "stop": "Return control"}}})
            .as_object().unwrap().clone()
    }

    #[test]
    fn voice_routes_independently_to_subscription_or_typesafe_only() {
        let selector = JevPurpose::Voice
            .selector_with(
                |key| {
                    assert_eq!(key, VOICE_PROVIDER_ENV);
                    Err(std::env::VarError::NotPresent)
                },
                || panic!("voice must ignore memory configuration"),
            )
            .unwrap();
        assert_eq!(selector, "auto");
        assert_eq!(
            JevPurpose::Voice
                .selector_with(
                    |key| {
                        assert_eq!(key, VOICE_PROVIDER_ENV);
                        Ok("typesafe".into())
                    },
                    || panic!()
                )
                .unwrap(),
            "typesafe"
        );
        for (available, expected) in [
            ("JCODE_API_KEY", JevProvider::Jcode),
            ("TYPESAFE_API_KEY", JevProvider::TypeSafe),
        ] {
            let (provider, _) = resolve_voice_with(&selector, |env, _| {
                assert!(matches!(env, "JCODE_API_KEY" | "TYPESAFE_API_KEY"));
                (env == available).then(|| "test-key".into())
            })
            .unwrap();
            assert_eq!(provider, expected);
        }
        assert_eq!(
            resolve_voice_with("auto", |_, _| Some("present".into()))
                .unwrap()
                .0,
            JevProvider::Jcode
        );
        let (provider, _) = resolve_voice_with("typesafe", |env, file| {
            assert_eq!((env, file), ("TYPESAFE_API_KEY", "typesafe.env"));
            Some("typesafe-test-key".into())
        })
        .unwrap();
        assert_eq!(provider, JevProvider::TypeSafe);
        assert_eq!(provider.model(), "jev-latest");
        assert_eq!(
            provider.endpoint("").unwrap(),
            "https://api.typesafe.ai/v1/systemone"
        );
        let (provider, _) = resolve_voice_with("laya", |_, _| None).unwrap();
        assert_eq!(provider, JevProvider::Laya);
        assert_eq!(provider.model(), "laya-latest");
        assert_eq!(
            provider.endpoint("").unwrap(),
            "http://127.0.0.1:8080/v1/systemone"
        );
        for selector in ["auto", "typesafe", "jcode"] {
            let error = resolve_voice_with(selector, |env, _| {
                assert!(matches!(env, "JCODE_API_KEY" | "TYPESAFE_API_KEY"));
                // Other credentials cannot make this route available.
                (env == "OPENROUTER_API_KEY" || env == "AIMLAPI_API_KEY")
                    .then(|| "other-account-key".into())
            })
            .unwrap_err();
            assert!(!error.to_string().contains("OPENROUTER_API_KEY"));
            assert!(!error.to_string().contains("AIMLAPI_API_KEY"));
        }
        for selector in ["openrouter", "aimlapi", ""] {
            assert!(
                resolve_voice_with(selector, |_, _| panic!(
                    "invalid voice route must not load keys"
                ))
                .is_err()
            );
        }
        assert_eq!(JevPurpose::Voice.capability(), "memory_jev");
    }

    #[test]
    fn purpose_selectors_are_independent_and_browser_defaults_to_subscription_first() {
        let env = |key: &str| match key {
            PROVIDER_ENV => Ok("typesafe".into()),
            BROWSER_PROVIDER_ENV => Ok("openrouter".into()),
            _ => panic!("unexpected configuration lookup"),
        };
        assert_eq!(
            JevPurpose::Memory.selector_with(env, || panic!()).unwrap(),
            "typesafe"
        );
        assert_eq!(
            JevPurpose::Browser.selector_with(env, || panic!()).unwrap(),
            "openrouter"
        );
        let selector = JevPurpose::Browser
            .selector_with(
                |key| {
                    assert_eq!(key, BROWSER_PROVIDER_ENV);
                    Err(std::env::VarError::NotPresent)
                },
                || panic!("browser must not consult memory config"),
            )
            .unwrap();
        assert_eq!(selector, "auto");
        assert_eq!(
            resolve_with(&selector, |_, _| Some("present".into()))
                .unwrap()
                .0,
            JevProvider::Jcode
        );
        assert_eq!(
            JevPurpose::Memory
                .selector_with(
                    |key| {
                        assert_eq!(key, PROVIDER_ENV);
                        Err(std::env::VarError::NotPresent)
                    },
                    || "aimlapi".into(),
                )
                .unwrap(),
            "aimlapi"
        );
        for purpose in [JevPurpose::Memory, JevPurpose::Browser] {
            assert!(
                purpose
                    .selector_with(
                        |_| Err(std::env::VarError::NotUnicode("invalid".into())),
                        || panic!("invalid override must not use defaults"),
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn browser_choice_contract_is_distinct_from_memory_noul() {
        let valid = browser_questions();
        for provider in [
            JevProvider::Jcode,
            JevProvider::OpenRouter,
            JevProvider::TypeSafe,
            JevProvider::Aimlapi,
        ] {
            assert!(request_body_for(JevPurpose::Browser, provider, json!("page"), &valid).is_ok());
            assert!(
                request_body_for(JevPurpose::Browser, provider, json!("page"), &questions())
                    .is_err()
            );
            for invalid in [
                json!({}),
                json!({"pick": valid["action"]}),
                json!({"action": valid["action"], "extra": valid["action"]}),
                json!({"action": {"type": "noul", "instructions": "Pick", "criteria": {"a": "A", "b": "B"}}}),
                json!({"action": {"type": "choice", "instructions": {}, "criteria": {"a": "A", "b": "B"}}}),
                json!({"action": {"type": "choice", "instructions": "  ", "criteria": {"a": "A", "b": "B"}}}),
                json!({"action": {"type": "choice", "instructions": "Pick", "criteria": {"a": "A"}}}),
                json!({"action": {"type": "choice", "instructions": "Pick", "criteria": {"a": "A", "b": null}}}),
            ] {
                assert!(
                    request_body_for(
                        JevPurpose::Browser,
                        provider,
                        json!("page"),
                        invalid.as_object().unwrap()
                    )
                    .is_err(),
                    "{invalid}"
                );
            }
            for count in [255, 256] {
                let mut q = valid.clone();
                q.get_mut("action").unwrap()["criteria"] = Value::Object(
                    (0..count)
                        .map(|i| (i.to_string(), json!("option")))
                        .collect(),
                );
                assert_eq!(
                    request_body_for(JevPurpose::Browser, provider, json!("page"), &q).is_ok(),
                    count == 255
                );
            }
        }
        assert!(request_body(JevProvider::Jcode, json!("state"), &valid).is_err());
        assert!(request_body(JevProvider::Jcode, json!("state"), &questions()).is_ok());
    }

    fn configured_settings(endpoint: String) -> ResolvedJev {
        ResolvedJev {
            endpoint,
            model: "custom-jev".into(),
            api_key: Some("test-route-secret".into()),
            timeout: Duration::from_secs(2),
        }
    }

    fn configured_client(
        purpose: JevPurpose,
        settings: ResolvedJev,
        provider: &str,
    ) -> Result<JevClient> {
        match purpose {
            JevPurpose::Browser => JevClient::for_browser_settings(settings, provider),
            JevPurpose::Swarm => JevClient::for_swarm_settings(settings, provider),
            JevPurpose::Memory | JevPurpose::Voice => panic!("not a configured purpose"),
        }
    }

    #[test]
    fn configured_purposes_require_hosted_provider_and_valid_credentials() {
        for purpose in [JevPurpose::Browser, JevPurpose::Swarm] {
            for provider in ["local", "jcode", "subscription", "auto", "aimlapi"] {
                assert!(
                    configured_client(
                        purpose,
                        configured_settings("http://127.0.0.1:1/unused".into()),
                        provider
                    )
                    .is_err()
                );
            }
            for provider in ["typesafe", "openrouter", "openjev"] {
                for key in [
                    None,
                    Some(""),
                    Some("  "),
                    Some("\"\""),
                    Some("private-secret\r\nheader"),
                ] {
                    let mut settings = configured_settings("http://127.0.0.1:1/unused".into());
                    settings.api_key = key.map(str::to_owned);
                    let error = configured_client(purpose, settings, provider)
                        .err()
                        .unwrap();
                    assert!(!format!("{error:#}").contains("private-secret"));
                }
            }
        }
        // OpenJev is hosted and keyed: it binds only to its own credential and
        // never borrows another provider's key.
        let (provider, key) = resolve_with("openjev", |env, file| {
            assert_eq!((env, file), ("OPENJEV_API_KEY", "openjev.env"));
            Some("oj-key".into())
        })
        .unwrap();
        assert_eq!(provider, JevProvider::OpenJev);
        assert_eq!(key, "oj-key");
        assert_eq!(
            provider.endpoint("").unwrap(),
            "https://api.openjev.sh/v1/systemone"
        );
        assert_eq!(provider.model(), "openjev");
        assert!(resolve_with("openjev", |_, _| None).is_err());
        // `auto` must never select OpenJev implicitly.
        assert!(
            resolve_with("auto", |env, _| (env == "OPENJEV_API_KEY")
                .then(|| "oj-key".into()))
            .is_err()
        );
    }

    #[test]
    fn generic_choice_purposes_preserve_validation_without_browser_action_restriction() {
        let questions = json!({"route": {"type": "choice", "instructions": "Choose route", "criteria": {"a": "First", "b": "Second"}}}).as_object().unwrap().clone();
        for purpose in [JevPurpose::Swarm] {
            for provider in [JevProvider::TypeSafe, JevProvider::OpenRouter] {
                assert!(
                    request_body_for(purpose, provider, json!({"task": "test"}), &questions)
                        .is_ok()
                );
                assert!(
                    request_body_for(
                        purpose,
                        provider,
                        json!("x".repeat(MAX_REQUEST_BYTES)),
                        &questions
                    )
                    .is_err()
                );
                let mut invalid = questions.clone();
                invalid.get_mut("route").unwrap()["criteria"] = json!({"only": "One"});
                assert!(request_body_for(purpose, provider, json!("state"), &invalid).is_err());
            }
            assert!(
                request_body_for(purpose, JevProvider::Jcode, json!("state"), &questions).is_err()
            );
            assert!(
                purpose
                    .selector_with(|_| panic!("no subscription lookup"), || panic!())
                    .is_err()
            );
        }
        assert!(
            request_body_for(
                JevPurpose::Browser,
                JevProvider::TypeSafe,
                json!("state"),
                &questions
            )
            .is_err()
        );
        assert!(
            validate_answers(
                &json!({"answers": {"route": {"type": "choice", "choice": "a"}}}),
                &questions
            )
            .is_ok()
        );
        for choice in [json!("unoffered"), Value::Null, json!(7)] {
            assert!(
                validate_answers(
                    &json!({"answers": {"route": {"type": "choice", "choice": choice}}}),
                    &questions
                )
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn configured_generic_routes_use_shared_transport_and_attribution() {
        for (purpose, title) in [(JevPurpose::Swarm, "Jcode Swarm")] {
            for provider in ["typesafe", "openrouter"] {
                let questions = json!({"route": {"type": "choice", "instructions": "Choose route", "criteria": {"a": "First", "b": "Second"}}}).as_object().unwrap().clone();
                let answer = json!({"answers": {"route": {"type": "choice", "choice": "a", "confidence": 0.9}}});
                let (base, worker) = mock_server(vec![(200, answer.to_string(), vec![])]);
                let mut client = configured_client(
                    purpose,
                    configured_settings(format!("{base}/configured")),
                    provider,
                )
                .unwrap();
                client.client = client_builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(2))
                    .build()
                    .unwrap();
                assert_eq!(
                    client
                        .evaluate(json!({"task": "test"}), questions)
                        .await
                        .unwrap(),
                    answer
                );
                let requests = worker.join().unwrap();
                assert_eq!(requests.len(), 1);
                let request = &requests[0];
                assert!(request.starts_with("POST /configured "));
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains("authorization: bearer test-route-secret")
                );
                assert_eq!(
                    request
                        .to_ascii_lowercase()
                        .contains(&format!("x-title: {}", title.to_ascii_lowercase())),
                    provider == "openrouter"
                );
                let body: Value =
                    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(body["model"], "custom-jev");
                assert_eq!(body["state"].is_string(), provider == "openrouter");
            }
        }
    }

    #[tokio::test]
    async fn configured_generic_routes_preserve_response_guards() {
        for purpose in [JevPurpose::Swarm] {
            for (status, body, expected) in [
                (
                    307,
                    "private-provider-error test-route-secret".into(),
                    "redirect refused",
                ),
                (
                    401,
                    "private-provider-error test-route-secret".into(),
                    "HTTP 401",
                ),
                (
                    200,
                    "x".repeat(MAX_RESPONSE_BYTES + 1),
                    "bounded response size",
                ),
                (
                    200,
                    "private-provider-error".into(),
                    "invalid response JSON",
                ),
                (
                    200,
                    json!({"answers": {"action": {"type": "choice", "choice": "unoffered"}}})
                        .to_string(),
                    "not offered",
                ),
            ] {
                let (base, worker) = mock_server(vec![(
                    status,
                    body,
                    vec![("Location".into(), "http://127.0.0.1:1/never-follow".into())],
                )]);
                let mut client = configured_client(
                    purpose,
                    configured_settings(format!("{base}/configured")),
                    "typesafe",
                )
                .unwrap();
                client.client = client_builder().no_proxy().build().unwrap();
                let error = client
                    .evaluate(json!("private-state"), browser_questions())
                    .await
                    .unwrap_err();
                let detail = format!("{error:#}");
                assert!(detail.contains(expected), "{detail}");
                for secret in [
                    "private-provider-error",
                    "test-route-secret",
                    "private-state",
                ] {
                    assert!(!detail.contains(secret));
                }
                assert_eq!(worker.join().unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn resolver_keeps_provider_credentials_and_endpoints_isolated() {
        for (selector, expected, key, file, endpoint, model) in [
            (
                "openrouter",
                JevProvider::OpenRouter,
                "OPENROUTER_API_KEY",
                "openrouter.env",
                "https://openrouter.ai/api/alpha/decisions",
                "typesafe/jev-1.13",
            ),
            (
                "typesafe",
                JevProvider::TypeSafe,
                "TYPESAFE_API_KEY",
                "typesafe.env",
                "https://api.typesafe.ai/v1/systemone",
                "jev-latest",
            ),
            (
                "laya",
                JevProvider::Laya,
                "LAYA_API_KEY",
                "laya.env",
                "http://127.0.0.1:8080/v1/systemone",
                "laya-latest",
            ),
            (
                "aimlapi",
                JevProvider::Aimlapi,
                "AIMLAPI_API_KEY",
                "aimlapi.env",
                "https://api.aimlapi.com/v1/decisions",
                "typesafe/jev",
            ),
            (
                "jcode",
                JevProvider::Jcode,
                "JCODE_API_KEY",
                "jcode-subscription.env",
                "https://api.jcode.sh/v1/decisions",
                "typesafe/jev-1.13",
            ),
        ] {
            let (provider, secret) = resolve_with(selector, |env, env_file| {
                assert_eq!((env, env_file), (key, file));
                Some(format!("test-{selector}"))
            })
            .unwrap();
            assert_eq!(provider, expected);
            assert_eq!(secret, format!("test-{selector}"));
            assert_eq!(
                provider
                    .endpoint(if provider == JevProvider::Laya {
                        ""
                    } else {
                        "https://api.jcode.sh/v1/"
                    })
                    .unwrap(),
                endpoint
            );
            assert_eq!(provider.model(), model);
        }
        // Laya works without an API key on loopback and normalizes custom base URLs.
        let (provider, secret) = resolve_with("laya", |_, _| None).unwrap();
        assert_eq!(provider, JevProvider::Laya);
        assert!(secret.is_empty());
        assert_eq!(
            JevProvider::Laya.endpoint("http://127.0.0.1:8000").unwrap(),
            "http://127.0.0.1:8000/v1/systemone"
        );
        assert_eq!(
            JevProvider::Laya
                .endpoint("http://localhost:8080/v1")
                .unwrap(),
            "http://localhost:8080/v1/systemone"
        );
        assert_eq!(
            JevProvider::Laya
                .endpoint("http://100.87.178.69:8000")
                .unwrap(),
            "http://100.87.178.69:8000/v1/systemone"
        );
        assert_eq!(
            JevProvider::Laya
                .endpoint("http://node.tailnet.ts.net:8000/v1/decisions")
                .unwrap(),
            "http://node.tailnet.ts.net:8000/v1/systemone"
        );
        for invalid in [
            "http://public.example.com:8080",
            "http://user:secret@127.0.0.1:8080",
            "http://127.0.0.1:8080?token=secret",
            "http://127.0.0.1:8080#frag",
        ] {
            assert!(JevProvider::Laya.endpoint(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn explicit_missing_provider_never_uses_another_key() {
        let mut lookups = Vec::new();
        let error = resolve_with("typesafe", |env, _| {
            lookups.push(env.to_string());
            (env != "TYPESAFE_API_KEY").then(|| "other-provider-secret".into())
        })
        .err()
        .unwrap();
        assert_eq!(lookups, ["TYPESAFE_API_KEY"]);
        assert!(!error.to_string().contains("other-provider-secret"));
        assert!(
            error
                .to_string()
                .contains("TYPESAFE_API_KEY (typesafe.env)")
        );
        assert!(!error.to_string().contains("OPENROUTER_API_KEY"));
    }

    #[test]
    fn auto_prefers_included_subscription_without_shared_slot() {
        for available in [
            "OPENROUTER_API_KEY",
            "TYPESAFE_API_KEY",
            "AIMLAPI_API_KEY",
            "JCODE_API_KEY",
        ] {
            let (provider, _) = resolve_with("auto", |env, _| {
                assert!(!env.starts_with("JCODE_OPENROUTER"));
                (env == available).then(|| "test-secret".into())
            })
            .unwrap();
            assert_eq!(provider.credentials().0, available);
        }
        assert_eq!(
            resolve_with("auto", |_, _| Some("all-present".into()))
                .unwrap()
                .0,
            JevProvider::Jcode
        );
        // Typesafe direct wins over resellers of the same model.
        assert_eq!(
            resolve_with("auto", |env, _| (env != "JCODE_API_KEY")
                .then(|| "k".into()))
            .unwrap()
            .0,
            JevProvider::TypeSafe
        );
        // Deliberate BYOK remains available even when a Jcode login is present.
        assert_eq!(
            resolve_with("openrouter", |_, _| Some("all-present".into()))
                .unwrap()
                .0,
            JevProvider::OpenRouter
        );
        assert!(resolve_with("auto", |_, _| None).is_err());
        assert!(
            resolve_with("untrusted-selector", |_, _| panic!(
                "must not load any credential"
            ))
            .is_err()
        );
        assert!(
            resolve_with("", |_, _| panic!(
                "empty override must not choose another account"
            ))
            .is_err()
        );
    }

    #[test]
    fn empty_and_malformed_credentials_are_rejected_without_echoing() {
        assert!(resolve_with("openrouter", |_, _| Some(" \"\" ".into())).is_err());
        let secret = "sensitive\r\nheader";
        let error = resolve_with("openrouter", |_, _| Some(secret.into()))
            .err()
            .unwrap();
        assert!(!format!("{error:#}").contains("sensitive"));
    }

    #[test]
    fn gateway_requires_secure_trusted_base() {
        for base in [
            "https://api.jcode.sh/v1",
            "https://custom.example/v1/",
            "http://127.0.0.1:4444/v1",
            "http://[::1]:4444/v1",
            "http://localhost/v1",
        ] {
            assert!(trusted_gateway_base(base).is_ok(), "{base}");
        }
        for base in [
            "http://remote.example/v1",
            "https://user:secret@example.com/v1",
            "https://example.com/v1?key=secret",
            "https://example.com/v1#secret",
            "file:///secret",
            "not-a-url",
        ] {
            assert!(trusted_gateway_base(base).is_err());
        }
    }

    #[test]
    fn request_uses_decisions_not_chat_and_preserves_provider_models() {
        for provider in [
            JevProvider::OpenRouter,
            JevProvider::TypeSafe,
            JevProvider::Aimlapi,
            JevProvider::Jcode,
        ] {
            let body: Value = serde_json::from_slice(
                &request_body(provider, json!({"memory": "example"}), &questions()).unwrap(),
            )
            .unwrap();
            assert_eq!(body["model"], provider.model());
            assert_eq!(body["questions"], Value::Object(questions()));
            assert!(body.get("messages").is_none());
        }
    }

    #[test]
    fn request_bounds_and_gateway_contract_are_checked_before_network() {
        assert!(
            request_body(
                JevProvider::OpenRouter,
                json!("x".repeat(MAX_REQUEST_BYTES)),
                &questions()
            )
            .is_err()
        );
        assert!(request_body(JevProvider::OpenRouter, Value::Null, &questions()).is_err());
        assert!(request_body(JevProvider::OpenRouter, json!("state"), &Map::new()).is_err());
        let many = (0..25)
            .map(|i| (format!("m{i}"), questions()["m0"].clone()))
            .collect();
        assert!(request_body(JevProvider::Jcode, json!("state"), &many).is_err());
        let choice = json!({"pick": {"type": "choice", "instructions": "Pick", "criteria": {"a": "A", "b": "B"}}}).as_object().unwrap().clone();
        assert!(request_body(JevProvider::OpenRouter, json!("state"), &choice).is_ok());
        assert!(request_body(JevProvider::Jcode, json!("state"), &choice).is_err());
        let mut missing_criteria = questions();
        missing_criteria
            .get_mut("m0")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("criteria");
        assert!(request_body(JevProvider::Jcode, json!("state"), &missing_criteria).is_err());
    }

    #[test]
    fn full_memory_batches_fit_each_provider_request_contract() {
        use crate::memory::{MemoryCategory, MemoryEntry};
        let entries: Vec<_> = (0..crate::memory_jev::MAX_PROVIDER_BATCH_ENTRIES)
            .map(|i| MemoryEntry::new(MemoryCategory::Fact, format!("memory {i} ").repeat(20)))
            .collect();
        for provider in [
            JevProvider::TypeSafe,
            JevProvider::OpenRouter,
            JevProvider::Aimlapi,
            JevProvider::Jcode,
        ] {
            let limit = provider.max_questions();
            assert!(limit <= crate::memory_jev::MAX_PROVIDER_BATCH_ENTRIES);
            let (state, questions) =
                crate::memory_jev::build_batch("query", &entries[..limit]).unwrap();
            assert!(
                request_body(provider, state, &questions).is_ok(),
                "{provider:?}"
            );
            if limit < entries.len() {
                let (state, questions) =
                    crate::memory_jev::build_batch("query", &entries[..=limit]).unwrap();
                assert!(request_body(provider, state, &questions).is_err());
            }
        }
        assert_eq!(JevProvider::TypeSafe.max_questions(), 64);
        assert_eq!(JevProvider::OpenRouter.max_questions(), 24);
    }

    #[test]
    fn usage_log_is_numeric_allowlist_only() {
        let response = json!({
            "answers": {"m0": {"type": "noul", "noul": 0.91, "secret": "PRIVATE_ANSWER"}},
            "usage": {"input_tokens": 1234, "output_tokens": 20, "note": "PRIVATE_USAGE"},
            "model": "PRIVATE_MODEL_ECHO"
        });
        assert_eq!(
            usage_log_line(
                JevPurpose::Memory,
                JevProvider::TypeSafe,
                64,
                45_678,
                &response
            ),
            "Jev usage purpose=memory provider=typesafe questions=64 request_bytes=45678 input_tokens=1234 output_tokens=20"
        );
        for response in [
            json!({"answers": {}}),
            json!({"usage": {"input_tokens": "PRIVATE", "output_tokens": -1}}),
            json!({"usage": "PRIVATE"}),
        ] {
            let line = usage_log_line(JevPurpose::Swarm, JevProvider::Jcode, 1, 10, &response);
            assert_eq!(
                line,
                "Jev usage purpose=swarm provider=jcode questions=1 request_bytes=10 input_tokens=none output_tokens=none"
            );
        }
    }

    #[test]
    fn answers_must_match_questions_and_have_valid_noul_probabilities() {
        assert!(validate_answers(&response(), &questions()).is_ok());
        for value in [
            json!({}),
            json!({"answers": {}}),
            json!({"answers": {"other": {"type": "noul", "noul": 0.9}}}),
            json!({"answers": {"m0": {"type": "choice", "noul": 0.9}}}),
            json!({"answers": {"m0": {"type": "noul", "noul": 1.1}}}),
        ] {
            assert!(validate_answers(&value, &questions()).is_err());
        }
    }

    // One listener can serve preflight + decision, and captures the exact wire
    // requests without touching credentials, process environment, or real APIs.
    pub(super) type MockReply = (u16, String, Vec<(String, String)>);

    pub(super) fn mock_server(
        replies: Vec<MockReply>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let count = replies.len();
        let mut replies = replies.into_iter();
        mock_server_with(count, move |_| replies.next().unwrap())
    }

    /// Serve `count` requests, choosing each reply from the request itself, so
    /// concurrent requests get correct replies whatever order they connect in.
    pub(super) fn mock_server_with(
        count: usize,
        mut respond: impl FnMut(&str) -> MockReply + Send + 'static,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..count {
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "expected mock request"
                            );
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                };
                // On BSD/macOS an accepted socket inherits the listener's
                // non-blocking flag, so without this the timed read below
                // returns WouldBlock instead of waiting for the request.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let n = stream.read(&mut buffer).unwrap();
                    assert_ne!(n, 0);
                    bytes.extend_from_slice(&buffer[..n]);
                    if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]);
                        let len = headers
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let request = String::from_utf8(bytes).unwrap();
                let (status, body, headers) = respond(&request);
                requests.push(request);
                let chunked = headers.iter().any(|(key, value)| {
                    key.eq_ignore_ascii_case("transfer-encoding") && value == "chunked"
                });
                let extra: String = headers
                    .into_iter()
                    .map(|(k, v)| format!("{k}: {v}\r\n"))
                    .collect();
                let (length_header, wire_body) = if chunked {
                    (
                        String::new(),
                        format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len()),
                    )
                } else {
                    (format!("Content-Length: {}\r\n", body.len()), body)
                };
                let reply = format!(
                    "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\n{length_header}Connection: close\r\n{extra}\r\n{wire_body}"
                );
                // A bounded client may close early on an oversized response.
                let _ = stream.write_all(reply.as_bytes());
            }
            requests
        });
        (base, worker)
    }

    pub(super) fn mock_client(base: &str, provider: JevProvider) -> JevClient {
        JevClient {
            client: client_builder().no_proxy().build().unwrap(),
            hedge_clients: VOICE_HEDGE_DELAYS
                .iter()
                .map(|_| client_builder().no_proxy().build().unwrap())
                .collect(),
            purpose: JevPurpose::Memory,
            provider,
            model_id: provider.model().to_string(),
            api_key: "test-route-secret".into(),
            endpoint: format!("{base}/v1/decisions"),
            me_endpoint: (provider == JevProvider::Jcode).then(|| format!("{base}/v1/me")),
        }
    }

    #[tokio::test]
    async fn memory_selection_uses_each_client_route_batch_capacity_over_http() {
        use crate::memory::{MemoryCategory, MemoryEntry};
        let entries: Vec<_> = (0..72)
            .map(|i| MemoryEntry::new(MemoryCategory::Fact, format!("memory {i:02}")))
            .collect();
        for (provider, expected) in [
            (JevProvider::TypeSafe, vec![64, 8]),
            (JevProvider::OpenRouter, vec![24, 24, 24]),
        ] {
            // Answer every question in the request with an accepted score.
            let (base, worker) = mock_server_with(expected.len(), |request| {
                let body: Value =
                    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                let answers: Map<String, Value> = body["questions"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(|id| (id.clone(), json!({"type": "noul", "noul": 0.9})))
                    .collect();
                (200, json!({"answers": answers}).to_string(), vec![])
            });
            let client = mock_client(&base, provider);
            let selected = crate::memory_jev::select_with_transport(
                &client,
                "query",
                entries.clone(),
                100,
                0.8,
            )
            .await
            .unwrap();
            assert_eq!(selected.len(), 72, "{provider:?}");
            let sizes: Vec<usize> = worker
                .join()
                .unwrap()
                .iter()
                .map(|request| {
                    let body: Value =
                        serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                    body["questions"].as_object().unwrap().len()
                })
                .collect();
            assert_eq!(sizes, expected, "{provider:?}");
        }
    }

    #[test]
    fn retry_and_hedge_transport_bodies_share_the_original_allocation() {
        let original = vec![b'x'; 64 * 1024];
        let original_ptr = original.as_ptr();
        let wire = bytes::Bytes::from(original);
        assert_eq!(wire.as_ptr(), original_ptr);
        let attempts: Vec<_> = (0..16).map(|_| reqwest::Body::from(wire.clone())).collect();
        for attempt in &attempts {
            let payload = attempt.as_bytes().unwrap();
            assert_eq!(payload.as_ptr(), original_ptr);
            assert_eq!(payload.len(), 64 * 1024);
        }
        drop(wire);
        assert!(
            attempts
                .iter()
                .all(|attempt| { attempt.as_bytes().unwrap().iter().all(|byte| *byte == b'x') })
        );
    }

    #[tokio::test]
    async fn shared_retry_body_preserves_every_large_request_byte() {
        let (base, worker) = mock_server(vec![
            (503, "overloaded".into(), vec![]),
            (529, "overloaded".into(), vec![]),
            (200, response().to_string(), vec![]),
        ]);
        let client = mock_client(&base, JevProvider::OpenRouter);
        let original = request_body(
            JevProvider::OpenRouter,
            json!({"memory": "界\n🦀".repeat(8_000)}),
            &questions(),
        )
        .unwrap();
        assert!(original.len() > 64 * 1024);
        assert!(original.len() <= MAX_REQUEST_BYTES);
        let result = client
            .send(&client.endpoint, original.clone())
            .await
            .unwrap();
        assert!(validate_answers(&result, &questions()).is_ok());
        let requests = worker.join().unwrap();
        assert_eq!(requests.len(), 3);
        for request in requests {
            let (headers, body) = request.split_once("\r\n\r\n").unwrap();
            assert_eq!(body.as_bytes(), original);
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("authorization: bearer test-route-secret")
            );
            assert!(headers.contains("Jcode Memory"));
        }
    }

    #[test]
    fn model_override_precedence_and_provider_defaults() {
        assert_eq!(
            resolve_model_override(Some(" custom/model ".into()), Some("config/model".into())),
            Some("custom/model".into())
        );
        assert_eq!(
            resolve_model_override(None, Some(" config/model ".into())),
            Some("config/model".into())
        );
        assert_eq!(resolve_model_override(None, None), None);
        assert_eq!(
            resolve_model_override(Some(" ".into()), Some("config/model".into())),
            None
        );
        assert_eq!(JevProvider::OpenRouter.model(), "typesafe/jev-1.13");
        assert_eq!(JevProvider::Jcode.model(), "typesafe/jev-1.13");
        assert_eq!(JevProvider::TypeSafe.model(), "jev-latest");
        assert_eq!(JevProvider::Aimlapi.model(), "typesafe/jev");
    }

    #[test]
    fn request_body_uses_explicit_model_override() {
        let body = request_body_with_model(
            JevPurpose::Memory,
            JevProvider::OpenRouter,
            "typesafe/jev-1.14",
            json!("query"),
            &questions(),
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["model"], "typesafe/jev-1.14");
    }

    #[tokio::test]
    async fn client_reports_and_sends_the_same_configured_model() {
        let (base, worker) = mock_server(vec![(200, response().to_string(), vec![])]);
        let mut client = mock_client(&base, JevProvider::OpenRouter);
        client.model_id = "typesafe/jev-1.14".into();
        assert_eq!(client.model_id(), "typesafe/jev-1.14");
        client.evaluate(json!("query"), questions()).await.unwrap();
        let requests = worker.join().unwrap();
        let body: Value =
            serde_json::from_str(requests[0].split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["model"], client.model_id());
    }

    #[tokio::test]
    async fn rejected_model_returns_bounded_error_without_fallback() {
        let (base, worker) = mock_server(vec![(400, "unsupported model".into(), vec![])]);
        let mut client = mock_client(&base, JevProvider::OpenRouter);
        client.model_id = "typesafe/jev-1.14".into();
        let error = client
            .evaluate(json!("query"), questions())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("typesafe/jev-1.14"));
        assert!(error.contains("HTTP 400"));
        assert!(error.contains("Decisions endpoint"));
        assert_eq!(worker.join().unwrap().len(), 1);
    }

    /// Serve every connection on its own thread. Connection `n` waits
    /// `delays[n]` before replying, so a slow primary can overlap a hedge.
    pub(super) fn concurrent_mock(
        delays: Vec<(Duration, u16)>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();
        std::thread::spawn(move || {
            for (index, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                let Some(&(delay, status)) = delays.get(index) else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    let mut buffer = [0u8; 4096];
                    while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                        let n = stream.read(&mut buffer).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buffer[..n]);
                    }
                    std::thread::sleep(delay);
                    let body = response().to_string();
                    let _ = stream.write_all(format!("HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
                });
            }
        });
        (base, seen)
    }

    /// Live: `OPENJEV_API_KEY=... cargo test -p jcode-base live_openjev -- --ignored`.
    /// A burst of 15 concurrent decisions must all succeed within ~6 rps.
    #[tokio::test]
    #[ignore = "requires OPENJEV_API_KEY and network"]
    async fn live_openjev_burst_stays_within_rate_limit() {
        let key = std::env::var("OPENJEV_API_KEY").expect("OPENJEV_API_KEY");
        let client = JevClient {
            client: client_builder().build().unwrap(),
            hedge_clients: Vec::new(),
            purpose: JevPurpose::Memory,
            provider: JevProvider::OpenJev,
            model_id: JevProvider::OpenJev.model().to_string(),
            api_key: key,
            endpoint: JevProvider::OpenJev.endpoint("").unwrap(),
            me_endpoint: None,
        };
        let started = std::time::Instant::now();
        let results = futures::future::join_all((0..15).map(|_| {
            client.evaluate(
                json!({"task": "fix the tty restore bug"}),
                json!({"relevant": {"type": "noul", "instructions": "Is this about terminals?"}})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
        }))
        .await;
        let elapsed = started.elapsed();
        for result in &results {
            let value = result.as_ref().expect("every paced request succeeds");
            assert!(value["answers"]["relevant"]["noul"].is_number());
        }
        // 15 starts at >=200 ms spacing take at least 2.8 s, i.e. <=5 rps.
        assert!(elapsed >= Duration::from_millis(2800), "{elapsed:?}");
    }

    #[tokio::test]
    async fn openjev_retries_rate_limits_with_backoff_on_same_route() {
        // Four 429s fit OpenJev's longer retry budget; the generic budget is two.
        let mut replies: Vec<MockReply> = (0..RATE_LIMITED_MAX_RETRIES)
            .map(|_| {
                (
                    429,
                    r#"{"error":"Rate limit exceeded."}"#.into(),
                    vec![("Retry-After".into(), "1".into())],
                )
            })
            .collect();
        replies.push((200, response().to_string(), vec![]));
        let (base, worker) = mock_server(replies);
        let client = mock_client(&base, JevProvider::OpenJev);
        let value = client.evaluate(json!("state"), questions()).await.unwrap();
        assert_eq!(value, response());
        assert_eq!(worker.join().unwrap().len(), RATE_LIMITED_MAX_RETRIES + 1);
    }

    #[tokio::test]
    async fn openjev_rate_limit_gives_up_after_bounded_retries() {
        let replies: Vec<MockReply> = (0..=RATE_LIMITED_MAX_RETRIES)
            .map(|_| (429, "{}".into(), vec![]))
            .collect();
        let (base, worker) = mock_server(replies);
        let client = mock_client(&base, JevProvider::OpenJev);
        assert!(client.evaluate(json!("state"), questions()).await.is_err());
        assert_eq!(worker.join().unwrap().len(), RATE_LIMITED_MAX_RETRIES + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limiter_paces_starts_caps_in_flight_and_cools_down() {
        let limiter = std::sync::Arc::new(RateLimiter::new(2, Duration::from_millis(200), None));
        let origin = tokio::time::Instant::now();
        let starts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let live = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tasks: Vec<_> = (0..6)
            .map(|_| {
                let (limiter, starts, peak, live) =
                    (limiter.clone(), starts.clone(), peak.clone(), live.clone());
                tokio::spawn(async move {
                    let _permit = limiter.acquire().await;
                    starts.lock().unwrap().push(origin.elapsed());
                    let now = live.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert!(peak.load(std::sync::atomic::Ordering::SeqCst) <= 2);
        let mut starts = starts.lock().unwrap().clone();
        starts.sort();
        for pair in starts.windows(2) {
            assert!(
                pair[1] - pair[0] >= Duration::from_millis(200),
                "{starts:?}"
            );
        }

        // A 429 cool-down delays the next start for every caller.
        let before = tokio::time::Instant::now();
        limiter.cool_down(Duration::from_secs(1));
        drop(limiter.acquire().await);
        assert!(before.elapsed() >= Duration::from_secs(1));
    }

    /// Two limiters sharing one state file stand in for two jcode processes:
    /// their combined request starts must keep the shared spacing, and a 429
    /// cool-down recorded by one must delay the other.
    #[cfg(unix)]
    #[tokio::test]
    async fn rate_limiter_pacing_is_shared_through_state_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("ratelimit");
        let interval = Duration::from_millis(100);
        let a = std::sync::Arc::new(RateLimiter::new(8, interval, Some(path.clone())));
        let b = std::sync::Arc::new(RateLimiter::new(8, interval, Some(path.clone())));
        let starts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tasks: Vec<_> = (0..8)
            .map(|i| {
                let limiter = if i % 2 == 0 { a.clone() } else { b.clone() };
                let starts = starts.clone();
                tokio::spawn(async move {
                    drop(limiter.acquire().await);
                    starts.lock().unwrap().push(std::time::Instant::now());
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        let mut starts = starts.lock().unwrap().clone();
        starts.sort();
        // 8 starts across both "processes" need at least 7 intervals.
        let span = *starts.last().unwrap() - starts[0];
        assert!(span >= Duration::from_millis(650), "{span:?}");

        let before = std::time::Instant::now();
        a.cool_down(Duration::from_millis(400));
        drop(b.acquire().await);
        assert!(before.elapsed() >= Duration::from_millis(350));
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .trim()
                .parse::<u64>()
                .is_ok()
        );

        // A corrupt state file is ignored rather than wedging pacing.
        std::fs::write(&path, "not-a-number").unwrap();
        let c = RateLimiter::new(1, interval, Some(path.clone()));
        let started = std::time::Instant::now();
        drop(c.acquire().await);
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn rate_limited_backoff_grows_exponentially_with_bounded_jitter() {
        for attempt in 0..4 {
            let base = RATE_LIMITED_BACKOFF_BASE * (1u32 << attempt);
            let delay = rate_limited_backoff(attempt);
            assert!(
                delay >= base && delay <= base.mul_f64(1.5),
                "{attempt}: {delay:?}"
            );
        }
        assert!(rate_limiter(JevProvider::OpenJev).is_some());
        assert!(rate_limiter(JevProvider::TypeSafe).is_none());
    }
}

#[cfg(test)]
mod transport_tests;

pub use crate::config::JevConfig;
pub const MAX_TIMEOUT_MS: u64 = 30_000;

#[derive(Clone)]
pub struct ResolvedJev {
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<String>,
    pub timeout: Duration,
}

pub fn resolve(config: &JevConfig) -> Result<ResolvedJev> {
    resolve_with_timeout(config, Duration::from_secs(5))
}

/// Preserve a consumer's historical hosted deadline unless explicitly configured.
pub fn resolve_with_timeout(config: &JevConfig, hosted_default: Duration) -> Result<ResolvedJev> {
    resolve_with_loader(config, hosted_default, |name, file| match file {
        Some(file) => crate::provider_catalog::load_api_key_from_env_or_config(name, file),
        None => jcode_env::var(name).ok(),
    })
}

fn validated_credential(value: Option<&str>) -> Result<String> {
    let key = value
        .map(jcode_provider_env::sanitize_secret_value)
        .unwrap_or_default();
    ensure!(
        !key.is_empty(),
        "The selected Jev provider requires an API key"
    );
    ensure!(
        reqwest::header::HeaderValue::from_str(&format!("Bearer {key}")).is_ok(),
        "The selected Jev provider credential is not a valid HTTP bearer value"
    );
    Ok(key.to_owned())
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn resolve_with_loader(
    config: &JevConfig,
    hosted_default: Duration,
    mut key_loader: impl FnMut(&str, Option<&str>) -> Option<String>,
) -> Result<ResolvedJev> {
    let provider = config.provider.trim().to_ascii_lowercase();
    let (default_endpoint, default_model, default_key, key_file) = match provider.as_str() {
        "typesafe" => (
            "https://api.typesafe.ai/v1/systemone",
            "jev-latest",
            Some("TYPESAFE_API_KEY"),
            Some("typesafe.env"),
        ),
        "openrouter" => (
            "https://openrouter.ai/api/alpha/decisions",
            "typesafe/jev-1.13",
            Some("OPENROUTER_API_KEY"),
            Some("openrouter.env"),
        ),
        "openjev" => (
            "https://api.openjev.sh/v1/systemone",
            "openjev",
            Some("OPENJEV_API_KEY"),
            Some("openjev.env"),
        ),
        _ => bail!("unknown Jev provider: {}", config.provider),
    };
    let endpoint = match nonempty(config.base_url.as_deref()) {
        None => default_endpoint.to_string(),
        Some(base) => {
            let base = base.trim_end_matches('/');
            let mut url = url::Url::parse(base).context("invalid Jev base URL")?;
            ensure!(
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
                "Jev URL must use http or https"
            );
            ensure!(
                url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "Jev URL must not contain credentials, query, or fragment"
            );
            let path = url.path().trim_end_matches('/');
            let path = if provider == "openrouter" {
                if path.ends_with("/decisions") {
                    path.to_string()
                } else if path.is_empty() {
                    "/api/alpha/decisions".into()
                } else {
                    format!("{path}/decisions")
                }
            } else if path.ends_with("/systemone") {
                path.to_string()
            } else if path.is_empty() {
                "/v1/systemone".into()
            } else {
                format!("{path}/systemone")
            };
            url.set_path(&path);
            url.to_string()
        }
    };
    let key_env = nonempty(config.api_key_env.as_deref()).or(default_key);
    let loaded_key = key_env.and_then(|name| key_loader(name, key_file));
    let api_key = Some(validated_credential(loaded_key.as_deref())?);
    let default_timeout = hosted_default.as_millis().min(MAX_TIMEOUT_MS as u128) as u64;
    Ok(ResolvedJev {
        endpoint,
        model: nonempty(config.model.as_deref())
            .unwrap_or(default_model)
            .to_string(),
        api_key,
        timeout: Duration::from_millis(
            config
                .timeout_ms
                .unwrap_or(default_timeout)
                .clamp(1, MAX_TIMEOUT_MS),
        ),
    })
}

#[cfg(test)]
mod config_resolution_tests {
    use super::*;
    fn hosted() -> JevConfig {
        JevConfig {
            provider: "typesafe".into(),
            ..Default::default()
        }
    }
    #[test]
    fn browser_uses_shared_openjev_until_explicit_browser_override() {
        let _guard = crate::storage::lock_test_env();
        struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    match value {
                        Some(value) => crate::env::set_var(key, value),
                        None => crate::env::remove_var(key),
                    }
                }
                crate::config::Config::invalidate_cache();
            }
        }
        let keys = [
            "JCODE_HOME",
            "JCODE_JEV_PROVIDER",
            BROWSER_PROVIDER_ENV,
            "TYPESAFE_API_KEY",
            "OPENJEV_API_KEY",
        ];
        let _restore = RestoreEnv(
            keys.into_iter()
                .map(|key| (key, jcode_env::var_os(key)))
                .collect(),
        );
        let home = tempfile::TempDir::new().unwrap();
        crate::env::set_var("JCODE_HOME", home.path());
        crate::env::set_var("JCODE_JEV_PROVIDER", "openjev");
        crate::env::remove_var(BROWSER_PROVIDER_ENV);
        crate::env::set_var("TYPESAFE_API_KEY", "unused-hosted-test-key");
        crate::env::remove_var("OPENJEV_API_KEY");
        crate::config::Config::invalidate_cache();
        // Selected OpenJev without its key fails closed, never using TypeSafe's.
        assert!(JevClient::for_browser().is_err());

        crate::env::set_var("OPENJEV_API_KEY", "unused-openjev-test-key");
        crate::config::Config::invalidate_cache();
        let client = JevClient::for_browser().unwrap();
        assert_eq!(client.provider_name(), "openjev");
        assert_eq!(client.endpoint, "https://api.openjev.sh/v1/systemone");
        assert_eq!(client.model_id(), "openjev");
        assert_eq!(client.api_key, "unused-openjev-test-key");

        crate::env::set_var(BROWSER_PROVIDER_ENV, "typesafe");
        let client = JevClient::for_browser().unwrap();
        assert_eq!(client.provider_name(), "typesafe");
        assert_eq!(client.endpoint, "https://api.typesafe.ai/v1/systemone");
        assert_eq!(client.api_key, "unused-hosted-test-key");

        // Invalid explicit browser routes must not fall back to another route.
        crate::env::set_var(BROWSER_PROVIDER_ENV, "typo");
        assert!(JevClient::for_browser().is_err());
        crate::env::remove_var(BROWSER_PROVIDER_ENV);
        crate::env::set_var("JCODE_JEV_PROVIDER", "typo");
        crate::config::Config::invalidate_cache();
        assert!(JevClient::for_browser().is_err());
    }

    #[test]
    fn unknown_provider_never_loads_credentials() {
        let config = JevConfig {
            provider: "local".into(),
            ..Default::default()
        };
        assert!(
            resolve_with_loader(&config, Duration::from_secs(1), |_, _| {
                panic!("unknown provider must not load a key")
            })
            .is_err()
        );
    }

    #[test]
    fn openjev_config_resolves_hosted_defaults_and_own_key() {
        let config = JevConfig {
            provider: "openjev".into(),
            ..Default::default()
        };
        let resolved = resolve_with_loader(&config, Duration::from_secs(1), |key, file| {
            assert_eq!((key, file), ("OPENJEV_API_KEY", Some("openjev.env")));
            Some("oj-secret".into())
        })
        .unwrap();
        assert_eq!(resolved.endpoint, "https://api.openjev.sh/v1/systemone");
        assert_eq!(resolved.model, "openjev");
        assert_eq!(resolved.api_key.as_deref(), Some("oj-secret"));
        assert!(resolve_with_loader(&config, Duration::from_secs(1), |_, _| None).is_err());
    }
    #[test]
    fn hosted_requires_auth_and_uses_saved_key_loader() {
        assert!(
            resolve_with_loader(&JevConfig::default(), Duration::from_secs(1), |_, _| None)
                .is_err()
        );
        let resolved = resolve_with_loader(
            &JevConfig::default(),
            Duration::from_millis(1500),
            |key, file| {
                assert_eq!(key, "TYPESAFE_API_KEY");
                assert_eq!(file, Some("typesafe.env"));
                Some(" secret ".into())
            },
        )
        .unwrap();
        assert_eq!(resolved.api_key.as_deref(), Some("secret"));
        assert_eq!(resolved.endpoint, "https://api.typesafe.ai/v1/systemone");
        assert_eq!(resolved.timeout, Duration::from_millis(1500));
    }
    #[test]
    fn unknown_provider_never_loads_key_or_falls_back() {
        let cfg = JevConfig {
            provider: "typo".into(),
            ..Default::default()
        };
        assert!(
            resolve_with_loader(&cfg, Duration::from_secs(1), |_, _| panic!(
                "no auth lookup"
            ))
            .is_err()
        );
    }
    #[test]
    fn hosted_explicit_auth_uses_named_key() {
        let cfg = JevConfig {
            api_key_env: Some("LOCAL_TOKEN".into()),
            ..hosted()
        };
        let resolved = resolve_with_loader(&cfg, Duration::from_secs(1), |key, file| {
            assert_eq!(key, "LOCAL_TOKEN");
            assert_eq!(file, Some("typesafe.env"));
            Some("local-key".into())
        })
        .unwrap();
        assert_eq!(resolved.api_key.as_deref(), Some("local-key"));
    }
    #[test]
    fn explicit_hosted_key_must_exist_and_be_nonempty() {
        let cfg = JevConfig {
            api_key_env: Some("LOCAL_KEY".into()),
            ..hosted()
        };
        for missing in [None, Some("   ".to_string())] {
            assert!(
                resolve_with_loader(&cfg, Duration::from_secs(1), |_, _| missing.clone()).is_err()
            );
        }
    }

    #[test]
    fn overrides_normalize_endpoint_model_and_bound_timeout() {
        for base in [
            "http://localhost:8791",
            "http://localhost:8791/v1/",
            "http://localhost:8791/v1/systemone/",
        ] {
            for (millis, expected) in [(0, 1), (42, 42), (u64::MAX, MAX_TIMEOUT_MS)] {
                let cfg = JevConfig {
                    base_url: Some(base.into()),
                    model: Some(" custom ".into()),
                    timeout_ms: Some(millis),
                    ..hosted()
                };
                let resolved =
                    resolve_with_loader(&cfg, Duration::from_secs(5), |_, _| Some("key".into()))
                        .unwrap();
                assert_eq!(resolved.endpoint, "http://localhost:8791/v1/systemone");
                assert_eq!(resolved.model, "custom");
                assert_eq!(resolved.timeout, Duration::from_millis(expected));
            }
        }
        for base in [
            "file:///secret",
            "http://user:secret@localhost",
            "http://localhost?secret=x",
        ] {
            assert!(
                resolve(&JevConfig {
                    base_url: Some(base.into()),
                    ..hosted()
                })
                .is_err()
            );
        }
    }
    #[test]
    fn openrouter_legacy_defaults() {
        let cfg = JevConfig {
            provider: "openrouter".into(),
            ..Default::default()
        };
        let resolved = resolve_with_loader(&cfg, Duration::from_secs(5), |key, file| {
            assert_eq!(key, "OPENROUTER_API_KEY");
            assert_eq!(file, Some("openrouter.env"));
            Some("key".into())
        })
        .unwrap();
        assert_eq!(
            resolved.endpoint,
            "https://openrouter.ai/api/alpha/decisions"
        );
        assert_eq!(resolved.model, "typesafe/jev-1.13");
    }
}
#[cfg(test)]
mod voice_tests;
