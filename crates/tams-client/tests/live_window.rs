//! `resolve_window` / `preflight` against a wiremock-simulated gateway (M3 live flows).
//! Gateway 0.3.0 facts: no `ts_offset`/`object_timerange` stored (offset 0), presigned
//! plain GET URLs, `newer_than`/`wait_ms` support unverified (polling fallback).

use playout_core::{FlowFormat, TamsRef, WindowRequest};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tams_client::{TamsClient, TamsClientBuilder, TamsError, UnavailableKind};
use uuid::Uuid;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const FLOW: &str = "11111111-1111-1111-1111-111111111111";
const SEC: i64 = 1_000_000_000;

fn builder(server: &MockServer) -> TamsClientBuilder {
    TamsClient::builder(server.uri())
        .retries(0, Duration::ZERO)
        .live_poll(Duration::from_millis(20))
}

fn video_flow(timerange: Option<&str>) -> Value {
    let mut v = json!({
        "id": FLOW, "source_id": "s", "format": "urn:x-nmos:format:video",
        "codec": "video/h264", "container": "video/mp2t",
        "essence_parameters": {"frame_rate": {"numerator": 25, "denominator": 1},
                               "frame_width": 1280, "frame_height": 720}
    });
    if let Some(t) = timerange {
        v["timerange"] = json!(t);
    }
    v
}

fn seg(obj: &str, s: i64, e: i64) -> Value {
    json!({
        "object_id": obj,
        "timerange": format!("[{s}:0_{e}:0)"),
        "ts_offset": "0:0",
        "get_urls": [{"url": format!("https://objects.example/{obj}?X-Amz-Signature=SIG"), "label": "s3"}]
    })
}

fn tams_ref(store: &str, tr: &str) -> TamsRef {
    TamsRef {
        store: store.into(),
        flow_id: FLOW.parse::<Uuid>().unwrap(),
        timerange: tr.into(),
        ..Default::default()
    }
}

fn window(from: i64, to: i64) -> WindowRequest {
    WindowRequest {
        item_id: "it".into(),
        from_ns: from * SEC,
        to_ns: to * SEC,
        after_ns: None,
        wait_ms: 0,
    }
}

async fn mount_flow(s: &MockServer, body: Value) {
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(s)
        .await;
}

/// Plain window listing (no `reverse_order`).
async fn mount_window(s: &MockServer, segs: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .and(query_param_is_missing("reverse_order"))
        .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(segs)))
        .mount(s)
        .await;
}

/// Newest-segment query used for the live head.
async fn mount_head(s: &MockServer, segs: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .and(query_param("reverse_order", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(segs)))
        .mount(s)
        .await;
}

// ------------------------------------------------------------------ resolve_window

#[tokio::test]
async fn plain_window_lists_sorts_and_reports_coverage() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(Some("[0:0_60:0)"))).await;
    mount_window(
        &s,
        vec![seg("b", 10, 20), seg("a", 0, 10), seg("c", 20, 30)],
    )
    .await;
    let c = builder(&s).build().unwrap();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[0:0_30:0)"), &window(0, 30))
        .await
        .unwrap();
    let ids: Vec<_> = w.segments.iter().map(|x| x.object_id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"]);
    assert_eq!(w.covered_to_ns, 30 * SEC);
    assert!(w.ended, "flow timerange has an end");
    assert_eq!(w.head_ns, None, "bounded item: no head query");
    assert_eq!(w.format.width, Some(1280));
    assert!(w.segments.iter().all(|x| x.ts_offset_ns == 0));
    // No head query was made.
    let reqs = s.received_requests().await.unwrap();
    assert!(!reqs
        .iter()
        .any(|r| r.url.query().unwrap_or("").contains("reverse_order")));
}

#[tokio::test]
async fn window_sent_as_half_open_timerange() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_window(&s, vec![seg("a", 0, 10)]).await;
    let c = builder(&s).build().unwrap();
    c.resolve_window(&tams_ref(&s.uri(), "[0:0_10:0)"), &window(2, 8))
        .await
        .unwrap();
    let reqs = s.received_requests().await.unwrap();
    let q = reqs
        .iter()
        .find_map(|r| r.url.query().filter(|q| q.contains("timerange")))
        .unwrap();
    assert!(q.contains("timerange=%5B2%3A0_8%3A0%29"), "{q}");
}

#[tokio::test]
async fn growing_flow_window_partial_then_extended() {
    // The window reaches beyond the head: covered_to stops at the head, head_ns is set.
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(Some("[0:0_"))).await;
    mount_window(&s, vec![seg("a", 100, 102), seg("b", 102, 104)]).await;
    mount_head(&s, vec![seg("b", 102, 104)]).await;
    let c = builder(&s).build().unwrap();
    let r = tams_ref(&s.uri(), "[100:0_");
    let w = c.resolve_window(&r, &window(100, 120)).await.unwrap();
    assert_eq!(w.covered_to_ns, 104 * SEC);
    assert_eq!(w.head_ns, Some(104 * SEC));
    assert!(!w.ended, "open flow timerange");
    assert_eq!(w.segments.len(), 2);
}

#[tokio::test]
async fn gap_is_reported_not_hidden() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_window(
        &s,
        vec![seg("a", 0, 10), seg("b", 10, 20), seg("c", 25, 30)],
    )
    .await;
    let c = builder(&s).build().unwrap();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[0:0_30:0)"), &window(0, 30))
        .await
        .unwrap();
    assert_eq!(w.covered_to_ns, 20 * SEC, "coverage stops at the gap");
    assert_eq!(
        w.segments.len(),
        3,
        "segment after the gap is still returned"
    );
    assert_eq!(w.segments[2].start_ns, 25 * SEC);
}

#[tokio::test]
async fn gap_at_window_start_means_nothing_covered() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_window(&s, vec![seg("a", 5, 10)]).await;
    let c = builder(&s).build().unwrap();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[0:0_10:0)"), &window(0, 10))
        .await
        .unwrap();
    assert_eq!(w.covered_to_ns, 0);
    assert_eq!(w.segments.len(), 1);
}

#[tokio::test]
async fn empty_window_is_ok_with_head_for_live() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(Some("[0:0_"))).await;
    mount_window(&s, vec![]).await;
    mount_head(&s, vec![seg("newest", 40, 42)]).await;
    let c = builder(&s).build().unwrap();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[50:0_"), &window(50, 70))
        .await
        .unwrap();
    assert!(w.segments.is_empty());
    assert_eq!(w.covered_to_ns, 50 * SEC);
    assert_eq!(w.head_ns, Some(42 * SEC), "head is behind the window");
}

#[tokio::test]
async fn empty_flow_has_no_head() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_window(&s, vec![]).await;
    mount_head(&s, vec![]).await;
    let c = builder(&s).build().unwrap();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[0:0_"), &window(0, 20))
        .await
        .unwrap();
    assert!(w.segments.is_empty());
    assert_eq!(w.head_ns, None);
}

#[tokio::test]
async fn head_query_failure_falls_back_to_window() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_window(&s, vec![seg("a", 0, 4)]).await;
    Mock::given(method("GET"))
        .and(query_param("reverse_order", "true"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&s)
        .await;
    let c = builder(&s).build().unwrap();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[0:0_"), &window(0, 20))
        .await
        .unwrap();
    assert_eq!(w.head_ns, Some(4 * SEC));
}

#[tokio::test]
async fn paging_during_growth_dedupes_across_pages() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    let seg_path = format!("/flows/{FLOW}/segments");
    // Page 2 repeats "b" (the listing shifted because "z" was appended meanwhile).
    Mock::given(method("GET"))
        .and(path(seg_path.clone()))
        .and(query_param("page", "k2"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([seg("b", 10, 20), seg("c", 20, 30)])),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(seg_path))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Paging-NextKey", "k2")
                .set_body_json(json!([seg("a", 0, 10), seg("b", 10, 20)])),
        )
        .mount(&s)
        .await;
    let c = builder(&s).build().unwrap();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[0:0_30:0)"), &window(0, 30))
        .await
        .unwrap();
    let ids: Vec<_> = w.segments.iter().map(|x| x.object_id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"]);
    assert_eq!(w.covered_to_ns, 30 * SEC);
}

#[tokio::test]
async fn truncated_listing_stays_an_error() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Paging-NextKey", "same")
                .set_body_json(json!([seg("a", 0, 1)])),
        )
        .mount(&s)
        .await;
    let c = builder(&s).max_pages(1).build().unwrap();
    let e = c
        .resolve_window(&tams_ref(&s.uri(), "[0:0_30:0)"), &window(0, 30))
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::Truncated { .. }), "{e:?}");
}

#[tokio::test]
async fn gone_cases_404_flow_and_removed_object() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}")))
        .respond_with(ResponseTemplate::new(404))
        .mount(&s)
        .await;
    let c = builder(&s).build().unwrap();
    let r = tams_ref(&s.uri(), "[0:0_30:0)");
    let e = c.resolve_window(&r, &window(0, 30)).await.unwrap_err();
    assert!(e.is_gone() && !e.is_unknown(), "{e:?}");

    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_window(
        &s,
        vec![json!({"object_id": "dead", "timerange": "[0:0_10:0)", "get_urls": []})],
    )
    .await;
    let c = builder(&s).build().unwrap();
    let e = c
        .resolve_window(&tams_ref(&s.uri(), "[0:0_30:0)"), &window(0, 30))
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::Gone { .. }), "{e:?}");
}

#[tokio::test]
async fn unknown_state_is_not_gone() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .respond_with(ResponseTemplate::new(503))
        .mount(&s)
        .await;
    let c = builder(&s).build().unwrap();
    let e = c
        .resolve_window(&tams_ref(&s.uri(), "[0:0_30:0)"), &window(0, 30))
        .await
        .unwrap_err();
    assert!(e.is_unknown() && !e.is_gone(), "{e:?}");
}

#[tokio::test]
async fn rejects_bad_input_without_gateway_traffic() {
    let s = MockServer::start().await;
    let c = builder(&s).build().unwrap();
    let r = tams_ref("https://other.example", "[0:0_30:0)");
    assert!(matches!(
        c.resolve_window(&r, &window(0, 30)).await,
        Err(TamsError::Invalid(_))
    ));
    let r = tams_ref(&s.uri(), "[0:0_30:0)");
    assert!(matches!(
        c.resolve_window(&r, &window(30, 30)).await,
        Err(TamsError::Invalid(_))
    ));
    let mut r = tams_ref(&s.uri(), "[0:0_30:0)");
    r.audio_flows = vec![Uuid::max()];
    assert!(matches!(
        c.resolve_window(&r, &window(0, 30)).await,
        Err(TamsError::FormatUnknown(m)) if m.contains("unsupported")
    ));
    assert!(s.received_requests().await.unwrap().is_empty());
}

// ------------------------------------------------------------------ long-poll

fn after(from: i64, to: i64, after_s: i64, wait_ms: u64) -> WindowRequest {
    WindowRequest {
        after_ns: Some(after_s * SEC),
        wait_ms,
        ..window(from, to)
    }
}

#[tokio::test]
async fn long_poll_is_held_by_the_store_and_returns_only_newer() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_head(&s, vec![seg("n", 104, 106)]).await;
    // A cooperating store: holds the request, then answers with the newer segment.
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .and(query_param("newer_than", "104:0"))
        .and(query_param("wait_ms", "2000"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(150))
                .set_body_json(json!([seg("old", 102, 104), seg("n", 104, 106)])),
        )
        .expect(1)
        .mount(&s)
        .await;
    let c = builder(&s).build().unwrap();
    let t = Instant::now();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[100:0_"), &after(100, 120, 104, 2000))
        .await
        .unwrap();
    assert!(t.elapsed() >= Duration::from_millis(150));
    assert!(
        t.elapsed() < Duration::from_millis(1500),
        "must not re-poll"
    );
    let ids: Vec<_> = w.segments.iter().map(|x| x.object_id.as_str()).collect();
    assert_eq!(ids, ["n"], "only segments ending after after_ns");
    assert_eq!(w.covered_to_ns, 106 * SEC);
    assert_eq!(w.head_ns, Some(106 * SEC));
}

/// A store that ignores `newer_than`/`wait_ms`: answers at once; the new segment shows up
/// on the Nth listing.
struct GrowsAfter {
    calls: Arc<AtomicUsize>,
    appear_on: usize,
}
impl Respond for GrowsAfter {
    fn respond(&self, _r: &Request) -> ResponseTemplate {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let mut v = vec![seg("old", 100, 104)];
        if n >= self.appear_on {
            v.push(seg("new", 104, 106));
        }
        ResponseTemplate::new(200).set_body_json(Value::Array(v))
    }
}

#[tokio::test]
async fn polling_fallback_when_store_ignores_long_poll() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_head(&s, vec![seg("new", 104, 106)]).await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .and(query_param_is_missing("reverse_order"))
        .respond_with(GrowsAfter {
            calls: calls.clone(),
            appear_on: 3,
        })
        .mount(&s)
        .await;
    let c = builder(&s).build().unwrap();
    let t = Instant::now();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[100:0_"), &after(100, 120, 104, 5000))
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(
        t.elapsed() >= Duration::from_millis(40),
        "polled with live_poll sleeps"
    );
    assert!(t.elapsed() < Duration::from_secs(2));
    let ids: Vec<_> = w.segments.iter().map(|x| x.object_id.as_str()).collect();
    assert_eq!(ids, ["new"]);
}

#[tokio::test]
async fn starvation_returns_empty_after_wait_with_head() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(Some("[0:0_"))).await;
    mount_head(&s, vec![seg("old", 100, 104)]).await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .and(query_param_is_missing("reverse_order"))
        .respond_with(GrowsAfter {
            calls: calls.clone(),
            appear_on: usize::MAX,
        })
        .mount(&s)
        .await;
    let c = builder(&s).build().unwrap();
    let t = Instant::now();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[100:0_"), &after(100, 120, 104, 120))
        .await
        .unwrap();
    assert!(t.elapsed() >= Duration::from_millis(120));
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(calls.load(Ordering::SeqCst) >= 2);
    assert!(w.segments.is_empty());
    assert_eq!(w.covered_to_ns, 104 * SEC, "covered stays at after_ns");
    assert_eq!(w.head_ns, Some(104 * SEC));
    assert!(!w.ended);
}

#[tokio::test]
async fn zero_wait_does_not_poll() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_head(&s, vec![seg("old", 100, 104)]).await;
    mount_window(&s, vec![seg("old", 100, 104)]).await;
    let c = builder(&s).build().unwrap();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[100:0_"), &after(100, 120, 104, 0))
        .await
        .unwrap();
    assert!(w.segments.is_empty());
    let n = s
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.query().unwrap_or("").contains("newer_than"))
        .count();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn ended_flow_does_not_wait() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(Some("[0:0_104:0)"))).await;
    mount_head(&s, vec![seg("old", 100, 104)]).await;
    mount_window(&s, vec![seg("old", 100, 104)]).await;
    let c = builder(&s).build().unwrap();
    let t = Instant::now();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[100:0_"), &after(100, 120, 104, 5000))
        .await
        .unwrap();
    assert!(t.elapsed() < Duration::from_secs(1));
    assert!(w.ended && w.segments.is_empty());
}

#[tokio::test]
async fn gap_after_after_ns_is_reported() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_head(&s, vec![seg("n", 110, 112)]).await;
    mount_window(&s, vec![seg("old", 100, 104), seg("n", 110, 112)]).await;
    let c = builder(&s).build().unwrap();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "[100:0_"), &after(100, 120, 104, 100))
        .await
        .unwrap();
    assert_eq!(w.segments.len(), 1);
    assert_eq!(w.covered_to_ns, 104 * SEC, "gap 104..110 not covered");
}

#[tokio::test]
async fn token_refresh_during_long_poll() {
    let gw = MockServer::start().await;
    let tok = MockServer::start().await;
    for (name, n) in [("SAT-OLD", 1u64), ("SAT-NEW", 100)] {
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"token": name, "expiry": 4_000_000_000u64})),
            )
            .up_to_n_times(n)
            .mount(&tok)
            .await;
    }
    mount_flow(&gw, video_flow(None)).await;
    mount_head(&gw, vec![seg("n", 104, 106)]).await;
    // The SAT expires while the poll is outstanding: the gateway answers 401 to the old one.
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .and(header("authorization", "Bearer SAT-OLD"))
        .and(query_param("newer_than", "104:0"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&gw)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .and(header("authorization", "Bearer SAT-NEW"))
        .and(query_param("newer_than", "104:0"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(50))
                .set_body_json(json!([seg("n", 104, 106)])),
        )
        .mount(&gw)
        .await;
    let c = builder(&gw)
        .osc("PAT")
        .osc_service_id("eyevinn-tams-gateway")
        .osc_token_url(format!("{}/servicetoken", tok.uri()))
        .osc_retry(3, Duration::from_millis(1))
        .allow_gateway(gw.uri())
        .build()
        .unwrap();
    let w = c
        .resolve_window(&tams_ref(&gw.uri(), "[100:0_"), &after(100, 120, 104, 2000))
        .await
        .unwrap();
    assert_eq!(w.segments.len(), 1);
}

// ------------------------------------------------------------------ live start / preflight

#[tokio::test]
async fn live_start_is_head_minus_delay() {
    let s = MockServer::start().await;
    mount_head(&s, vec![seg("n", 100, 104)]).await;
    let c = builder(&s).build().unwrap();
    let f: Uuid = FLOW.parse().unwrap();
    assert_eq!(
        c.live_start_ns(f, Duration::from_secs(6)).await.unwrap(),
        Some(98 * SEC)
    );
    assert_eq!(
        c.live_start_ns(f, Duration::from_secs(600)).await.unwrap(),
        Some(0)
    );
    let s = MockServer::start().await;
    mount_head(&s, vec![]).await;
    let c = builder(&s).build().unwrap();
    assert_eq!(
        c.live_start_ns(f, Duration::from_secs(6)).await.unwrap(),
        None
    );
}

fn program() -> FlowFormat {
    FlowFormat {
        width: Some(1280),
        height: Some(720),
        frame_rate: Some((25, 1)),
        audio_channels: Some(2),
        audio_sample_rate: Some(48000),
        ..Default::default()
    }
}

#[tokio::test]
async fn preflight_bounded_cases() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_window(&s, vec![seg("a", 0, 10), seg("b", 10, 20)]).await;
    let c = builder(&s).build().unwrap();
    let p = c
        .preflight(&tams_ref(&s.uri(), "[0:0_20:0)"), &program())
        .await
        .unwrap();
    assert!(p.covers_timerange && p.format_ok);
    assert_eq!(p.segments_found, 2);
    // Range longer than the media: segments found but not covered.
    let p = c
        .preflight(&tams_ref(&s.uri(), "[0:0_30:0)"), &program())
        .await
        .unwrap();
    assert!(!p.covers_timerange);
    assert_eq!(p.segments_found, 2);
    // Format mismatch.
    let mut other = program();
    other.width = Some(1920);
    other.height = Some(1080);
    let p = c
        .preflight(&tams_ref(&s.uri(), "[0:0_20:0)"), &other)
        .await
        .unwrap();
    assert!(p.covers_timerange && !p.format_ok);
}

#[tokio::test]
async fn preflight_gone_vs_unknown_vs_unsupported() {
    // 404 flow.
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&s)
        .await;
    let c = builder(&s).build().unwrap();
    let r = tams_ref(&s.uri(), "[0:0_20:0)");
    assert!(c.preflight(&r, &program()).await.unwrap_err().is_gone());

    // Flow exists, no segments in a bounded range: Gone.
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_window(&s, vec![]).await;
    let c = builder(&s).build().unwrap();
    let e = c
        .preflight(&tams_ref(&s.uri(), "[0:0_20:0)"), &program())
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::Gone { .. }), "{e:?}");

    // 5xx / auth: unknown, never gone.
    for code in [500u16, 401] {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(code))
            .mount(&s)
            .await;
        let c = builder(&s).build().unwrap();
        let e = c
            .preflight(&tams_ref(&s.uri(), "[0:0_20:0)"), &program())
            .await
            .unwrap_err();
        assert!(e.is_unknown() && !e.is_gone(), "{code}: {e:?}");
    }

    // Network failure (nothing listening).
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let c2 = TamsClient::builder(dead.clone())
        .retries(0, Duration::ZERO)
        .timeout(Duration::from_millis(500))
        .build()
        .unwrap();
    let e = c2
        .preflight(&tams_ref(&dead, "[0:0_20:0)"), &program())
        .await
        .unwrap_err();
    assert!(matches!(
        e,
        TamsError::Unavailable {
            kind: UnavailableKind::Network,
            ..
        }
    ));

    // audio_flows: unsupported.
    let s = MockServer::start().await;
    let c = builder(&s).build().unwrap();
    let mut r = tams_ref(&s.uri(), "[0:0_20:0)");
    r.audio_flows = vec![Uuid::max()];
    assert!(matches!(
        c.preflight(&r, &program()).await,
        Err(TamsError::FormatUnknown(m)) if m.contains("unsupported")
    ));
}

#[tokio::test]
async fn preflight_live_needs_a_head() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_head(&s, vec![seg("n", 100, 104)]).await;
    let c = builder(&s).build().unwrap();
    // Open end, and live_edge with an arbitrary range: both are live.
    let p = c
        .preflight(&tams_ref(&s.uri(), "[100:0_"), &program())
        .await
        .unwrap();
    assert_eq!(
        (p.covers_timerange, p.format_ok, p.segments_found),
        (true, true, 1)
    );
    let mut r = tams_ref(&s.uri(), "_");
    r.live_edge = true;
    assert!(c.preflight(&r, &program()).await.unwrap().covers_timerange);

    // Live flow with no segments yet: not an error, not covered.
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_head(&s, vec![]).await;
    let c = builder(&s).build().unwrap();
    let p = c
        .preflight(&tams_ref(&s.uri(), "[100:0_"), &program())
        .await
        .unwrap();
    assert_eq!((p.covers_timerange, p.segments_found), (false, 0));
}

#[tokio::test]
async fn errors_and_logs_never_contain_presigned_query_or_token() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(None)).await;
    mount_window(
        &s,
        vec![json!({"object_id": "x", "timerange": "[0:0_1:0)", "get_urls": []})],
    )
    .await;
    let c = builder(&s).static_token("TOPSECRET").build().unwrap();
    let e = c
        .resolve_window(&tams_ref(&s.uri(), "[0:0_30:0)"), &window(0, 30))
        .await
        .unwrap_err();
    let msg = format!("{e} {e:?}");
    assert!(
        !msg.contains("TOPSECRET") && !msg.contains("X-Amz"),
        "{msg}"
    );
}

#[tokio::test]
async fn head_probe_returns_head_without_segments() {
    let s = MockServer::start().await;
    mount_flow(&s, video_flow(Some("[0:0_"))).await;
    mount_head(&s, vec![seg("n", 100, 104)]).await;
    let c = builder(&s).build().unwrap();
    let w = c
        .resolve_window(&tams_ref(&s.uri(), "_"), &window(0, 0))
        .await
        .unwrap();
    assert!(w.segments.is_empty());
    assert_eq!(w.head_ns, Some(104 * SEC));
    assert!(!w.ended);
}
