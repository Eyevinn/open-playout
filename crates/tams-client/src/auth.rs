//! Authentication: pluggable token providers, static bearer and OSC SAT minting.
//!
//! Ported/adapted from Eyevinn/strom `backend/src/osc/mod.rs` (SAT provider,
//! refresh timing, service-id derivation) and `backend/src/client_auth.rs`
//! (auth methods), and Eyevinn/open-replay `src/lib/osc-token.ts` (`x-jwt`
//! header variant). Apache-2.0.
//!
//! Auth modes (ADR 0001 §14, `TAMS_AUTH_MODE`):
//! - `static`: `Authorization: Bearer <API_TOKEN>` or no header at all.
//! - `osc`: a long-lived OSC Personal Access Token (PAT) is exchanged for a
//!   short-lived Service Access Token (SAT) at the OSC token service, cached per
//!   (PAT, serviceId) and refreshed well before expiry.

use crate::error::{TamsError, UnavailableKind};
use crate::secret::{bounded, Secret};
use base64::Engine;
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Default OSC token-exchange endpoint.
pub const DEFAULT_OSC_TOKEN_URL: &str = "https://token.svc.prod.osaas.io/servicetoken";

/// SATs live ~1 h; refresh after at most this long.
const SAT_REFRESH_AFTER: Duration = Duration::from_secs(50 * 60);
/// With a known expiry, refresh this long before it.
const SAT_EXPIRY_MARGIN: Duration = Duration::from_secs(5 * 60);
/// A SAT that looks expired when fetched (clock skew) is still kept this long.
const SAT_MIN_REFRESH: Duration = Duration::from_secs(60);

/// Which header carries the token. The gateway README says the ingress gate reads
/// `Authorization` (Strom); Open Replay sends `x-jwt`. `Authorization` is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthHeader {
    #[default]
    Authorization,
    /// `x-jwt: Bearer <token>`
    XJwt,
    /// Both headers (for gateways of unknown gating).
    Both,
}

/// `TAMS_AUTH_MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Static,
    Osc,
}

impl FromStr for AuthMode {
    type Err = TamsError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "static" => Ok(AuthMode::Static),
            "osc" => Ok(AuthMode::Osc),
            other => Err(TamsError::Invalid(format!(
                "unknown auth mode {other:?} (expected \"static\" or \"osc\")"
            ))),
        }
    }
}

/// A source of bearer tokens for the gateway. Implement this to plug in other schemes.
pub trait TokenProvider: Send + Sync + fmt::Debug {
    /// The current token, or `None` for an open gateway.
    fn token(&self) -> BoxFuture<'_, Result<Option<Secret>, TamsError>>;
    /// The gateway rejected the last token (401). Drop any cached token and say
    /// whether a retry with a fresh one could help.
    fn invalidate(&self) -> BoxFuture<'_, bool>;
}

/// No credentials.
#[derive(Debug, Default)]
pub struct NoAuth;

impl TokenProvider for NoAuth {
    fn token(&self) -> BoxFuture<'_, Result<Option<Secret>, TamsError>> {
        Box::pin(async { Ok(None) })
    }
    fn invalidate(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

/// A pre-shared static bearer token.
#[derive(Debug)]
pub struct StaticToken(Secret);

impl StaticToken {
    pub fn new(token: impl Into<Secret>) -> Self {
        StaticToken(token.into())
    }
}

impl TokenProvider for StaticToken {
    fn token(&self) -> BoxFuture<'_, Result<Option<Secret>, TamsError>> {
        let t = self.0.clone();
        Box::pin(async move { Ok(Some(t)) })
    }
    fn invalidate(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

// ---------------------------------------------------------------------------
// OSC SAT minting
// ---------------------------------------------------------------------------

/// Settings of the OSC token service.
#[derive(Debug, Clone)]
pub struct OscTokenConfig {
    /// Token endpoint; configurable for tests.
    pub token_url: String,
    /// Mint attempts before giving up (the service is flaky). Default 5.
    pub attempts: u32,
    /// Delay between attempts. Default 0.8 s.
    pub retry_delay: Duration,
    /// Per-request timeout. Default 30 s.
    pub timeout: Duration,
}

impl Default for OscTokenConfig {
    fn default() -> Self {
        OscTokenConfig {
            token_url: DEFAULT_OSC_TOKEN_URL.to_string(),
            attempts: 5,
            retry_delay: Duration::from_millis(800),
            timeout: Duration::from_secs(30),
        }
    }
}

struct CachedSat {
    token: Secret,
    fetched_at: SystemTime,
    refresh_at: SystemTime,
}

#[derive(Deserialize)]
struct ServiceTokenResp {
    token: String,
    #[serde(default)]
    expiry: Option<serde_json::Value>,
}

/// Mints and caches SATs, keyed by (PAT fingerprint, serviceId). Share one
/// instance (`Arc`) across clients to share the cache.
pub struct OscTokenService {
    cfg: OscTokenConfig,
    http: reqwest::Client,
    cache: Mutex<HashMap<(u64, String), CachedSat>>,
}

impl fmt::Debug for OscTokenService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OscTokenService")
            .field("token_url", &crate::secret::redact_url(&self.cfg.token_url))
            .finish_non_exhaustive()
    }
}

/// Non-secret fingerprint of a PAT for the cache key (the PAT itself is not duplicated into map keys).
fn pat_fingerprint(pat: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    pat.hash(&mut h);
    h.finish()
}

fn jwt_claims(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn epoch_secs(secs: u64) -> Option<SystemTime> {
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

/// The SAT's expiry, from the response's `expiry` (epoch seconds or ms, number
/// or numeric string) or the token's JWT `exp` claim; the earlier if both exist.
fn sat_expiry(token: &str, expiry: Option<&serde_json::Value>) -> Option<SystemTime> {
    let from_field = expiry.and_then(|v| {
        let n = match v {
            serde_json::Value::Number(n) => n.as_u64()?,
            serde_json::Value::String(s) => s.trim().parse::<u64>().ok()?,
            _ => return None,
        };
        // Values this large are milliseconds.
        epoch_secs(if n > 100_000_000_000 { n / 1000 } else { n })
    });
    let from_jwt = jwt_claims(token)
        .and_then(|c| c.get("exp").and_then(|e| e.as_u64()))
        .and_then(epoch_secs);
    match (from_field, from_jwt) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// When a SAT fetched at `fetched_at` with the given expiry should be refreshed:
/// 5 min before expiry (or half-way through a shorter lifetime), never later than
/// 50 min after fetching, never earlier than 60 s if the clock says it already expired.
fn sat_refresh_at(expires_at: Option<SystemTime>, fetched_at: SystemTime) -> SystemTime {
    let by_age = fetched_at + SAT_REFRESH_AFTER;
    let Some(exp) = expires_at else {
        return by_age;
    };
    let refresh_in = match exp.duration_since(fetched_at) {
        Ok(left) if !left.is_zero() => left.saturating_sub(SAT_EXPIRY_MARGIN).max(left / 2),
        _ => SAT_MIN_REFRESH,
    };
    (fetched_at + refresh_in).min(by_age)
}

impl OscTokenService {
    pub fn new(cfg: OscTokenConfig) -> Result<Arc<Self>, TamsError> {
        // Never follow redirects with the PAT in a header.
        let http = reqwest::Client::builder()
            .timeout(cfg.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| TamsError::Invalid(format!("building OSC token HTTP client: {e}")))?;
        Ok(Arc::new(OscTokenService {
            cfg,
            http,
            cache: Mutex::new(HashMap::new()),
        }))
    }

    /// A valid SAT for `(pat, service_id)`, minting or refreshing as needed.
    pub async fn token(&self, pat: &Secret, service_id: &str) -> Result<Secret, TamsError> {
        self.token_at(pat, service_id, SystemTime::now()).await
    }

    pub(crate) async fn token_at(
        &self,
        pat: &Secret,
        service_id: &str,
        now: SystemTime,
    ) -> Result<Secret, TamsError> {
        let key = (pat_fingerprint(pat.expose()), service_id.to_string());
        {
            let cache = self.cache.lock().await;
            if let Some(c) = cache.get(&key) {
                // A clock that went backwards past fetched_at counts as stale.
                if now >= c.fetched_at && now < c.refresh_at {
                    return Ok(c.token.clone());
                }
            }
        }
        // Mint without holding the lock so a slow token service cannot stall other services.
        let (token, expiry) = self.mint(pat, service_id).await?;
        let expires_at = sat_expiry(token.expose(), expiry.as_ref());
        let refresh_at = sat_refresh_at(expires_at, now);
        self.cache.lock().await.insert(
            key,
            CachedSat {
                token: token.clone(),
                fetched_at: now,
                refresh_at,
            },
        );
        Ok(token)
    }

    /// Drop the cached SAT for `(pat, service_id)`.
    pub async fn invalidate(&self, pat: &Secret, service_id: &str) {
        let key = (pat_fingerprint(pat.expose()), service_id.to_string());
        if self.cache.lock().await.remove(&key).is_some() {
            info!("OSC: dropped rejected SAT for service {service_id}");
        }
    }

    async fn mint(
        &self,
        pat: &Secret,
        service_id: &str,
    ) -> Result<(Secret, Option<serde_json::Value>), TamsError> {
        let attempts = self.cfg.attempts.max(1);
        let mut last: Option<TamsError> = None;
        for attempt in 1..=attempts {
            if attempt > 1 {
                tokio::time::sleep(self.cfg.retry_delay).await;
            }
            match self.mint_once(pat, service_id).await {
                Ok(v) => return Ok(v),
                Err((e, retryable)) => {
                    warn!("OSC: SAT mint attempt {attempt}/{attempts} failed: {e}");
                    if !retryable {
                        return Err(e);
                    }
                    last = Some(e);
                }
            }
        }
        Err(last
            .unwrap_or_else(|| TamsError::unavailable(UnavailableKind::Auth, "no mint attempts")))
    }

    /// One mint attempt; the bool says whether a retry could help.
    async fn mint_once(
        &self,
        pat: &Secret,
        service_id: &str,
    ) -> Result<(Secret, Option<serde_json::Value>), (TamsError, bool)> {
        debug!("OSC: minting SAT for service {service_id}");
        let mut pat_header = reqwest::header::HeaderValue::from_str(&format!(
            "Bearer {}",
            pat.expose()
        ))
        .map_err(|_| {
            (
                TamsError::Invalid("OSC PAT contains characters not allowed in a header".into()),
                false,
            )
        })?;
        pat_header.set_sensitive(true);
        let resp = self
            .http
            .post(&self.cfg.token_url)
            .header("x-pat-jwt", pat_header)
            .json(&serde_json::json!({ "serviceId": service_id }))
            .send()
            .await
            .map_err(|e| {
                (
                    TamsError::unavailable(
                        UnavailableKind::Auth,
                        format!("OSC token service unreachable: {}", e.without_url()),
                    ),
                    true,
                )
            })?;
        let status = resp.status();
        if !status.is_success() {
            let body = bounded(resp.text().await.unwrap_or_default());
            let retryable =
                status.is_server_error() || status.as_u16() == 429 || status.as_u16() == 408;
            return Err((
                TamsError::Unavailable {
                    kind: UnavailableKind::Auth,
                    status: Some(status.as_u16()),
                    detail: format!("OSC token service rejected the request: {body}"),
                },
                retryable,
            ));
        }
        let parsed: ServiceTokenResp = resp.json().await.map_err(|_| {
            (
                TamsError::unavailable(UnavailableKind::Auth, "unparseable OSC token response"),
                true,
            )
        })?;
        if parsed.token.is_empty() {
            return Err((
                TamsError::unavailable(
                    UnavailableKind::Auth,
                    "OSC token response has an empty token",
                ),
                true,
            ));
        }
        info!("OSC: minted SAT for service {service_id}");
        Ok((Secret::new(parsed.token), parsed.expiry))
    }
}

/// Token provider that mints SATs for one (PAT, serviceId).
pub struct OscTokenProvider {
    service: Arc<OscTokenService>,
    pat: Secret,
    service_id: String,
}

impl fmt::Debug for OscTokenProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OscTokenProvider")
            .field("service_id", &self.service_id)
            .field("pat", &self.pat)
            .finish_non_exhaustive()
    }
}

impl OscTokenProvider {
    pub fn new(service: Arc<OscTokenService>, pat: Secret, service_id: impl Into<String>) -> Self {
        OscTokenProvider {
            service,
            pat,
            service_id: service_id.into(),
        }
    }
}

impl TokenProvider for OscTokenProvider {
    fn token(&self) -> BoxFuture<'_, Result<Option<Secret>, TamsError>> {
        Box::pin(async move { Ok(Some(self.service.token(&self.pat, &self.service_id).await?)) })
    }
    fn invalidate(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            self.service.invalidate(&self.pat, &self.service_id).await;
            true
        })
    }
}

// ---------------------------------------------------------------------------
// Service id / gateway checks
// ---------------------------------------------------------------------------

/// Derive the OSC service id (service-type slug) from a gateway URL
/// `https://<tenant>-<instance>.<service-type>.<...>.osaas.io`. `None` for
/// non-OSC hosts. The host is taken from the parsed URL, never by splitting the
/// string, so user-info tricks cannot fake an OSC host.
// Adapted from Eyevinn/strom backend/src/osc/mod.rs (Apache-2.0).
pub fn derive_service_id(url: &str) -> Option<String> {
    let host = reqwest::Url::parse(url)
        .ok()?
        .host_str()?
        .to_ascii_lowercase();
    let prefix = host.strip_suffix(".osaas.io")?;
    let mut labels = prefix.split('.');
    let tenant_instance = labels.next()?;
    let service_type = labels.next()?;
    if tenant_instance.is_empty() || service_type.is_empty() || labels.any(str::is_empty) {
        None
    } else {
        Some(service_type.to_string())
    }
}

/// A SAT for `service_id` may go only to an HTTPS OSC instance of that service
/// or to an explicitly allow-listed gateway origin.
// Adapted from Eyevinn/strom backend/src/tams/client.rs `check_osc_gateway` (Apache-2.0).
pub(crate) fn check_osc_gateway(
    gateway: &reqwest::Url,
    service_id: &str,
    allowed: &[reqwest::Url],
) -> Result<(), TamsError> {
    if allowed
        .iter()
        .any(|a| crate::secret::same_origin(a, gateway))
    {
        return Ok(());
    }
    let ok = gateway.scheme() == "https"
        && gateway.username().is_empty()
        && gateway.password().is_none()
        && derive_service_id(gateway.as_str()).as_deref() == Some(service_id);
    if ok {
        Ok(())
    } else {
        Err(TamsError::Invalid(format!(
            "OSC auth: refusing to send a SAT for service '{service_id}' to {}: not an HTTPS OSC \
             instance of that service; allow-list the gateway explicitly to permit it",
            crate::secret::redact_url(gateway.as_str())
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn service_id_derivation() {
        let d = derive_service_id;
        assert_eq!(
            d("https://acme-tams.eyevinn-tams-gateway.auto.prod.osaas.io/").as_deref(),
            Some("eyevinn-tams-gateway")
        );
        assert_eq!(
            d("https://a-b.eyevinn-test-adserver.auto.prod.osaas.io:443/flows").as_deref(),
            Some("eyevinn-test-adserver")
        );
        assert_eq!(d("https://tams.example.com"), None);
        assert_eq!(d("https://osaas.io"), None);
        assert_eq!(d("https://x.osaas.io"), None);
        // user-info lookalike: the request goes to evil.example
        assert_eq!(d("https://a.svc.auto.prod.osaas.io:pw@evil.example/"), None);
        assert_eq!(d("not a url"), None);
    }

    #[test]
    fn osc_gateway_check() {
        let u = |s: &str| reqwest::Url::parse(s).unwrap();
        let good = u("https://acme-g.eyevinn-tams-gateway.auto.prod.osaas.io");
        assert!(check_osc_gateway(&good, "eyevinn-tams-gateway", &[]).is_ok());
        assert!(check_osc_gateway(&good, "other-service", &[]).is_err());
        assert!(check_osc_gateway(
            &u("http://acme-g.eyevinn-tams-gateway.auto.prod.osaas.io"),
            "eyevinn-tams-gateway",
            &[]
        )
        .is_err());
        assert!(
            check_osc_gateway(&u("https://evil.example"), "eyevinn-tams-gateway", &[]).is_err()
        );
        assert!(check_osc_gateway(
            &u("https://u:p@acme-g.eyevinn-tams-gateway.auto.prod.osaas.io"),
            "eyevinn-tams-gateway",
            &[]
        )
        .is_err());
        let evil = u("https://my-gw.example.com");
        assert!(check_osc_gateway(&evil, "x", std::slice::from_ref(&evil)).is_ok());
    }

    #[test]
    fn refresh_timing() {
        let now = t(1_000_000);
        // no expiry: 50 min
        assert_eq!(sat_refresh_at(None, now), now + Duration::from_secs(3000));
        // 1 h lifetime: 5 min margin -> 55 min, capped to 50 min
        assert_eq!(
            sat_refresh_at(Some(now + Duration::from_secs(3600)), now),
            now + Duration::from_secs(3000)
        );
        // 10 min lifetime: 5 min before expiry
        assert_eq!(
            sat_refresh_at(Some(now + Duration::from_secs(600)), now),
            now + Duration::from_secs(300)
        );
        // 4 min lifetime: half-way
        assert_eq!(
            sat_refresh_at(Some(now + Duration::from_secs(240)), now),
            now + Duration::from_secs(120)
        );
        // already expired by our clock: floor
        assert_eq!(sat_refresh_at(Some(t(5)), now), now + SAT_MIN_REFRESH);
    }

    #[test]
    fn expiry_parsing() {
        use serde_json::json;
        assert_eq!(
            sat_expiry("x", Some(&json!(1_700_000_000u64))),
            Some(t(1_700_000_000))
        );
        assert_eq!(
            sat_expiry("x", Some(&json!(1_700_000_000_000u64))),
            Some(t(1_700_000_000))
        );
        assert_eq!(
            sat_expiry("x", Some(&json!("1700000000"))),
            Some(t(1_700_000_000))
        );
        assert_eq!(sat_expiry("x", Some(&json!("2030-01-01T00:00:00Z"))), None);
        assert_eq!(sat_expiry("x", None), None);
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":1700000500}"#);
        let jwt = format!("h.{payload}.s");
        assert_eq!(sat_expiry(&jwt, None), Some(t(1_700_000_500)));
        assert_eq!(
            sat_expiry(&jwt, Some(&json!(1_700_000_000u64))),
            Some(t(1_700_000_000))
        );
    }

    #[test]
    fn auth_mode_parse() {
        assert_eq!("OSC".parse::<AuthMode>().unwrap(), AuthMode::Osc);
        assert_eq!(" static ".parse::<AuthMode>().unwrap(), AuthMode::Static);
        assert!("basic".parse::<AuthMode>().is_err());
    }

    #[test]
    fn providers_debug_never_show_tokens() {
        let s = StaticToken::new("sekrit-token");
        assert!(!format!("{s:?}").contains("sekrit"));
        let svc = OscTokenService::new(OscTokenConfig::default()).unwrap();
        let p = OscTokenProvider::new(svc, Secret::new("sekrit-pat"), "svc");
        assert!(!format!("{p:?}").contains("sekrit"));
    }
}
