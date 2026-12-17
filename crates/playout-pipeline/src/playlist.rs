//! `PlaylistSource`: plays a sequence of playlist items, resolved lazily.
//!
//! Items are resolved through an async [`ClipResolver`] that the server implements with
//! `tams-client` (this crate does not depend on it). Resolution is never done on the
//! engine thread and never earlier than needed: the engine asks for the next item
//! `resolve_ahead` (default 10 s, reported through [`ClipSource::preload_lead`]) before the
//! current one ends, and the returned opener resolves, fetches and pre-rolls it on a worker
//! thread, so that the hand-over is gapless on the program PTS grid (the engine starts the
//! next clip on the very next slot after the current one has delivered its last frame).
//! Resolving late rather than at playlist start also keeps presigned URLs fresh.
//!
//! A resolve failure (or timeout) skips the item: the program carries
//! `skip_fallback` worth of black and silence instead, an `ItemSkipped` event and the
//! `items_skipped` counter are recorded, and the playlist moves on.

use crate::clip::ClipError;
use crate::engine::{ClipOpen, ClipSource, NextClip};
use crate::http::UrlRefresh;
use crate::segment::{item_label, open_clip_with, SegmentConfig};
use playout_core::{Playlist, PlaylistItem, ResolvedClip};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("not found: {0}")]
    NotFound(String),
    /// Existed once, content has been removed.
    #[error("gone: {0}")]
    Gone(String),
    #[error("store unavailable: {0}")]
    Unavailable(String),
    #[error("timed out after {0:?}")]
    Timeout(Duration),
    #[error("{0}")]
    Other(String),
}

/// Turns a playlist item into concrete media. Implemented by the server on top of
/// `tams-client`. Callable concurrently; must not block the thread.
pub trait ClipResolver: Send + Sync + 'static {
    fn resolve(
        &self,
        item: &PlaylistItem,
    ) -> impl Future<Output = Result<ResolvedClip, ResolveError>> + Send;
}

#[derive(Debug, Clone)]
pub struct PlaylistConfig {
    /// Start resolving/pre-rolling the next item this long before the current ends.
    pub resolve_ahead: Duration,
    /// Give up resolving an item after this long.
    pub resolve_timeout: Duration,
    /// Black/silence on air in place of an item that could not be resolved.
    pub skip_fallback: Duration,
    /// Restart from the first item after the last one.
    pub loop_playlist: bool,
    pub segment: SegmentConfig,
}

impl Default for PlaylistConfig {
    fn default() -> Self {
        Self {
            resolve_ahead: Duration::from_secs(10),
            resolve_timeout: Duration::from_secs(30),
            skip_fallback: Duration::from_secs(2),
            loop_playlist: false,
            segment: SegmentConfig::default(),
        }
    }
}

pub struct PlaylistSource<R: ClipResolver> {
    resolver: Arc<R>,
    items: Vec<PlaylistItem>,
    handle: tokio::runtime::Handle,
    cfg: PlaylistConfig,
    next: usize,
}

impl<R: ClipResolver> PlaylistSource<R> {
    /// `handle` is a tokio runtime that drives the resolver futures (the server's runtime).
    pub fn new(
        resolver: Arc<R>,
        items: Vec<PlaylistItem>,
        handle: tokio::runtime::Handle,
        mut cfg: PlaylistConfig,
    ) -> Self {
        // A looping playlist where everything fails must not busy-loop on the resolver.
        if cfg.loop_playlist {
            cfg.skip_fallback = cfg.skip_fallback.max(Duration::from_millis(100));
        }
        Self {
            resolver,
            items,
            handle,
            cfg,
            next: 0,
        }
    }

    pub fn from_playlist(
        resolver: Arc<R>,
        playlist: &Playlist,
        handle: tokio::runtime::Handle,
        mut cfg: PlaylistConfig,
    ) -> Self {
        cfg.loop_playlist = playlist.loop_playlist;
        Self::new(resolver, playlist.items.clone(), handle, cfg)
    }
}

impl<R: ClipResolver> ClipSource for PlaylistSource<R> {
    fn next_clip(&mut self) -> Option<NextClip> {
        if self.items.is_empty() {
            return None;
        }
        if self.next >= self.items.len() {
            if !self.cfg.loop_playlist {
                return None;
            }
            self.next = 0;
        }
        let index = self.next;
        self.next += 1;
        let item = self.items[index].clone();
        let resolver = self.resolver.clone();
        let handle = self.handle.clone();
        let cfg = self.cfg.clone();
        let item_id = item.id.clone();
        Some(NextClip::Open(ClipOpen {
            label: item_label(&item.id),
            item_id: Some(item.id.clone()),
            index: Some(index),
            open: Box::new(move |ctx| {
                let skip = |msg: String| ClipError::Resolve {
                    item_id: item_id.clone(),
                    msg,
                    fallback: cfg.skip_fallback,
                };
                tracing::info!(item = %item_id, index, "resolving playlist item");
                let resolved = handle.block_on(async {
                    match tokio::time::timeout(cfg.resolve_timeout, resolver.resolve(&item)).await {
                        Ok(r) => r,
                        Err(_) => Err(ResolveError::Timeout(cfg.resolve_timeout)),
                    }
                });
                let mut clip = resolved.map_err(|e| skip(e.to_string()))?;
                clip.item_id = item_id.clone();
                // Presigned URLs may expire (or have been handed out already expired):
                // re-resolve the item, at most once per 2 s however many segments ask.
                let fresh: Arc<std::sync::Mutex<Option<(Instant, ResolvedClip)>>> =
                    Default::default();
                let refresh: UrlRefresh = {
                    let (resolver, handle, item) = (resolver.clone(), handle.clone(), item.clone());
                    let timeout = cfg.resolve_timeout;
                    Arc::new(move |seg| {
                        let mut g = fresh.lock().unwrap();
                        if g.as_ref()
                            .is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(2))
                        {
                            let r = handle.block_on(async {
                                tokio::time::timeout(timeout, resolver.resolve(&item)).await
                            });
                            match r {
                                Ok(Ok(c)) => *g = Some((Instant::now(), c)),
                                _ => return None,
                            }
                        }
                        g.as_ref().and_then(|(_, c)| {
                            c.segments
                                .iter()
                                .find(|s| s.object_id == seg.object_id)
                                .map(|s| s.urls.clone())
                        })
                    })
                };
                open_clip_with(&clip, ctx, &cfg.segment, Some(refresh))
            }),
        }))
    }

    fn preload_lead(&self) -> Option<Duration> {
        Some(self.cfg.resolve_ahead)
    }
}
