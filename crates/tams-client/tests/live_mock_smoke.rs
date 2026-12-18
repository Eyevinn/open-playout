//! Smoke test against the Python mock TAMS live flows (tests/mock_tams). Skipped unless
//! `MOCK_TAMS_URL` and `MOCK_TAMS_LIVE_FLOW` (and optionally `MOCK_TAMS_LIVE_FLOW_NOLP`, a flow
//! with `longpoll: false`) are set.

use playout_core::{TamsRef, WindowRequest};
use std::time::{Duration, Instant};
use tams_client::TamsClient;

const SEC: i64 = 1_000_000_000;

#[tokio::test]
async fn live_head_window_and_longpoll_against_mock() {
    let (Ok(url), Ok(flow)) = (
        std::env::var("MOCK_TAMS_URL"),
        std::env::var("MOCK_TAMS_LIVE_FLOW"),
    ) else {
        eprintln!("skipped: MOCK_TAMS_URL / MOCK_TAMS_LIVE_FLOW not set");
        return;
    };
    let nolp = std::env::var("MOCK_TAMS_LIVE_FLOW_NOLP").ok();
    let c = TamsClient::builder(url.clone())
        .live_poll(Duration::from_millis(200))
        .build()
        .unwrap();
    let flow_id = flow.parse().unwrap();
    let head = c
        .head_ns(flow_id)
        .await
        .unwrap()
        .expect("live flow has a head");
    assert!(head >= 1004 * SEC);
    let start = c
        .live_start_ns(flow_id, Duration::from_secs(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(start, head - 2 * SEC);

    let r = TamsRef {
        store: url.clone(),
        flow_id,
        timerange: format!("[{}:0_", start / SEC),
        ..Default::default()
    };
    let req = WindowRequest {
        item_id: "live".into(),
        from_ns: start,
        to_ns: start + 20 * SEC,
        after_ns: None,
        wait_ms: 0,
    };
    let w = c.resolve_window(&r, &req).await.unwrap();
    assert!(!w.segments.is_empty() && !w.ended);
    assert_eq!(w.covered_to_ns, w.segments.last().unwrap().end_ns);
    assert!(w.head_ns.unwrap() >= head);
    assert!(w.segments.iter().all(|s| s.ts_offset_ns == 0));

    // Long-poll for the next segment: arrives within ~1 segment duration.
    for flow_id in std::iter::once(flow_id).chain(nolp.and_then(|f| f.parse().ok())) {
        let mut r = r.clone();
        r.flow_id = flow_id;
        let after = c.head_ns(flow_id).await.unwrap().unwrap();
        let req = WindowRequest {
            from_ns: start,
            after_ns: Some(after),
            wait_ms: 5000,
            ..req.clone()
        };
        let t = Instant::now();
        let w = c.resolve_window(&r, &req).await.unwrap();
        assert!(!w.segments.is_empty(), "no segment within 5 s");
        assert!(w.segments.iter().all(|s| s.end_ns > after));
        assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    }
}
