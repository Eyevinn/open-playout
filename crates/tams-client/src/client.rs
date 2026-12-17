//! The async TAMS HTTP client.
//!
//! Patterns ported/adapted from Eyevinn/strom `backend/src/tams/client.rs` and
//! `.../replay/source/tams.rs` and Eyevinn/open-replay `src/lib/tams.ts` (Apache-2.0):
//! paging by `X-Paging-NextKey` with `Link rel=next` fallback, same-origin-only
//! credentials, presigned object URLs fetched on a separate credential-less client,
//! 404 = gone vs everything else = unknown, long-poll `newer_than`/`wait_ms`.

use crate::auth::{
    check_osc_gateway, derive_service_id, AuthHeader, AuthMode, NoAuth, OscTokenConfig,
    OscTokenProvider, OscTokenService, StaticToken, TokenProvider,
};
use crate::error::{TamsError, UnavailableKind};
use crate::model::{
    link_next, parse_segment, Flow, PageToken, PageTokenInner, SegmentPage, SegmentQuery,
};
use crate::secret::{bounded, redact_url, same_origin, same_origin_redirects, Secret};
use crate::timerange::{format_timestamp, TimeRange};
use playout_core::MediaSegment;
use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::{StatusCode, Url};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};
use uuid::Uuid;

/// Largest metadata (JSON) response read from the gateway.
const MAX_JSON_BYTES: usize = 32 * 1024 * 1024;
/// At most this many bytes of an error body are read (for the error message only).
const MAX_ERROR_READ_BYTES: usize = 4 * 1024;

/// Read a bounded excerpt of an error response body without buffering the whole body.
pub(crate) async fn error_excerpt(mut resp: reqwest::Response) -> String {
    let mut buf: Vec<u8> = Vec::new();
    while buf.len() < MAX_ERROR_READ_BYTES {
        match resp.chunk().await {
            Ok(Some(c)) => {
                let room = MAX_ERROR_READ_BYTES - buf.len();
                buf.extend_from_slice(&c[..c.len().min(room)]);
            }
            _ => break,
        }
    }
    bounded(String::from_utf8_lossy(&buf).into_owned())
}
/// Default cap for [`TamsClient::fetch_object`]: a TAMS segment is seconds of media.
pub const MAX_OBJECT_BYTES: u64 = 256 * 1024 * 1024;

/// Static client settings (everything except credentials).
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// Per-request timeout (long-poll adds `wait_ms`). Default 30 s.
    pub timeout: Duration,
    /// Retries of idempotent GETs on network errors and 429/502/503/504. Default 2.
    pub max_retries: u32,
    /// Base delay between retries (multiplied by attempt number). Default 250 ms.
    pub retry_delay: Duration,
    /// Page cap for [`TamsClient::list_segments`]; more pages than this is
    /// [`TamsError::Truncated`], never a partial result. Default 200.
    pub max_pages: usize,
    /// Page size requested when the query sets none. Default: store default.
    pub page_size: Option<u32>,
    /// Slack when checking that segments cover a requested range (rounding of
    /// segment boundaries at the container timescale). Default 1 ms.
    pub coverage_tolerance: Duration,
    /// Poll interval of [`TamsClient::resolve_window`] when the store ignores
    /// `newer_than`/`wait_ms` (answers at once with nothing newer). Default 500 ms
    /// (`PLAYOUT_LIVE_POLL_MS`).
    pub live_poll: Duration,
    pub auth_header: AuthHeader,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions {
            timeout: Duration::from_secs(30),
            max_retries: 2,
            retry_delay: Duration::from_millis(250),
            max_pages: 200,
            page_size: None,
            coverage_tolerance: Duration::from_millis(1),
            live_poll: Duration::from_millis(500),
            auth_header: AuthHeader::default(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Inner {
    pub(crate) base: Url,
    pub(crate) auth: Arc<dyn TokenProvider>,
    /// Carries credentials; same-origin redirects only.
    pub(crate) api: reqwest::Client,
    /// Presigned object fetches: never any credentials.
    pub(crate) objects: reqwest::Client,
    pub(crate) opts: ClientOptions,
}

/// Async TAMS client for one gateway. Cheap to clone.
#[derive(Debug, Clone)]
pub struct TamsClient {
    pub(crate) inner: Arc<Inner>,
}

/// Builder for [`TamsClient`].
#[derive(Debug)]
pub struct TamsClientBuilder {
    base: String,
    provider: Option<Arc<dyn TokenProvider>>,
    osc: bool,
    osc_pat: Option<Secret>,
    osc_service_id: Option<String>,
    osc_cfg: OscTokenConfig,
    osc_svc: Option<Arc<OscTokenService>>,
    allowed: Vec<String>,
    opts: ClientOptions,
}

impl TamsClient {
    pub fn builder(base_url: impl Into<String>) -> TamsClientBuilder {
        TamsClientBuilder {
            base: base_url.into(),
            provider: None,
            osc: false,
            osc_pat: None,
            osc_service_id: None,
            osc_cfg: OscTokenConfig::default(),
            osc_svc: None,
            allowed: Vec::new(),
            opts: ClientOptions::default(),
        }
    }

    pub fn base_url(&self) -> &Url {
        &self.inner.base
    }

    pub fn options(&self) -> &ClientOptions {
        &self.inner.opts
    }

    // -- URL building ------------------------------------------------------

    fn flow_url(&self, flow_id: Uuid, tail: &[&str]) -> Url {
        let mut u = self.inner.base.clone();
        {
            let mut seg = u.path_segments_mut().expect("http(s) URLs can be a base");
            seg.pop_if_empty().push("flows").push(&flow_id.to_string());
            for t in tail {
                seg.push(t);
            }
        }
        u.set_query(None);
        u
    }

    // -- low-level GET -----------------------------------------------------

    fn auth_headers(&self, token: &Secret) -> Result<Vec<(&'static str, HeaderValue)>, TamsError> {
        let mut v = HeaderValue::from_str(&format!("Bearer {}", token.expose())).map_err(|_| {
            TamsError::Invalid("token contains characters not allowed in a header".into())
        })?;
        v.set_sensitive(true);
        let h = self.inner.opts.auth_header;
        let mut out = Vec::new();
        if matches!(h, AuthHeader::Authorization | AuthHeader::Both) {
            out.push((AUTHORIZATION.as_str(), v.clone()));
        }
        if matches!(h, AuthHeader::XJwt | AuthHeader::Both) {
            out.push(("x-jwt", v));
        }
        Ok(out)
    }

    /// GET `url` (which must be on the gateway origin) with credentials, 401 token refresh
    /// and transient-failure retries. Returns the raw response; callers map the status.
    async fn get(&self, url: Url, extra_timeout: Duration) -> Result<reqwest::Response, TamsError> {
        if !same_origin(&url, &self.inner.base) {
            return Err(TamsError::unavailable(
                UnavailableKind::Protocol,
                format!(
                    "refusing request with credentials to foreign origin {}",
                    redact_url(url.as_str())
                ),
            ));
        }
        let mut auth_retried = false;
        let mut attempt = 0u32;
        loop {
            let token = self.inner.auth.token().await?;
            let mut rb = self
                .inner
                .api
                .get(url.clone())
                .timeout(self.inner.opts.timeout + extra_timeout);
            if let Some(t) = &token {
                for (name, value) in self.auth_headers(t)? {
                    rb = rb.header(name, value);
                }
            }
            match rb.send().await {
                Ok(resp) => {
                    let st = resp.status();
                    if st == StatusCode::UNAUTHORIZED && token.is_some() && !auth_retried {
                        auth_retried = true;
                        if self.inner.auth.invalidate().await {
                            debug!(
                                "TAMS: 401 from {}, retrying once with a fresh token",
                                redact_url(url.as_str())
                            );
                            continue;
                        }
                    }
                    if matches!(st.as_u16(), 429 | 500 | 502 | 503 | 504)
                        && attempt < self.inner.opts.max_retries
                    {
                        attempt += 1;
                        self.backoff(attempt).await;
                        continue;
                    }
                    return Ok(resp);
                }
                Err(e) => {
                    let transient =
                        e.is_connect() || e.is_timeout() || e.is_request() || e.is_body();
                    if transient && attempt < self.inner.opts.max_retries {
                        attempt += 1;
                        self.backoff(attempt).await;
                        continue;
                    }
                    return Err(TamsError::unavailable(
                        UnavailableKind::Network,
                        format!("GET {}: {}", redact_url(url.as_str()), e.without_url()),
                    ));
                }
            }
        }
    }

    async fn backoff(&self, attempt: u32) {
        let d = self.inner.opts.retry_delay * attempt;
        if !d.is_zero() {
            tokio::time::sleep(d).await;
        }
    }

    /// Map a non-success status to the error classes. `what` names the resource for `Gone`.
    async fn check(resp: reqwest::Response, what: &str) -> Result<reqwest::Response, TamsError> {
        let st = resp.status();
        if st.is_success() {
            return Ok(resp);
        }
        let url = redact_url(resp.url().as_str());
        let body = error_excerpt(resp).await;
        Err(match st.as_u16() {
            404 => TamsError::gone(format!("{what} not found")),
            401 | 403 => TamsError::Unavailable {
                kind: UnavailableKind::Auth,
                status: Some(st.as_u16()),
                detail: format!("gateway rejected credentials for {url}: {body}"),
            },
            300..=399 => TamsError::Unavailable {
                kind: UnavailableKind::Protocol,
                status: Some(st.as_u16()),
                detail: format!("redirect from {url} not followed (cross-origin or too many hops)"),
            },
            code => TamsError::Unavailable {
                kind: UnavailableKind::Server,
                status: Some(code),
                detail: format!("{url}: {body}"),
            },
        })
    }

    async fn read_json(resp: reqwest::Response) -> Result<serde_json::Value, TamsError> {
        let proto = |m: String| TamsError::unavailable(UnavailableKind::Protocol, m);
        if resp
            .content_length()
            .is_some_and(|l| l > MAX_JSON_BYTES as u64)
        {
            return Err(proto("response too large".into()));
        }
        // Stream the body and stop as soon as the cap is exceeded: a missing or lying
        // Content-Length (chunked encoding) must not let a hostile server exhaust memory.
        let mut resp = resp;
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| {
            TamsError::unavailable(
                UnavailableKind::Network,
                format!("reading body: {}", e.without_url()),
            )
        })? {
            if bytes.len() + chunk.len() > MAX_JSON_BYTES {
                return Err(proto("response too large".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|e| proto(format!("invalid JSON: {e}")))
    }

    // -- flows -------------------------------------------------------------

    /// `GET /flows/{id}`. 404 is [`TamsError::Gone`].
    pub async fn get_flow(&self, flow_id: Uuid) -> Result<Flow, TamsError> {
        let resp = self
            .get(self.flow_url(flow_id, &[]), Duration::ZERO)
            .await?;
        let resp = Self::check(resp, &format!("flow {flow_id}")).await?;
        Flow::parse(&Self::read_json(resp).await?)
    }

    // -- segments ----------------------------------------------------------

    fn segments_url(
        &self,
        flow_id: Uuid,
        q: &SegmentQuery,
        page: Option<&PageToken>,
    ) -> Result<Url, TamsError> {
        if let Some(PageToken(PageTokenInner::Url(u))) = page {
            // Already validated as same-origin when the token was created.
            return Url::parse(u).map_err(|_| TamsError::Invalid("bad page token".into()));
        }
        let mut u = self.flow_url(flow_id, &["segments"]);
        {
            let mut p = u.query_pairs_mut();
            if let Some(tr) = &q.timerange {
                p.append_pair("timerange", &tr.to_string());
            }
            if let Some(l) = q.limit.or(self.inner.opts.page_size) {
                p.append_pair("limit", &l.to_string());
            }
            if q.reverse_order {
                p.append_pair("reverse_order", "true");
            }
            if q.include_object_timerange {
                p.append_pair("include_object_timerange", "true");
            }
            if let Some(n) = q.newer_than {
                p.append_pair("newer_than", &format_timestamp(n));
            }
            if let Some(w) = q.wait_ms {
                p.append_pair("wait_ms", &w.to_string());
            }
            if let Some(PageToken(PageTokenInner::Key(k))) = page {
                p.append_pair("page", k);
            }
        }
        Ok(u)
    }

    /// One page of a segment listing. `page` is the token from the previous page.
    /// `newer_than`/`wait_ms` only apply to the first page.
    pub async fn list_segments_page(
        &self,
        flow_id: Uuid,
        q: &SegmentQuery,
        page: Option<&PageToken>,
    ) -> Result<SegmentPage, TamsError> {
        let url = self.segments_url(flow_id, q, page)?;
        let hold = if page.is_none() {
            q.wait_ms.unwrap_or(0)
        } else {
            0
        };
        let resp = self.get(url.clone(), Duration::from_millis(hold)).await?;
        let resp = Self::check(resp, &format!("segments of flow {flow_id}")).await?;
        let next = self.next_token(&url, resp.headers())?;
        let body = Self::read_json(resp).await?;
        let arr = body.as_array().ok_or_else(|| {
            TamsError::unavailable(
                UnavailableKind::Protocol,
                "segment listing is not a JSON array",
            )
        })?;
        let segments = arr
            .iter()
            .map(parse_segment)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SegmentPage { segments, next })
    }

    /// Prefer the opaque `X-Paging-NextKey` (sent back as `page`); fall back to `Link rel=next`.
    /// A `Link` leaving the gateway origin is refused.
    fn next_token(
        &self,
        current: &Url,
        headers: &reqwest::header::HeaderMap,
    ) -> Result<Option<PageToken>, TamsError> {
        if let Some(k) = headers
            .get("x-paging-nextkey")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            return Ok(Some(PageToken(PageTokenInner::Key(k.to_string()))));
        }
        let Some(link) = headers
            .get_all(reqwest::header::LINK)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(link_next)
        else {
            return Ok(None);
        };
        let target = current.join(&link).map_err(|_| {
            TamsError::unavailable(UnavailableKind::Protocol, "unparseable Link rel=next")
        })?;
        if !same_origin(&target, &self.inner.base) {
            return Err(TamsError::unavailable(
                UnavailableKind::Protocol,
                format!(
                    "refusing Link rel=next to foreign origin {}",
                    redact_url(target.as_str())
                ),
            ));
        }
        Ok(Some(PageToken(PageTokenInner::Url(target.to_string()))))
    }

    /// Every segment matching `q`, following all pages. If the listing has more
    /// than `max_pages` pages the result is [`TamsError::Truncated`], never partial.
    /// Segments are returned in the store's order (see `reverse_order`).
    pub async fn list_segments(
        &self,
        flow_id: Uuid,
        q: &SegmentQuery,
    ) -> Result<Vec<MediaSegment>, TamsError> {
        let max_pages = self.inner.opts.max_pages;
        let mut out = Vec::new();
        let mut page: Option<PageToken> = None;
        let mut seen: HashSet<PageToken> = HashSet::new();
        for _ in 0..max_pages {
            let p = self.list_segments_page(flow_id, q, page.as_ref()).await?;
            out.extend(p.segments);
            match p.next {
                None => return Ok(out),
                Some(n) => {
                    if !seen.insert(n.clone()) {
                        return Err(TamsError::unavailable(
                            UnavailableKind::Protocol,
                            "paging loop: repeated next page",
                        ));
                    }
                    page = Some(n);
                }
            }
        }
        warn!("TAMS: listing of flow {flow_id} exceeds {max_pages} pages");
        Err(TamsError::Truncated { max_pages })
    }

    /// Live edge: segments of the flow newer than `after_ns`. Asks the gateway to hold
    /// the request up to `wait` (long-poll `newer_than`/`wait_ms`); a store that does not
    /// know the extension answers at once, so the result is filtered client-side and may be
    /// empty - poll again. Sorted by start time.
    pub async fn wait_for_segments_after(
        &self,
        flow_id: Uuid,
        after_ns: i64,
        wait: Duration,
    ) -> Result<Vec<MediaSegment>, TamsError> {
        let q = SegmentQuery::new()
            .timerange(TimeRange::new(Some(after_ns), None))
            .long_poll(
                after_ns,
                u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            );
        let mut segs: Vec<_> = self
            .list_segments(flow_id, &q)
            .await?
            .into_iter()
            .filter(|s| s.end_ns > after_ns)
            .collect();
        segs.sort_by_key(|s| s.start_ns);
        Ok(segs)
    }

    /// Renew an expired (or soon expiring) presigned URL set: re-list the segment's
    /// time span and return the same object with fresh `get_urls`. If the object is no
    /// longer listed (retention removed it) the result is [`TamsError::Gone`].
    pub async fn refresh_segment(
        &self,
        flow_id: Uuid,
        seg: &MediaSegment,
    ) -> Result<MediaSegment, TamsError> {
        let q = SegmentQuery::new().timerange(TimeRange::from_ns(seg.start_ns, seg.end_ns));
        let fresh = self.list_segments(flow_id, &q).await?;
        let found = fresh.into_iter().find(|s| {
            s.object_id == seg.object_id && s.start_ns == seg.start_ns && s.end_ns == seg.end_ns
        });
        match found {
            Some(s) if !s.urls.is_empty() => Ok(s),
            Some(_) => Err(TamsError::gone(format!(
                "object {} has no get_urls any more",
                seg.object_id
            ))),
            None => Err(TamsError::gone(format!(
                "object {} is no longer listed (retention?)",
                seg.object_id
            ))),
        }
    }

    // -- presigned objects -------------------------------------------------

    /// GET a media object from a presigned URL. Uses a separate client that never
    /// carries credentials. 404/410 is `Gone` (retention removed it); 403 usually means
    /// the URL expired - call [`refresh_segment`](Self::refresh_segment).
    pub async fn fetch_object(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, TamsError> {
        let parsed = Url::parse(url).map_err(|_| TamsError::Invalid("bad object URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(TamsError::Invalid("object URL must be http(s)".into()));
        }
        let shown = redact_url(url);
        let mut resp = self
            .inner
            .objects
            .get(parsed)
            .timeout(self.inner.opts.timeout)
            .send()
            .await
            .map_err(|e| {
                TamsError::unavailable(
                    UnavailableKind::Network,
                    format!("GET {shown}: {}", e.without_url()),
                )
            })?;
        let st = resp.status();
        if !st.is_success() {
            return Err(match st.as_u16() {
                404 | 410 => TamsError::gone(format!("object {shown}")),
                403 => TamsError::Unavailable {
                    kind: UnavailableKind::Auth,
                    status: Some(403),
                    detail: format!("presigned URL rejected (expired?) {shown}"),
                },
                code => TamsError::Unavailable {
                    kind: UnavailableKind::Server,
                    status: Some(code),
                    detail: format!("object {shown}"),
                },
            });
        }
        if resp.content_length().is_some_and(|l| l > max_bytes) {
            return Err(TamsError::Invalid(format!(
                "object {shown} larger than {max_bytes} bytes"
            )));
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| {
            TamsError::unavailable(
                UnavailableKind::Network,
                format!("reading {shown}: {}", e.without_url()),
            )
        })? {
            if buf.len() as u64 + chunk.len() as u64 > max_bytes {
                return Err(TamsError::Invalid(format!(
                    "object {shown} larger than {max_bytes} bytes"
                )));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }
}

impl TamsClientBuilder {
    /// Pick the auth mode like `TAMS_AUTH_MODE` does. `token` is `API_TOKEN` for `static`
    /// (None/empty = no header) or the OSC PAT for `osc`.
    pub fn auth(self, mode: AuthMode, token: Option<Secret>) -> Self {
        match mode {
            AuthMode::Static => match token.filter(|t| !t.is_empty()) {
                Some(t) => self.static_token(t),
                None => self.no_auth(),
            },
            AuthMode::Osc => {
                let mut b = self;
                b.osc = true;
                b.osc_pat = token;
                b.provider = None;
                b
            }
        }
    }
    pub fn no_auth(self) -> Self {
        self.token_provider(Arc::new(NoAuth))
    }
    pub fn static_token(self, token: impl Into<Secret>) -> Self {
        self.token_provider(Arc::new(StaticToken::new(token)))
    }
    /// Plug in any token source.
    pub fn token_provider(mut self, p: Arc<dyn TokenProvider>) -> Self {
        self.provider = Some(p);
        self.osc = false;
        self
    }
    /// OSC mode: mint SATs from this Personal Access Token.
    pub fn osc(mut self, pat: impl Into<Secret>) -> Self {
        self.osc = true;
        self.osc_pat = Some(pat.into());
        self.provider = None;
        self
    }
    /// Explicit OSC serviceId (default: derived from the gateway host).
    pub fn osc_service_id(mut self, id: impl Into<String>) -> Self {
        self.osc_service_id = Some(id.into());
        self
    }
    /// Token service endpoint (default `https://token.svc.prod.osaas.io/servicetoken`).
    pub fn osc_token_url(mut self, url: impl Into<String>) -> Self {
        self.osc_cfg.token_url = url.into();
        self
    }
    /// Token mint attempts and delay (defaults 5 x 0.8 s).
    pub fn osc_retry(mut self, attempts: u32, delay: Duration) -> Self {
        self.osc_cfg.attempts = attempts;
        self.osc_cfg.retry_delay = delay;
        self
    }
    /// Share an existing token service (and its SAT cache) between clients.
    pub fn osc_token_service(mut self, svc: Arc<OscTokenService>) -> Self {
        self.osc_svc = Some(svc);
        self
    }
    /// Allow-list a gateway origin that may receive an OSC SAT although it is not an
    /// HTTPS OSC host of the service (self-hosted gateway, tests).
    pub fn allow_gateway(mut self, url: impl Into<String>) -> Self {
        self.allowed.push(url.into());
        self
    }
    pub fn auth_header(mut self, h: AuthHeader) -> Self {
        self.opts.auth_header = h;
        self
    }
    pub fn options(mut self, o: ClientOptions) -> Self {
        self.opts = o;
        self
    }
    pub fn timeout(mut self, d: Duration) -> Self {
        self.opts.timeout = d;
        self
    }
    pub fn max_pages(mut self, n: usize) -> Self {
        self.opts.max_pages = n;
        self
    }
    pub fn page_size(mut self, n: u32) -> Self {
        self.opts.page_size = Some(n);
        self
    }
    pub fn retries(mut self, n: u32, delay: Duration) -> Self {
        self.opts.max_retries = n;
        self.opts.retry_delay = delay;
        self
    }
    pub fn live_poll(mut self, d: Duration) -> Self {
        self.opts.live_poll = d;
        self
    }

    pub fn coverage_tolerance(mut self, d: Duration) -> Self {
        self.opts.coverage_tolerance = d;
        self
    }

    pub fn build(self) -> Result<TamsClient, TamsError> {
        let base = Url::parse(self.base.trim())
            .map_err(|e| TamsError::Invalid(format!("bad TAMS base URL: {e}")))?;
        if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none() {
            return Err(TamsError::Invalid("TAMS base URL must be http(s)".into()));
        }
        if !base.username().is_empty() || base.password().is_some() {
            return Err(TamsError::Invalid(
                "TAMS base URL must not contain user info".into(),
            ));
        }
        let allowed: Vec<Url> = self
            .allowed
            .iter()
            .map(|a| {
                Url::parse(a.trim())
                    .map_err(|e| TamsError::Invalid(format!("bad allow-listed gateway: {e}")))
            })
            .collect::<Result<_, _>>()?;
        let auth: Arc<dyn TokenProvider> = if self.osc {
            let pat = self.osc_pat.filter(|p| !p.is_empty()).ok_or_else(|| {
                TamsError::Invalid(
                    "OSC auth mode needs a Personal Access Token (OSC_ACCESS_TOKEN)".into(),
                )
            })?;
            let service_id = self
                .osc_service_id
                .or_else(|| derive_service_id(base.as_str()))
                .ok_or_else(|| {
                    TamsError::Invalid(
                        "cannot derive the OSC serviceId from the gateway host; set it explicitly"
                            .into(),
                    )
                })?;
            check_osc_gateway(&base, &service_id, &allowed)?;
            let svc = match self.osc_svc {
                Some(s) => s,
                None => OscTokenService::new(self.osc_cfg)?,
            };
            Arc::new(OscTokenProvider::new(svc, pat, service_id))
        } else {
            self.provider.unwrap_or_else(|| Arc::new(NoAuth))
        };
        let api = reqwest::Client::builder()
            .redirect(same_origin_redirects())
            .user_agent(concat!(
                "open-playout-tams-client/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .map_err(|e| TamsError::Invalid(format!("building HTTP client: {e}")))?;
        let objects = reqwest::Client::builder()
            .user_agent(concat!(
                "open-playout-tams-client/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .map_err(|e| TamsError::Invalid(format!("building HTTP client: {e}")))?;
        Ok(TamsClient {
            inner: Arc::new(Inner {
                base,
                auth,
                api,
                objects,
                opts: self.opts,
            }),
        })
    }
}
