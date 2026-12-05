// Modified by kdnk for wm on 2026-12-05. Original attribution is preserved in LICENSE.
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use cgs::compositor::preview::{
    CaptureMode, CaptureResolution, PreviewCaptureSession, PreviewSource, SourceStatus,
};
use objc2::MainThreadMarker;
use objc2_core_foundation::CGSize;

use super::width_transition::WidthOverlay;
use crate::actor::scrolling_preview::{WidthRequest, WidthRequests};
use crate::actor::window_borders;
use crate::sys::screen::SpaceId;

pub(super) struct WidthPreviews {
    overlays: BTreeMap<SpaceId, WidthOverlay>,
    sessions: BTreeMap<SpaceId, WidthSession>,
    borders: window_borders::WidthBorders,
}

struct WidthSession {
    first: WidthRequest,
    first_leg: Option<Duration>,
    samples: BTreeMap<(u32, i32), CaptureWindow>,
}

struct CaptureWindow {
    since: Instant,
    widest: Option<CGSize>,
}

impl CaptureWindow {
    fn resize(&mut self, from: CGSize, to: CGSize) {
        if from.width == to.width {
            return;
        }
        let size = if from.width > to.width { from } else { to };
        if self.widest.is_none_or(|old| old.width < size.width) {
            self.widest = Some(size);
        }
    }
}

impl WidthPreviews {
    pub(super) fn new(borders: window_borders::WidthBorders) -> Self {
        Self {
            overlays: BTreeMap::new(),
            sessions: BTreeMap::new(),
            borders,
        }
    }

    pub(super) fn clear(&mut self) {
        for space in self.overlays.keys() {
            self.borders.set_cover(*space, &[]);
        }
        self.overlays.clear();
        self.sessions.clear();
    }

    pub(super) fn retain(&mut self, requests: &WidthRequests) {
        self.sessions
            .retain(|space, _| requests.get(space).is_some_and(|r| !r.ticket.is_finished()));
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
            let mounted = self.overlays.contains_key(space);
            let session = self.sessions.entry(*space).or_insert_with(|| WidthSession {
                first: request.clone(),
                first_leg: None,
                samples: BTreeMap::new(),
            });
            if !mounted && request.started > session.first.started {
                session.first_leg.get_or_insert(request.started - session.first.started);
            }
            for tile in &request.plan.tiles {
                let id = tile.wsid.as_u32();
                let pid = tile.wid.pid;
                let window = session.samples.entry((id, pid)).or_insert_with(|| {
                    captures.refresh_snapshot(id, pid);
                    CaptureWindow {
                        since: request.started,
                        widest: None,
                    }
                });
                window.resize(tile.from.size, tile.native_to.size);
                let (size, mode) = if mounted {
                    let Some(size) = window.widest else { continue };
                    (size, CaptureMode::Live)
                } else {
                    (tile.from.size, CaptureMode::Snapshot)
                };
                let source = PreviewSource {
                    window_id: id,
                    process_id: pid,
                    mode,
                    resolution: CaptureResolution::Exact {
                        width: size.width.round().max(1.) as usize,
                        height: size.height.round().max(1.) as usize,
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
            }
            let Some(overlay) = self.overlays.get_mut(&space) else {
                continue;
            };
            let Some(session) = self.sessions.get(&space) else {
                continue;
            };
            for tile in &request.plan.tiles {
                let id = tile.wsid.as_u32();
                let Some(window) = session.samples.get(&(id, tile.wid.pid)) else {
                    continue;
                };
                let Some(size) = window.widest else { continue };
                if let Some(frame) = captures.captured_frame(id)
                    && frame.process_id() == tile.wid.pid
                    && frame.received_at() >= window.since
                {
                    overlay.update_widest(tile.wsid, &frame, size);
                    if overlay.needs_endpoint(tile.wsid) && frame.received_at() >= request.started {
                        overlay.update_endpoint(tile.wsid, &frame);
                    }
                }
            }
            if request.ticket.is_sampling() && overlay.staging_plan().is_none() {
                request.ticket.stage_complete();
            }
            if request.ticket.is_placed() {
                if overlay.staging_plan().is_some() {
                    overlay.retarget(&request.plan, &self.borders.styles);
                }
                overlay.advance(&self.borders.styles);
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
            let Some(preparation) = self.sessions.get(&space) else {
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
                            .is_some_and(|w| f.received_at() >= w.since)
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
            if let Some(stage) = self.overlays.get(&space).and_then(|o| o.staging_plan()) {
                request.ticket.request_stage(stage);
            } else {
                request.ticket.covered();
            }
        } else {
            self.borders.set_cover(space, &[]);
            request.ticket.finish();
        }
    }

    pub(super) fn has_placed(&self, requests: &WidthRequests) -> bool {
        self.overlays.keys().any(|space| {
            requests
                .get(space)
                .is_some_and(|r| r.ticket.is_placed() || r.ticket.is_sampling())
        })
    }
}

impl Drop for WidthPreviews {
    fn drop(&mut self) { self.clear(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapid_width_replacements_keep_requesting_the_widest_image() {
        let half = CGSize::new(960., 1048.);
        let full = CGSize::new(1920., 1048.);
        let mut window = CaptureWindow {
            since: Instant::now(),
            widest: None,
        };
        for (from, to) in [(half, full), (half, half), (full, half), (half, full)] {
            window.resize(from, to);
            assert_eq!(window.widest, Some(full));
        }
    }
}
