//! Thin axum handlers. **Phase 0 skeleton:** every control route answers `501 not_implemented`
//! (problem+json) until implemented in M3a. Handlers must stay thin: parse and validate the HTTP
//! shape (JSON, `If-Match`), call [`PlayoutControl`](super::PlayoutControl), map errors with
//! `ApiError::from`.
//!
//! Intended behaviour per route (contract C4, `docs/milestones/M3.md`):
//! * `GET /playlist`: 200, body = playlist JSON, `ETag: "<revision>"`.
//! * `PUT /playlist`: body = playlist; `If-Match` required (428); 200 `EditApplied` + new `ETag`.
//! * `PATCH /playlist`: body = one `EditOp` (`{"op":"replace_item",..,"take":false}`); `If-Match` required.
//! * `POST /take`: body `{item_id, if_match?}` or `If-Match` header; 202 `{expected_at_ns}`.
//! * `POST /cut`: `If-Match` required; 202.
//! * `GET /status`: 200 `ControlView`. `GET /events?since=N`: 200 array of `StatusEvent`.

use super::error::ApiError;
use super::state::AppState;
use axum::extract::State;
use axum::response::IntoResponse;
use std::sync::Arc;

macro_rules! stub {
    ($($name:ident),* $(,)?) => {
        $(
            pub async fn $name<C: super::PlayoutControl>(
                State(_state): State<Arc<AppState<C>>>,
            ) -> impl IntoResponse {
                ApiError::not_implemented()
            }
        )*
    };
}

stub!(
    get_playlist,
    put_playlist,
    patch_playlist,
    post_take,
    post_cut,
    get_status,
    get_events,
);
