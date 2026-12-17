//! TAMS (Time-addressable Media Store) API client.
//!
//! TODO(tams-client agent): implement against the TAMS OpenAPI spec
//! (https://github.com/awslabs/time-addressable-media-store and BBC TAMS):
//!   GET /flows/{id}, GET /flows/{id}/segments?timerange=..., get_urls[] on segments.
//! Segment objects are presigned URLs; honour pagination (Link header) and URL expiry.

use uuid::Uuid;

/// A resolved, downloadable media segment in presentation order.
#[derive(Debug, Clone)]
pub struct Segment {
    pub flow_id: Uuid,
    pub object_id: String,
    /// TAMS timerange of this segment, e.g. "[0:0_2:0)".
    pub timerange: String,
    pub url: String,
}
