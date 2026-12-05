// Modified by kdnk for wm on 2026-12-05. Original attribution is preserved in LICENSE.
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use objc2_core_foundation::CGRect;
use objc2_core_graphics::CGRectUnion;
use tokio::sync::{Notify, watch};

use crate::actor::app::WindowId;
use crate::actor::reactor;
use crate::common::collections::BTreeMap;
use crate::sys::geometry::CGRectExt;
use crate::sys::screen::SpaceId;
use crate::sys::window_server::WindowServerId;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Backing {
    pub frame: CGRect,
    pub crop: CGRect,
}

impl Backing {
    pub fn whole(frame: CGRect) -> Self { Self { frame, crop: frame } }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Slice {
    pub wid: WindowId,
    pub wsid: WindowServerId,
    pub screen: CGRect,
    pub frame: CGRect,
    pub backing: Option<Backing>,
    pub clip: Option<CGRect>,
    pub scale: f64,
    pub in_motion: bool,
}

pub(crate) type Scene = BTreeMap<SpaceId, Vec<Slice>>;

#[derive(Clone, Debug)]
pub(crate) struct WidthTile {
    pub wid: WindowId,
    pub wsid: WindowServerId,
    pub from: CGRect,
    pub to: CGRect,
    pub native_to: CGRect,
}

#[derive(Clone, Debug)]
pub(crate) struct WidthPlan {
    pub display: u32,
    pub screen: CGRect,
    pub scale: f64,
    pub duration: Duration,
    pub tiles: Vec<WidthTile>,
}

impl WidthPlan {
    pub(crate) fn visible_tiles(&self) -> impl Iterator<Item = &WidthTile> + Clone {
        self.tiles
            .iter()
            .filter(|t| !self.screen.intersection(&CGRectUnion(t.from, t.to)).is_empty())
    }
}

#[repr(u8)]
enum WidthPhase {
    Preparing,
    Covered,
    Placed,
    Finished,
    Cancelled,
}

#[derive(Clone, Debug)]
pub(crate) struct WidthTicket {
    phase: Arc<AtomicU8>,
    wake: Arc<Notify>,
}

impl WidthTicket {
    fn advance(&self, from: WidthPhase, to: WidthPhase) -> bool {
        let advanced = self
            .phase
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if advanced {
            self.wake.notify_one();
        }
        advanced
    }

    pub(crate) fn covered(&self) -> bool {
        self.advance(WidthPhase::Preparing, WidthPhase::Covered)
    }

    pub(crate) fn cancel_if_preparing(&self) -> bool {
        self.advance(WidthPhase::Preparing, WidthPhase::Cancelled)
    }

    pub(crate) fn placed(&self) { self.advance(WidthPhase::Covered, WidthPhase::Placed); }

    pub(crate) fn ready_to_place(&self) -> bool {
        self.phase.load(Ordering::Acquire) != WidthPhase::Preparing as u8
    }

    pub(crate) fn is_placed(&self) -> bool {
        self.phase.load(Ordering::Acquire) == WidthPhase::Placed as u8
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.phase.load(Ordering::Acquire) >= WidthPhase::Finished as u8
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.phase.load(Ordering::Acquire) == WidthPhase::Cancelled as u8
    }

    pub(crate) fn finish(&self) {
        self.phase.fetch_max(WidthPhase::Finished as u8, Ordering::AcqRel);
        self.wake.notify_one();
    }

    pub(crate) fn cancel(&self) {
        self.phase.store(WidthPhase::Cancelled as u8, Ordering::Release);
        self.wake.notify_one();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WidthRequest {
    pub plan: Arc<WidthPlan>,
    pub ticket: WidthTicket,
    pub started: Instant,
}

pub(crate) type WidthRequests = BTreeMap<SpaceId, WidthRequest>;

#[derive(Clone, Debug)]
pub struct Publisher {
    scenes: watch::Sender<Scene>,
    widths: watch::Sender<WidthRequests>,
    wake: Arc<Notify>,
}
pub struct SliceObserver(pub(super) watch::Receiver<Scene>);

pub struct Observer(watch::Receiver<Scene>, watch::Sender<WidthRequests>, Arc<Notify>);

pub fn channel() -> (Publisher, Observer) {
    let (scenes, rx) = watch::channel(Scene::new());
    let (widths, _) = watch::channel(WidthRequests::new());
    let publisher = Publisher {
        scenes,
        widths,
        wake: Arc::new(Notify::new()),
    };
    let observer = Observer(rx, publisher.widths.clone(), publisher.wake.clone());
    (publisher, observer)
}

impl Publisher {
    #[cfg(test)]
    pub(crate) fn observe_widths(&self) -> watch::Receiver<WidthRequests> {
        self.widths.subscribe()
    }

    pub(crate) fn begin_width(&self, space: SpaceId, plan: Arc<WidthPlan>) -> Option<WidthTicket> {
        if self.widths.receiver_count() == 0 {
            return None;
        }
        let ticket = WidthTicket {
            phase: Arc::new(AtomicU8::new(WidthPhase::Preparing as u8)),
            wake: self.wake.clone(),
        };
        self.widths.send_modify(|plans| {
            if let Some(old) = plans.insert(space, WidthRequest {
                plan,
                ticket: ticket.clone(),
                started: Instant::now(),
            }) {
                old.ticket.cancel();
            }
        });
        Some(ticket)
    }

    pub(crate) fn cancel_width(&self, space: SpaceId) {
        self.widths.send_if_modified(|plans| {
            plans.remove(&space).is_some_and(|old| {
                old.ticket.cancel();
                true
            })
        });
    }

    pub(crate) fn set(&self, space: SpaceId, slices: Vec<Slice>) {
        if slices.is_empty() {
            self.scenes.send_if_modified(|scene| scene.remove(&space).is_some());
            return;
        }
        self.scenes.send_if_modified(|scene| {
            if scene.get(&space) == Some(&slices) {
                return false;
            }
            scene.insert(space, slices);
            true
        });
    }

    pub(crate) fn clear(&self, space: SpaceId) {
        self.cancel_width(space);
        self.scenes.send_if_modified(|scene| scene.remove(&space).is_some());
    }

    pub(crate) fn remove_windows(&self, windows: &[WindowId]) {
        self.widths.send_if_modified(|plans| {
            let old_len = plans.len();
            plans.retain(|_, request| {
                let remove = request.plan.tiles.iter().any(|tile| windows.contains(&tile.wid));
                if remove {
                    request.ticket.cancel();
                }
                !remove
            });
            plans.len() != old_len
        });
        self.scenes.send_if_modified(|scene| {
            let mut changed = false;
            scene.retain(|_, slices| {
                let before = slices.len();
                slices.retain(|s| !windows.contains(&s.wid));
                changed |= before != slices.len();
                !slices.is_empty()
            });
            changed
        });
    }

    pub(crate) fn retain_spaces(&self, spaces: &[SpaceId]) {
        self.widths.send_if_modified(|plans| {
            let old_len = plans.len();
            plans.retain(|space, request| {
                let remove = !spaces.contains(space);
                if remove {
                    request.ticket.cancel();
                }
                !remove
            });
            plans.len() != old_len
        });
        self.scenes.send_if_modified(|scene| {
            let before = scene.len();
            scene.retain(|space, _| spaces.contains(space));
            before != scene.len()
        });
    }
}

impl Observer {
    pub fn slices(&self) -> SliceObserver { SliceObserver(self.0.clone()) }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Scene { self.0.borrow().clone() }

    pub async fn run(self, events: reactor::Sender, borders: super::window_borders::WidthBorders) {
        let widths = self.1.subscribe();
        drop(self.1);
        crate::ui::scrolling_preview::run(self.0, events, widths, self.2, borders).await;
    }
}
