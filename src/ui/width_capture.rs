// Modified by kdnk for wm on 2026-12-05. Original attribution is preserved in LICENSE.
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use cgs::compositor::preview::{
    CaptureMode, CaptureResolution, PreviewCaptureSession, PreviewSource, SourceStatus,
};
use objc2::MainThreadMarker;

use super::width_transition::WidthOverlay;
use crate::actor::scrolling_preview::{WidthRequest, WidthRequests};
use crate::actor::window_borders;
use crate::sys::screen::SpaceId;

pub(super) struct WidthPreviews {
    overlays: BTreeMap<SpaceId, WidthOverlay>,
    preparing: BTreeMap<SpaceId, Preparation>,
    borders: window_borders::WidthBorders,
}

struct Preparation {
    first: WidthRequest,
    first_leg: Option<Duration>,
    samples: BTreeMap<(u32, i32), Instant>,
}

impl WidthPreviews {
    pub(super) fn new(borders: window_borders::WidthBorders) -> Self {
        Self {
            overlays: BTreeMap::new(),
            preparing: BTreeMap::new(),
            borders,
        }
    }

    pub(super) fn clear(&mut self) {
        for space in self.overlays.keys() {
            self.borders.set_cover(*space, &[]);
        }
        self.overlays.clear();
        self.preparing.clear();
    }

    pub(super) fn retain(&mut self, requests: &WidthRequests) {
        self.preparing
            .retain(|space, _| requests.get(space).is_some_and(|r| !r.ticket.ready_to_place()));
        self.overlays.retain(|space, _| {
            let keep = requests.get(space).is_some_and(|r| !r.ticket.is_finished());
            if !keep {
                self.borders.set_cover(*space, &[]);
            }
            keep
        });
    }

    pub(super) fn configure(
        &mut self,
        requests: &WidthRequests,
        sources: &mut Vec<PreviewSource>,
        captures: &mut PreviewCaptureSession,
    ) {
        for (space, request) in requests {
            if request.ticket.is_finished() {
                continue;
            }
            let placed = request.ticket.is_placed();
            let mut preparation = (!self.overlays.contains_key(space)).then(|| {
                let preparation = self.preparing.entry(*space).or_insert_with(|| Preparation {
                    first: request.clone(),
                    first_leg: None,
                    samples: BTreeMap::new(),
                });
                if request.started > preparation.first.started {
                    preparation
                        .first_leg
                        .get_or_insert(request.started - preparation.first.started);
                }
                preparation
            });
            for tile in &request.plan.tiles {
                let endpoint =
                    placed && self.overlays.get(space).is_some_and(|o| o.needs_endpoint(tile.wsid));
                if !endpoint && self.overlays.contains_key(space) {
                    continue;
                }
                let id = tile.wsid.as_u32();
                let pid = tile.wid.pid;
                if let Some(preparation) = preparation.as_deref_mut() {
                    preparation.samples.entry((id, pid)).or_insert_with(|| {
                        captures.refresh_snapshot(id, pid);
                        request.started
                    });
                }
                let size = if endpoint {
                    tile.native_to.size
                } else {
                    tile.from.size
                };
                let scale = if endpoint { request.plan.scale } else { 1. };
                let source = PreviewSource {
                    window_id: id,
                    process_id: pid,
                    mode: if endpoint {
                        CaptureMode::Live
                    } else {
                        CaptureMode::Snapshot
                    },
                    resolution: CaptureResolution::Exact {
                        width: (size.width * scale).round().max(1.) as usize,
                        height: (size.height * scale).round().max(1.) as usize,
                    },
                    priority: 2,
                    frame_interval: Duration::from_secs_f64(1. / 60.),
                };
                if let Some(existing) = sources.iter_mut().find(|s| s.window_id == id) {
                    *existing = source;
                } else {
                    sources.push(source);
                }
            }
        }
    }

    pub(super) fn present(
        &mut self,
        widths: &WidthRequests,
        captures: &PreviewCaptureSession,
        mtm: MainThreadMarker,
    ) {
        for (&space, request) in widths {
            if !request.ticket.ready_to_place() {
                self.cover(space, request, captures, mtm);
            } else if request.ticket.is_placed()
                && let Some(overlay) = self.overlays.get_mut(&space)
            {
                overlay.advance(&self.borders.styles);
                for tile in request.plan.visible_tiles() {
                    if overlay.needs_endpoint(tile.wsid)
                        && let Some(frame) = captures.captured_frame(tile.wsid.as_u32())
                        && frame.received_at() >= request.started
                    {
                        overlay.update_endpoint(tile.wsid, &frame);
                    }
                }
                if overlay.finished() {
                    self.overlays.remove(&space);
                    self.borders.set_cover(space, &[]);
                    request.ticket.finish();
                }
            }
        }
    }

    fn cover(
        &mut self,
        space: SpaceId,
        request: &WidthRequest,
        captures: &PreviewCaptureSession,
        mtm: MainThreadMarker,
    ) {
        let plan = &request.plan;
        let cover_borders = || {
            let ids: Vec<_> = plan.tiles.iter().map(|tile| tile.wsid).collect();
            self.borders.set_cover(space, &ids);
        };
        let covered = if let Some(overlay) = self.overlays.get_mut(&space) {
            cover_borders();
            overlay.retarget(plan, &self.borders.styles)
        } else {
            let Some(preparation) = self.preparing.get(&space) else {
                return;
            };
            let mut samples = Vec::new();
            for tile in &plan.tiles {
                let id = tile.wsid.as_u32();
                let Some(frame) = captures.captured_frame(id).filter(|f| {
                    f.process_id() == tile.wid.pid
                        && preparation
                            .samples
                            .get(&(id, tile.wid.pid))
                            .is_some_and(|since| f.received_at() >= *since)
                }) else {
                    if matches!(
                        captures.source_status(id),
                        Some(SourceStatus::Failed(_) | SourceStatus::Blank | SourceStatus::Stopped)
                    ) {
                        request.ticket.finish();
                    }
                    return;
                };
                samples.push((tile.wsid, frame));
            }
            if request.ticket.is_finished() {
                return;
            }
            let first = preparation.first_leg.map(|d| (&*preparation.first.plan, d));
            cover_borders();
            if let Some(overlay) =
                WidthOverlay::new(plan, first, &samples, mtm, &self.borders.styles)
            {
                self.overlays.insert(space, overlay);
                true
            } else {
                false
            }
        };
        tracing::debug!(
            covered,
            display = plan.display,
            elapsed_ms = request.started.elapsed().as_millis(),
            "Width transition preparation complete"
        );
        if covered {
            request.ticket.covered();
        } else {
            self.borders.set_cover(space, &[]);
            request.ticket.finish();
        }
    }

    pub(super) fn has_placed(&self, requests: &WidthRequests) -> bool {
        self.overlays
            .keys()
            .any(|space| requests.get(space).is_some_and(|r| r.ticket.is_placed()))
    }
}

impl Drop for WidthPreviews {
    fn drop(&mut self) { self.clear(); }
}
