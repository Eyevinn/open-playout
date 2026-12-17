use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use serde_json::Value;
use std::collections::BTreeSet;
use tower::ServiceExt;

/// Control implementation for tests; never called by the 501 skeleton.
struct NoControl;
impl PlayoutControl for NoControl {
    async fn edit(&self, _: EditRequest) -> Result<EditApplied, ControlError> {
        Err(ControlError::Unavailable("test".into()))
    }
    async fn take(&self, _: &str, _: Option<u64>) -> Result<EditApplied, ControlError> {
        Err(ControlError::Unavailable("test".into()))
    }
    async fn cut(&self, _: Option<u64>) -> Result<EditApplied, ControlError> {
        Err(ControlError::Unavailable("test".into()))
    }
    fn playlist(&self) -> Arc<Playlist> {
        unreachable!()
    }
    fn view(&self) -> ControlView {
        unreachable!()
    }
    fn events_since(&self, _: u64) -> Vec<StatusEvent> {
        unreachable!()
    }
}

async fn call(
    app: Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Value, Option<String>) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(a) = auth {
        b = b.header("authorization", a);
    }
    let resp = app
        .oneshot(b.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let ct = resp
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v, ct)
}

fn app(token: Option<&str>) -> Router {
    let cfg = ControlConfig {
        token: token.map(Arc::from),
    };
    router(&cfg, Some(Arc::new(NoControl)))
}

#[test]
fn openapi_documents_every_route_and_error_code() {
    let doc: Value = serde_json::from_str(OPENAPI_JSON).expect("openapi.json is valid JSON");
    let paths = doc["paths"].as_object().unwrap();
    let documented: BTreeSet<(String, String)> = paths
        .iter()
        .flat_map(|(p, ops)| {
            ops.as_object()
                .unwrap()
                .keys()
                .filter(|k| ["get", "put", "patch", "post", "delete"].contains(&k.as_str()))
                .map(move |m| (m.to_uppercase(), p.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    let implemented: BTreeSet<(String, String)> = ROUTES
        .iter()
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
    assert_eq!(documented, implemented, "openapi.json and ROUTES differ");

    let codes: BTreeSet<&str> = doc["components"]["schemas"]["Problem"]["properties"]["code"]
        ["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let known: BTreeSet<&str> = ERROR_CODES.iter().copied().collect();
    assert_eq!(codes, known, "Problem.code enum and ERROR_CODES differ");
}

#[tokio::test]
async fn control_routes_are_501_problem_json() {
    for (m, p) in [
        ("GET", "/playlist"),
        ("PUT", "/playlist"),
        ("PATCH", "/playlist"),
        ("POST", "/take"),
        ("POST", "/cut"),
        ("GET", "/status"),
        ("GET", "/events"),
    ] {
        let (s, v, ct) = call(app(None), m, p, None, vec![]).await;
        assert_eq!(s, StatusCode::NOT_IMPLEMENTED, "{m} {p}");
        assert_eq!(ct.as_deref(), Some("application/problem+json"));
        assert_eq!(v["code"], "not_implemented");
    }
}

#[tokio::test]
async fn bearer_token_protects_control_routes_only() {
    let (s, v, _) = call(app(Some("s3cret")), "GET", "/status", None, vec![]).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("unauthorized"))
    );
    let (s, _, _) = call(
        app(Some("s3cret")),
        "GET",
        "/status",
        Some("Bearer wrong"),
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _, _) = call(
        app(Some("s3cret")),
        "GET",
        "/status",
        Some("Bearer s3cret"),
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::NOT_IMPLEMENTED); // authorised, reaches the stub
    let (s, _, _) = call(app(Some("s3cret")), "GET", "/health", None, vec![]).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, _) = call(app(Some("s3cret")), "GET", "/openapi.json", None, vec![]).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn oversized_body_is_413_problem_json() {
    // The 501 stubs do not read the body; the limit applies once handlers extract it.
    // Exercise the normaliser directly with a body-reading route.
    use axum::routing::post;
    let r: Router = Router::new()
        .route("/x", post(|_b: axum::body::Bytes| async {}))
        .layer(DefaultBodyLimit::max(16))
        .layer(from_fn(auth::log_and_normalize));
    let (s, v, ct) = call(r, "POST", "/x", None, vec![b'a'; 64]).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(ct.as_deref(), Some("application/problem+json"));
    assert_eq!(v["code"], "payload_too_large");
}

#[tokio::test]
async fn ready_reflects_pipeline_state() {
    let cfg = ControlConfig::default();
    let (s, v, _) = call(
        router::<NoControl>(&cfg, None),
        "GET",
        "/ready",
        None,
        vec![],
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("not_ready"))
    );
    let (s, _, _) = call(app(None), "GET", "/ready", None, vec![]).await;
    assert_eq!(s, StatusCode::OK);
}
