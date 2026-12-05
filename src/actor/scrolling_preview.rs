// Modified by kdnk for wm on 2026-12-05. Original attribution is preserved in LICENSE.
use objc2_core_foundation::CGRect;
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
    pub screen: CGRect,
    pub frame: CGRect,
    pub backing: Option<Backing>,
    pub clip: Option<CGRect>,
    pub scale: f64,
    pub in_motion: bool,
}

pub(crate) type Scene = BTreeMap<SpaceId, Vec<Slice>>;

#[derive(Clone, Debug)]
pub struct Publisher(watch::Sender<Scene>);
#[derive(Clone)]
pub struct Observer(pub(super) watch::Receiver<Scene>);

pub fn channel() -> (Publisher, Observer) {
    let (tx, rx) = watch::channel(Scene::new());
    (Publisher(tx), Observer(rx))
}

impl Publisher {
    pub(crate) fn set(&self, space: SpaceId, slices: Vec<Slice>) {
        if slices.is_empty() {
            self.clear(space);
            return;
        }
        self.0.send_if_modified(|scene| {
            if scene.get(&space) == Some(&slices) {
                return false;
            }
            scene.insert(space, slices);
            true
        });
    }

    pub(crate) fn clear(&self, space: SpaceId) {
        self.0.send_if_modified(|scene| scene.remove(&space).is_some());
    }

    pub(crate) fn remove_windows(&self, windows: &[WindowId]) {
        self.0.send_if_modified(|scene| {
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
        self.0.send_if_modified(|scene| {
            let before = scene.len();
            scene.retain(|space, _| spaces.contains(space));
            before != scene.len()
        });
    }
}

impl Observer {
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Scene { self.0.borrow().clone() }

    pub async fn run(self, events: reactor::Sender) {
        crate::ui::scrolling_preview::run(self.0, events).await;
    }
}
