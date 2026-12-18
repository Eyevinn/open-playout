//! `ClipResolver` backed by `tams-client`: one client per TAMS store origin, built lazily
//! from a shared auth configuration (ADR 0001 §14).

use playout_core::{
    FlowFormat, PlaylistItem, Preflight, ResolvedClip, ResolvedWindow, WindowRequest,
};
use playout_pipeline::{ClipResolver, ResolveError};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tams_client::{AuthHeader, AuthMode, Secret, TamsClient, TamsError, UnavailableKind};

/// Auth settings shared by every store (secrets come from env, never from the playlist).
#[derive(Clone, Default)]
pub struct TamsAuthConfig {
    /// None = no auth, otherwise static or osc.
    pub mode: Option<AuthMode>,
    pub api_token: Option<String>,
    pub osc_access_token: Option<String>,
    pub osc_token_url: Option<String>,
    /// Explicit OSC service id (otherwise derived from the gateway host).
    pub osc_service_id: Option<String>,
    pub auth_header: Option<AuthHeader>,
    /// Extra origins a SAT may be sent to (tests / private gateways).
    pub allow_gateways: Vec<String>,
    /// Origins (scheme://host[:port]) the static token may be sent to. The playlist names the
    /// store, so a token is never sent to an origin that is not listed here (empty = never).
    pub static_token_origins: Vec<String>,
}

/// `scheme://host[:port]` of a URL, lowercased, or None if it does not parse as http(s).
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

pub struct TamsResolver {
    cfg: TamsAuthConfig,
    clients: Mutex<HashMap<String, Arc<TamsClient>>>,
}

impl TamsResolver {
    pub fn new(cfg: TamsAuthConfig) -> Self {
        Self {
            cfg,
            clients: Mutex::new(HashMap::new()),
        }
    }

    fn client_for(&self, store: &str) -> Result<Arc<TamsClient>, ResolveError> {
        let origin = store.trim_end_matches('/').to_string();
        // With TAMS_URL set, a playlist (or a control-API edit) may only name those stores, in
        // every auth mode: otherwise anyone who can reach the API could make this server fetch
        // arbitrary URLs.
        if !self.cfg.static_token_origins.is_empty() {
            let allowed = origin_of(&origin).is_some_and(|o| {
                self.cfg
                    .static_token_origins
                    .iter()
                    .filter_map(|a| origin_of(a))
                    .any(|a| a == o)
            });
            if !allowed {
                return Err(ResolveError::Other(format!(
                    "store {} is not in the configured TAMS_URL allow-list",
                    tams_client::redact_url(&origin)
                )));
            }
        }
        let mut map = self.clients.lock().expect("clients lock");
        if let Some(c) = map.get(&origin) {
            return Ok(c.clone());
        }
        let mut b = TamsClient::builder(origin.clone());
        // Poll interval for gateways that ignore `newer_than`/`wait_ms` (C2).
        if let Some(ms) = live_poll_ms(std::env::var("PLAYOUT_LIVE_POLL_MS").ok().as_deref()) {
            b = b.live_poll(std::time::Duration::from_millis(ms));
        }
        match self.cfg.mode {
            None => b = b.no_auth(),
            Some(AuthMode::Static) => match &self.cfg.api_token {
                Some(t) => {
                    // The token only goes to an origin the operator listed (TAMS_URL): a
                    // playlist must not be able to redirect it to another host.
                    let allowed = origin_of(&origin).is_some_and(|o| {
                        self.cfg
                            .static_token_origins
                            .iter()
                            .filter_map(|a| origin_of(a))
                            .any(|a| a == o)
                    });
                    if !allowed {
                        return Err(ResolveError::Other(format!(
                            "store {} is not in the configured TAMS_URL allow-list; \
                             refusing to send the static token",
                            tams_client::redact_url(&origin)
                        )));
                    }
                    b = b.static_token(Secret::new(t.clone()))
                }
                None => b = b.no_auth(),
            },
            Some(AuthMode::Osc) => {
                let pat = self.cfg.osc_access_token.clone().ok_or_else(|| {
                    ResolveError::Other("TAMS auth mode osc needs OSC_ACCESS_TOKEN".into())
                })?;
                b = b.osc(Secret::new(pat));
                if let Some(u) = &self.cfg.osc_token_url {
                    b = b.osc_token_url(u.clone());
                }
                if let Some(id) = &self.cfg.osc_service_id {
                    b = b.osc_service_id(id.clone());
                }
            }
        }
        if let Some(h) = self.cfg.auth_header {
            b = b.auth_header(h);
        }
        for g in &self.cfg.allow_gateways {
            b = b.allow_gateway(g.clone());
        }
        let client = Arc::new(b.build().map_err(map_err)?);
        map.insert(origin, client.clone());
        Ok(client)
    }
}

/// `PLAYOUT_LIVE_POLL_MS`: 10..=60000 ms; anything else keeps the client default (500 ms).
fn live_poll_ms(v: Option<&str>) -> Option<u64> {
    v?.trim()
        .parse::<u64>()
        .ok()
        .filter(|m| (10..=60_000).contains(m))
}

fn map_err(e: TamsError) -> ResolveError {
    match &e {
        TamsError::Gone { .. } => ResolveError::Gone(e.to_string()),
        TamsError::NotCovered { .. } => ResolveError::NotFound(e.to_string()),
        TamsError::Unavailable { kind, .. } => match kind {
            UnavailableKind::Auth
            | UnavailableKind::Network
            | UnavailableKind::Server
            | UnavailableKind::Protocol => ResolveError::Unavailable(e.to_string()),
        },
        _ => ResolveError::Other(e.to_string()),
    }
}

impl ClipResolver for TamsResolver {
    async fn resolve(&self, item: &PlaylistItem) -> Result<ResolvedClip, ResolveError> {
        let client = self.client_for(&item.tams.store)?;
        client.resolve(item).await.map_err(map_err)
    }

    async fn resolve_window(
        &self,
        item: &PlaylistItem,
        req: &WindowRequest,
    ) -> Result<ResolvedWindow, ResolveError> {
        let client = self.client_for(&item.tams.store)?;
        client
            .resolve_window(&item.tams, req)
            .await
            .map_err(map_err)
    }

    async fn preflight(
        &self,
        item: &PlaylistItem,
        program: &FlowFormat,
    ) -> Result<Preflight, ResolveError> {
        let client = self.client_for(&item.tams.store)?;
        client.preflight(&item.tams, program).await.map_err(map_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(origins: &[&str]) -> TamsAuthConfig {
        TamsAuthConfig {
            mode: Some(AuthMode::Static),
            api_token: Some("secret-token".into()),
            static_token_origins: origins.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn live_poll_env_parsing() {
        assert_eq!(live_poll_ms(Some("250")), Some(250));
        assert_eq!(live_poll_ms(Some(" 500 ")), Some(500));
        for bad in [
            None,
            Some(""),
            Some("x"),
            Some("0"),
            Some("5"),
            Some("999999"),
        ] {
            assert_eq!(live_poll_ms(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn origin_parsing() {
        assert_eq!(
            origin_of("HTTPS://Ex.com:8/a?b").as_deref(),
            Some("https://ex.com:8")
        );
        assert_eq!(origin_of("ftp://x"), None);
        assert_eq!(origin_of("https://u:p@x/"), None);
    }

    #[test]
    fn static_token_refused_for_unlisted_store() {
        let r = TamsResolver::new(cfg(&["https://tams.example.com"]));
        let err = r
            .client_for("https://evil.example.org")
            .expect_err("refused");
        assert!(!err.to_string().contains("secret-token"));
        assert!(r.client_for("https://tams.example.com/").is_ok());
        assert!(r.client_for("https://tams.example.com.evil.org").is_err());
        let none = TamsResolver::new(cfg(&[]));
        assert!(none.client_for("https://tams.example.com").is_err());
    }

    #[test]
    fn allow_list_applies_without_auth_too() {
        let c = TamsAuthConfig {
            static_token_origins: vec!["https://tams.example.com".into()],
            ..Default::default()
        };
        let r = TamsResolver::new(c);
        assert!(r.client_for("https://tams.example.com").is_ok());
        assert!(r.client_for("http://169.254.169.254").is_err());
        // no allow-list configured: unchanged behaviour
        let open = TamsResolver::new(TamsAuthConfig::default());
        assert!(open.client_for("https://anything.example.org").is_ok());
    }
}
