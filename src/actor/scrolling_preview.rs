// Modified by kdnk for wm on 2026-12-07. Original attribution is preserved in LICENSE.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use objc2_core_foundation::CGRect;
use parking_lot::Mutex;
use tokio::sync::watch;

use crate::actor::app::WindowId;
use crate::actor::reactor;
use crate::common::collections::BTreeMap;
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
    pub display: u32,
    pub screen: CGRect,
    pub frame: CGRect,
    pub backing: Option<Backing>,
    pub clip: Option<CGRect>,
    pub scale: f64,
    pub in_motion: bool,
    pub strip_eligible: bool,
    pub strip_epoch: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SpacePreview {
    pub tile_windows: Vec<(WindowId, WindowServerId)>,
    pub slices: Vec<Slice>,
}

pub(crate) type Scene = BTreeMap<SpaceId, SpacePreview>;

/// Lightweight lock-free handshake between the animation thread and the main-thread
/// scrolling strip compositor so the strip can order front before displaced native
/// frames flush on the opening frame of a scroll.
#[derive(Debug, Default)]
pub(crate) struct StripGate {
    observer_active: AtomicBool,
    next_epoch: AtomicU64,
    acked_epoch: AtomicU64,
    wake: Mutex<Option<crossbeam_channel::Sender<()>>>,
}

impl StripGate {
    pub(crate) fn set_observer_active(&self, active: bool) {
        self.observer_active.store(active, Ordering::Release);
        if !active {
            let current = self.next_epoch.load(Ordering::Acquire);
            if current > 0 {
                self.ack(current);
            }
        }
    }

    pub(crate) fn has_live_observer(&self) -> bool { self.observer_active.load(Ordering::Acquire) }

    pub(crate) fn register_wake(&self, wake: crossbeam_channel::Sender<()>) {
        *self.wake.lock() = Some(wake);
    }

    pub(crate) fn begin_epoch(&self) -> u64 { self.next_epoch.fetch_add(1, Ordering::AcqRel) + 1 }

    pub(crate) fn is_acked(&self, epoch: u64) -> bool {
        epoch == 0
            || !self.observer_active.load(Ordering::Acquire)
            || self.acked_epoch.load(Ordering::Acquire) >= epoch
    }

    pub(crate) fn ack(&self, epoch: u64) {
        if epoch == 0 {
            return;
        }
        let previous = self.acked_epoch.fetch_max(epoch, Ordering::AcqRel);
        if epoch > previous
            && let Some(wake) = self.wake.lock().as_ref()
        {
            let _ = wake.try_send(());
        }
    }
}

#[derive(Clone, Debug)]
pub struct Publisher {
    tx: watch::Sender<Scene>,
    gate: Arc<StripGate>,
}

pub struct Observer {
    rx: watch::Receiver<Scene>,
    gate: Arc<StripGate>,
}

pub fn channel() -> (Publisher, Observer) {
    let (tx, rx) = watch::channel(Scene::new());
    let gate = Arc::new(StripGate::default());
    (Publisher { tx, gate: Arc::clone(&gate) }, Observer { rx, gate })
}

impl Publisher {
    pub(crate) fn has_live_observer(&self) -> bool { self.gate.has_live_observer() }

    pub(crate) fn register_animation_wake(&self, wake: crossbeam_channel::Sender<()>) {
        self.gate.register_wake(wake);
    }

    pub(crate) fn begin_strip_epoch(&self) -> u64 { self.gate.begin_epoch() }

    pub(crate) fn is_strip_acked(&self, epoch: u64) -> bool { self.gate.is_acked(epoch) }

    pub(crate) fn set(&self, space: SpaceId, preview: SpacePreview) {
        if preview.slices.is_empty() {
            self.clear(space);
            return;
        }
        self.tx.send_if_modified(|scene| {
            if scene.get(&space) == Some(&preview) {
                return false;
            }
            scene.insert(space, preview);
            true
        });
    }

    pub(crate) fn clear(&self, space: SpaceId) {
        self.tx.send_if_modified(|scene| scene.remove(&space).is_some());
    }

    pub(crate) fn remove_windows(&self, windows: &[WindowId]) {
        self.tx.send_if_modified(|scene| {
            let mut changed = false;
            scene.retain(|_, preview| {
                let slices_before = preview.slices.len();
                let tiles_before = preview.tile_windows.len();
                preview.slices.retain(|s| !windows.contains(&s.wid));
                preview.tile_windows.retain(|(wid, _)| !windows.contains(wid));
                changed |= slices_before != preview.slices.len()
                    || tiles_before != preview.tile_windows.len();
                !preview.slices.is_empty()
            });
            changed
        });
    }

    pub(crate) fn retain_spaces(&self, spaces: &[SpaceId]) {
        self.tx.send_if_modified(|scene| {
            let before = scene.len();
            scene.retain(|space, _| spaces.contains(space));
            before != scene.len()
        });
    }
}

impl Observer {
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Scene { self.rx.borrow().clone() }

    #[cfg(test)]
    pub(crate) fn gate(&self) -> Arc<StripGate> { Arc::clone(&self.gate) }

    pub async fn run(self, events: reactor::Sender) {
        crate::ui::scrolling_preview::run(self.rx, self.gate, events).await;
    }
}
