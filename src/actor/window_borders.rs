// Modified by kdnk for wm on 2026-11-19. Original attribution is preserved in LICENSE.
use std::time::{Duration, Instant};

use objc2_core_foundation::CGRect;
use tokio::sync::watch;

use crate::actor::{scrolling_preview, window_notify};
use crate::common::collections::BTreeMap;
use crate::common::config::WindowBorderSettings;
use crate::model::hidden_window_placement::HiddenWindowPlacement;
use crate::sys::geometry::{CGRectExt, IsWithin};
use crate::sys::screen::SpaceId;
use crate::sys::timer::Timer;
use crate::sys::window_server::{WindowIterator, WindowServerId};
use crate::ui::window_borders::{BorderTarget, WindowBorders};

#[derive(Clone, Copy, PartialEq)]
pub(super) struct BorderWindow {
    pub(super) space: SpaceId,
    pub(super) screen: CGRect,
    pub(super) dialog_parent: Option<WindowServerId>,
}

#[derive(Default, Clone)]
struct Scene {
    windows: BTreeMap<WindowServerId, BorderWindow>,
    focused: Option<WindowServerId>,
    settings: WindowBorderSettings,
    order_revision: u64,
}

#[derive(Clone)]
pub struct Publisher(watch::Sender<Scene>);

pub struct Observer(watch::Receiver<Scene>);

pub fn channel() -> (Publisher, Observer) {
    let (tx, rx) = watch::channel(Scene::default());
    (Publisher(tx), Observer(rx))
}

impl Publisher {
    pub(super) fn set_windows(
        &self,
        settings: WindowBorderSettings,
        windows: BTreeMap<WindowServerId, BorderWindow>,
    ) {
        self.0.send_if_modified(|scene| {
            if scene.settings == settings && scene.windows == windows {
                return false;
            }
            if windows
                .iter()
                .any(|(id, display)| scene.windows.get(id).is_some_and(|old| old != display))
            {
                scene.order_revision = scene.order_revision.wrapping_add(1);
            }
            scene.settings = settings;
            scene.windows = windows;
            true
        });
    }

    pub(super) fn set_focus(&self, focused: Option<WindowServerId>) {
        self.0.send_if_modified(|scene| {
            if scene.focused == focused {
                return false;
            }
            scene.focused = focused;
            scene.order_revision = scene.order_revision.wrapping_add(1);
            !scene.windows.is_empty()
        });
    }

    pub(super) fn window_changed(&self, id: WindowServerId, reorder: bool) {
        self.0.send_if_modified(|scene| {
            if !scene.windows.contains_key(&id) {
                return scene.windows.values().any(|window| window.dialog_parent.is_some());
            }
            if reorder {
                scene.order_revision = scene.order_revision.wrapping_add(1);
            }
            true
        });
    }
}

impl Observer {
    pub async fn run(
        mut self,
        notifications: window_notify::Sender,
        mut previews: scrolling_preview::Observer,
    ) {
        let mut renderer = WindowBorders::default();
        let mut subscribed = false;
        let mut last_order = 0;
        let mut resizing = None;
        let mut handoff: Option<Instant> = None;
        loop {
            let focused = self.0.borrow().focused.filter(|_| subscribed);
            tokio::select! {
                result = self.0.changed() => if result.is_err() { break },
                _ = async { Timer::sleep(handoff.unwrap().saturating_duration_since(Instant::now())).await }, if handoff.is_some() => {},
                result = previews.0.wait_for(|s| resizing_focus(s, focused, resizing) != resizing),
                    if focused.is_some() => if result.is_err() { break },
            }
            let scene = self.0.borrow_and_update().clone();
            let next = resizing_focus(&previews.0.borrow_and_update(), scene.focused, resizing);
            if next != resizing {
                // Give a rejected or lost AX write at most one messaging timeout.
                handoff = match (resizing, next) {
                    (Some(WidthResize { window, endpoint: None, .. }), Some(final_frame))
                        if final_frame.window == window && final_frame.endpoint.is_some() =>
                    {
                        Some(Instant::now() + Duration::from_secs(1))
                    }
                    _ => None,
                };
                resizing = next;
            }
            if handoff.is_some_and(|deadline| Instant::now() >= deadline) {
                handoff = None;
            }
            if scene.settings.enabled != subscribed {
                notifications.send(window_notify::Request::WindowBorders(scene.settings.enabled));
                subscribed = scene.settings.enabled;
            }
            let ids: Vec<_> = scene.windows.keys().copied().collect();
            let mut targets = Vec::with_capacity(ids.len());
            if let Some(query) = WindowIterator::new(&ids) {
                while let Some(window) = query.advance() {
                    let id = WindowServerId::new(window.window_id());
                    let frame = window.bounds();
                    let alpha = window.alpha();
                    if let Some(target) = scene.windows.get(&id)
                        && alpha > 0.0
                    {
                        let outline = resizing
                            .filter(|resize| {
                                resize.window == id && target.dialog_parent.is_none() && alpha >= 1.
                            })
                            .and_then(|resize| resize.outline(frame, &mut handoff));
                        targets.push(BorderTarget {
                            window: id,
                            frame: outline.map_or(frame, |tile| tile.frame),
                            width_clip: outline.map(|tile| tile.crop),
                            dialog_parent: target.dialog_parent,
                            visible: border_on_screen(target.screen, frame),
                        });
                    }
                }
            }
            targets.sort_by_key(|target| target.dialog_parent.is_none());
            renderer.sync(
                &targets,
                scene.focused,
                &scene.settings,
                scene.order_revision != last_order,
            );
            last_order = scene.order_revision;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct WidthResize {
    window: WindowServerId,
    backing: scrolling_preview::Backing,
    endpoint: Option<CGRect>,
}

impl WidthResize {
    fn outline(
        self,
        native: CGRect,
        handoff: &mut Option<Instant>,
    ) -> Option<scrolling_preview::Backing> {
        if let Some(endpoint) = self.endpoint {
            if native.is_within(1., endpoint) {
                *handoff = None;
            }
            (*handoff)?;
        }
        Some(self.backing)
    }
}

fn resizing_focus(
    previews: &scrolling_preview::Scene,
    focused: Option<WindowServerId>,
    previous: Option<WidthResize>,
) -> Option<WidthResize> {
    let window = focused?;
    let slice = previews.values().flatten().find(|s| s.wsid == window)?;
    let backing = slice.backing.filter(|b| b.crop != b.frame).or_else(|| {
        // A static publication can replace the final animation sample before AX catches up.
        let old = previous.filter(|p| p.window == window && !slice.in_motion)?.backing;
        (slice.frame.is_within(1., old.frame) || slice.frame.is_within(1., old.crop)).then_some(old)
    })?;
    Some(WidthResize {
        window,
        backing,
        endpoint: (!slice.in_motion).then_some(slice.frame),
    })
}

fn border_on_screen(screen: CGRect, frame: CGRect) -> bool {
    let overlap = CGRectExt::intersection(&screen, &frame);
    overlap.size.width > HiddenWindowPlacement::REVEAL_PX
        && overlap.size.height > HiddenWindowPlacement::REVEAL_PX
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGSize};

    use super::*;

    #[test]
    fn anchored_width_border_waits_for_the_native_endpoint_after_a_reversal() {
        use crate::actor::app::WindowId;
        use crate::actor::scrolling_preview::{Backing, Slice};

        let wide = CGRect::new(CGPoint::new(0., 40.), CGSize::new(1800., 1129.));
        let id = WindowServerId(7);
        let scene = |tile| BTreeMap::from([(SpaceId::new(1), vec![tile])]);
        for x in [0., 900.] {
            let half = CGRect::new(CGPoint::new(x, 40.), CGSize::new(900., 1129.));
            let backing = Backing { frame: wide, crop: half };
            for endpoint in [wide, half] {
                let mut tile = Slice {
                    wid: WindowId::new(1, 1),
                    wsid: id,
                    screen: wide,
                    frame: half,
                    backing: Some(backing),
                    clip: None,
                    scale: 2.,
                    in_motion: true,
                };
                let moving = resizing_focus(&scene(tile), Some(id), None);
                assert_eq!(moving.unwrap().outline(wide, &mut None), Some(backing));

                tile.in_motion = false;
                tile.frame = endpoint;
                let settled = resizing_focus(&scene(tile), Some(id), moving);
                tile.backing = Some(Backing::whole(endpoint));
                assert_eq!(resizing_focus(&scene(tile), Some(id), moving), settled);
                let settled = settled.unwrap();
                let mut handoff = Some(Instant::now() + Duration::from_secs(1));
                for (left, width) in [(266., 1533.), (627., 1173.)] {
                    let native = CGRect::new(CGPoint::new(left, 40.), CGSize::new(width, 1129.));
                    assert_eq!(settled.outline(native, &mut handoff), Some(backing));
                }
                assert_eq!(settled.outline(endpoint, &mut handoff), None);
                assert_eq!(settled.outline(half, &mut handoff), None);
                assert_eq!(
                    resizing_focus(&scene(tile), Some(WindowServerId(8)), moving),
                    None
                );
                tile.in_motion = true;
                assert_eq!(resizing_focus(&scene(tile), Some(id), moving), None);
                tile.in_motion = false;
                tile.frame.origin.y += 50.;
                assert_eq!(resizing_focus(&scene(tile), Some(id), moving), None);
            }
        }
    }

    #[test]
    fn border_wakes_only_for_targets_and_keeps_native_focus_before_discovery() {
        let (publisher, mut observer) = channel();
        let id = WindowServerId(7);
        publisher.set_focus(Some(id));
        publisher.set_windows(
            WindowBorderSettings {
                enabled: true,
                ..Default::default()
            },
            BTreeMap::from([(id, BorderWindow {
                space: SpaceId::new(1),
                screen: CGRect::ZERO,
                dialog_parent: None,
            })]),
        );
        assert_eq!(observer.0.borrow_and_update().focused, Some(id));
        publisher.window_changed(WindowServerId(8), true);
        assert!(!observer.0.has_changed().unwrap());
        publisher.window_changed(id, false);
        assert!(observer.0.has_changed().unwrap());
        assert_eq!(observer.0.borrow_and_update().order_revision, 1);
        publisher.window_changed(id, true);
        assert_eq!(observer.0.borrow_and_update().order_revision, 2);
        publisher.set_windows(
            WindowBorderSettings {
                enabled: true,
                ..Default::default()
            },
            BTreeMap::from([(id, BorderWindow {
                space: SpaceId::new(2),
                screen: CGRect::ZERO,
                dialog_parent: None,
            })]),
        );
        assert_eq!(observer.0.borrow_and_update().order_revision, 3);
        publisher.set_focus(None);
        assert_eq!(observer.0.borrow().focused, None);
    }

    #[test]
    fn border_skips_one_point_parked_windows() {
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1440.0, 800.0));
        let frame = |x| CGRect::new(CGPoint::new(x, 50.0), CGSize::new(300.0, 200.0));
        assert!(!border_on_screen(screen, frame(1439.0)));
        assert!(border_on_screen(screen, frame(1420.0)));
    }

    #[test]
    fn a_dialog_border_checks_occlusion_when_an_untracked_window_changes() {
        let (publisher, mut observer) = channel();
        publisher.set_windows(
            WindowBorderSettings {
                enabled: true,
                ..Default::default()
            },
            BTreeMap::from([(WindowServerId(7), BorderWindow {
                space: SpaceId::new(1),
                screen: CGRect::ZERO,
                dialog_parent: Some(WindowServerId(8)),
            })]),
        );
        let order_revision = observer.0.borrow_and_update().order_revision;
        publisher.window_changed(WindowServerId(9), true);
        assert!(observer.0.has_changed().unwrap());
        assert_eq!(observer.0.borrow_and_update().order_revision, order_revision);
    }
}
