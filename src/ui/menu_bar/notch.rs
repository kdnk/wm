// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2_app_kit::{NSRunningApplication, NSScreen};
use objc2_application_services::{AXError, AXUIElement as RawAXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFRetained, CFString, CFType, CGPoint, CGSize,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, ns_string};

use crate::actor::menu_bar::DisplayWorkspaces;
use crate::sys::axuielement::{AXUIElement, Result as AXResult};

pub(super) struct NotchArea {
    pub left: NSRect,
}

pub(super) fn area_for(display: &DisplayWorkspaces, screen: &NSScreen) -> Option<NotchArea> {
    if !objc2::available!(macos = 12.0) || !display.is_builtin {
        return None;
    }
    let left = screen.auxiliaryTopLeftArea();
    let right = screen.auxiliaryTopRightArea();
    (left.size.width > 0.0 && right.size.width > 0.0 && left.size.height >= 22.0)
        .then_some(NotchArea { left })
}

pub(super) fn session_unlocked() -> bool {
    let Some(session) = objc2_core_graphics::CGSessionCopyCurrentDictionary() else {
        return false;
    };
    let session: CFRetained<CFDictionary<CFString, CFType>> =
        unsafe { CFRetained::cast_unchecked(session) };
    let key = CFString::from_static_str("CGSSessionScreenIsLocked");
    !session
        .get(&key)
        .and_then(|value| value.downcast::<CFBoolean>().ok())
        .is_some_and(|value| value.value())
}

const MENU_READ_BUDGET: Duration = Duration::from_millis(75);
const APPLE_MENU_HIT_OFFSET: f64 = 28.0;

struct MenuRead {
    pid: i32,
    started: Instant,
}

impl MenuRead {
    fn remaining_at(&self, now: Instant) -> Option<Duration> {
        MENU_READ_BUDGET
            .checked_sub(now.duration_since(self.started))
            .filter(|remaining| !remaining.is_zero())
    }

    fn read<T>(
        &self,
        element: &AXUIElement,
        attribute: &'static str,
        operation: impl FnOnce() -> AXResult<T>,
    ) -> Option<T> {
        let now = Instant::now();
        let Some(remaining) = self.remaining_at(now) else {
            tracing::debug!(
                pid = self.pid,
                attribute,
                stage = "before_rpc",
                elapsed_ms = now.duration_since(self.started).as_millis(),
                "Wm menu read deadline expired"
            );
            return None;
        };
        let status = unsafe { element.retained().set_messaging_timeout(remaining.as_secs_f32()) };
        if status != AXError::Success {
            tracing::debug!(pid = self.pid, attribute, stage = "set_timeout", error = ?status,
                elapsed_ms = self.started.elapsed().as_millis(), "Wm menu read failed");
            return None;
        }
        let result = operation();
        let finished = Instant::now();
        if self.remaining_at(finished).is_none() {
            tracing::debug!(
                pid = self.pid,
                attribute,
                stage = "after_rpc",
                elapsed_ms = finished.duration_since(self.started).as_millis(),
                "Wm menu read deadline expired"
            );
            return None;
        }
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::debug!(pid = self.pid, attribute, stage = "rpc", error = ?error,
                    elapsed_ms = finished.duration_since(self.started).as_millis(), "Wm menu read failed");
                None
            }
        }
    }

    fn element_attribute(&self, element: &AXUIElement, name: &'static str) -> Option<AXUIElement> {
        let value = self
            .read(element, name, || element.attribute(name))??
            .downcast::<RawAXUIElement>()
            .ok()?;
        Some(unsafe { AXUIElement::from_get_rule(CFRetained::as_ptr(&value).as_ptr()) })
    }

    fn item_frame(&self, element: &AXUIElement) -> Option<NSRect> {
        if let Some(frame) = self.read(element, "AXFrame", || element.frame()) {
            return Some(frame);
        }
        let position = self
            .read(element, "AXPosition", || element.attribute("AXPosition"))??
            .downcast::<AXValue>()
            .ok()?;
        let size = self
            .read(element, "AXSize", || element.attribute("AXSize"))??
            .downcast::<AXValue>()
            .ok()?;
        let mut point = CGPoint::ZERO;
        let mut dimensions = CGSize::ZERO;
        if !unsafe { position.value(AXValueType::CGPoint, NonNull::from(&mut point).cast()) }
            || !unsafe { size.value(AXValueType::CGSize, NonNull::from(&mut dimensions).cast()) }
        {
            return None;
        }
        Some(NSRect::new(point, dimensions))
    }

    fn menu_item_frames(&self, menu: &AXUIElement) -> Option<Vec<NSRect>> {
        let children = self.read(menu, "AXChildren", || menu.children())?;
        if children.is_empty() {
            tracing::debug!(
                pid = self.pid,
                stage = "empty_children",
                elapsed_ms = self.started.elapsed().as_millis(),
                "Wm menu read failed"
            );
            return None;
        }
        children.iter().map(|child| self.item_frame(child)).collect()
    }

    fn hosted_items(&self, window: &AXUIElement, host: NSRect) -> Option<Vec<NSRect>> {
        let children = self.read(window, "AXChildren", || window.children())?;
        children
            .into_iter()
            .map(|child| {
                let frame = self.item_frame(&child)?;
                let role = self.read(&child, "AXRole", || child.role())?;
                // MenuBarAgent can leave empty groups while it rearranges this display.
                (role == "AXGroup" && is_hosted_item(frame, host)).then_some(frame)
            })
            .collect()
    }
}

pub(super) fn menu_width_for_pid(pid: i32) -> Option<f64> {
    let read = MenuRead { pid, started: Instant::now() };
    let element = AXUIElement::application(pid);
    let menu = read.element_attribute(&element, "AXMenuBar")?;
    let origin = read.item_frame(&menu)?.origin.x;
    read.menu_item_frames(&menu)?
        .into_iter()
        .map(|frame| frame.origin.x + frame.size.width - origin)
        .reduce(f64::max)
}

pub(super) fn menu_application_for_band(band: NSRect) -> Option<Retained<NSRunningApplication>> {
    if band.size.width <= APPLE_MENU_HIT_OFFSET || band.size.height < 20.0 {
        return None;
    }
    let started = Instant::now();
    // Setting the system-wide element's timeout would change it for every AX client in wm.
    let element = AXUIElement::element_at_position(NSPoint::new(
        band.origin.x + APPLE_MENU_HIT_OFFSET,
        band.origin.y + band.size.height / 2.0,
    ))?;
    let pid = element.process_id().ok()?;
    let read = MenuRead { pid, started };
    let role = read.read(&element, "AXRole", || element.role())?;
    if !matches!(role.as_str(), "AXMenuBar" | "AXMenuBarItem") {
        return None;
    }
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
}

pub(super) fn menu_width_for_band(pid: i32, band: NSRect) -> Option<f64> {
    let read = MenuRead { pid, started: Instant::now() };
    let element = AXUIElement::application(pid);
    let menu = read.element_attribute(&element, "AXMenuBar")?;
    let frames = read.menu_item_frames(&menu)?;
    menu_width_in_band(&frames, band)
}

fn menu_width_in_band(frames: &[NSRect], band: NSRect) -> Option<f64> {
    // An inactive menu's AX container can report the active display's origin.
    // The title items retain their horizontal positions on the owning display.
    let apple = frames.iter().find(|frame| frame.size.width > 0.0)?;
    let inset = apple.origin.x - band.origin.x;
    if !(0.0..=24.0).contains(&inset) {
        return None;
    }
    frames
        .iter()
        .filter(|frame| frame.size.width != 0.0)
        .try_fold(0.0_f64, |width, frame| {
            let start = frame.origin.x - band.origin.x;
            let end = start + frame.size.width;
            (start >= 0.0
                && end.is_finite()
                && end <= band.size.width
                && frame.size.width > 0.0
                && frame.size.height.is_finite()
                && frame.size.height > 0.0)
                .then_some(width.max(end))
        })
}

pub(super) fn hosted_menu_item_frames(bands: &[NSRect]) -> Option<Vec<NSRect>> {
    let agent = NSRunningApplication::runningApplicationsWithBundleIdentifier(ns_string!(
        "com.apple.MenuBarAgent"
    ))
    .firstObject()?;
    let pid = agent.processIdentifier();
    let read = MenuRead { pid, started: Instant::now() };
    let app = AXUIElement::application(pid);
    let mut frames = Vec::new();
    for window in read.read(&app, "AXWindows", || app.windows())? {
        if let Some(host) = read.item_frame(&window)
            && bands.iter().any(|band| is_menu_host(host, *band))
            && let Some(items) = read.hosted_items(&window, host)
        {
            frames.extend(items);
        }
    }
    Some(frames)
}

fn is_menu_host(host: NSRect, band: NSRect) -> bool {
    band.size.height >= 20.0
        && (host.origin.x - band.origin.x).abs() <= 2.0
        && (host.origin.y - band.origin.y).abs() <= 2.0
        && (host.size.width - band.size.width).abs() <= 2.0
        && (host.size.height - band.size.height).abs() <= 2.0
}

fn is_hosted_item(item: NSRect, host: NSRect) -> bool {
    item.size.width > 0.0
        && item.origin.x >= host.origin.x - 2.0
        && item.max().x <= host.max().x + 2.0
        && (item.origin.y - host.origin.y).abs() <= 2.0
        && (item.size.height - host.size.height).abs() <= 2.0
}

pub(super) fn left_menu_domain(left: NSRect, menu_width: f64) -> Option<NSRect> {
    if !menu_width.is_finite() || menu_width < 0.0 || menu_width + 8.0 >= left.size.width {
        return None;
    }
    Some(NSRect::new(
        NSPoint::new(left.origin.x + menu_width + 8.0, left.origin.y),
        NSSize::new(left.size.width - menu_width - 8.0, left.size.height),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hosted_menu_items_belong_to_their_displays_visible_menu_band() {
        let primary = NSRect::new(NSPoint::ZERO, NSSize::new(2048.0, 45.0));
        let external = NSRect::new(NSPoint::new(-256.0, -1440.0), NSSize::new(2560.0, 31.0));
        let host = NSRect::new(NSPoint::ZERO, NSSize::new(2048.0, 44.0));
        let group = NSRect::new(NSPoint::new(1720.0, 0.0), NSSize::new(1.0, 44.0));
        assert!(is_menu_host(host, primary));
        assert!(is_hosted_item(group, host));
        assert!(!is_menu_host(host, external));
        assert!(!is_hosted_item(group, external));
        let popover = NSRect::new(NSPoint::new(1600.0, 0.0), NSSize::new(448.0, 300.0));
        assert!(!is_menu_host(popover, primary));
        assert!(!is_hosted_item(NSRect::ZERO, host));
    }

    #[test]
    fn inactive_menu_width_uses_title_positions_on_the_owning_display() {
        let external = NSRect::new(NSPoint::ZERO, NSSize::new(1920.0, 31.0));
        let active = NSRect::new(NSPoint::new(416.0, 1080.0), NSSize::new(1512.0, 37.0));
        let item = |x, width| NSRect::new(NSPoint::new(x, 1089.0), NSSize::new(width, 20.0));
        let external_titles = [item(10.0, 34.0), item(574.0, 49.0), NSRect::ZERO];
        let active_titles = [item(426.0, 34.0), item(765.0, 49.0)];

        assert_eq!(menu_width_in_band(&external_titles, external), Some(623.0));
        assert_eq!(menu_width_in_band(&external_titles, active), None);
        assert_eq!(menu_width_in_band(&active_titles, active), Some(398.0));
        assert_eq!(menu_width_in_band(&active_titles, external), None);
        assert_eq!(menu_width_in_band(&[item(10.0, f64::INFINITY)], external), None);
        assert_eq!(
            menu_width_in_band(&[item(10.0, 34.0), item(1910.0, 20.0)], external),
            None
        );
    }

    #[test]
    fn menu_bar_menu_read_uses_remaining_operation_budget_instead_of_a_short_rpc_cap() {
        let started = Instant::now();
        let read = MenuRead { pid: 42, started };
        assert_eq!(read.remaining_at(started), Some(Duration::from_millis(75)));
        assert_eq!(
            read.remaining_at(started + Duration::from_millis(20)),
            Some(Duration::from_millis(55))
        );
        assert_eq!(
            read.remaining_at(started + Duration::from_millis(45)),
            Some(Duration::from_millis(30))
        );
    }

    #[test]
    fn menu_bar_menu_read_fallback_rpcs_share_one_deadline() {
        let started = Instant::now();
        let read = MenuRead { pid: 42, started };
        let frame_allowance = read.remaining_at(started + Duration::from_millis(20)).unwrap();
        let position_allowance = read.remaining_at(started + Duration::from_millis(50)).unwrap();
        let size_allowance = read.remaining_at(started + Duration::from_millis(74)).unwrap();
        assert_eq!(frame_allowance, Duration::from_millis(55));
        assert_eq!(position_allowance, Duration::from_millis(25));
        assert_eq!(size_allowance, Duration::from_millis(1));
        assert_eq!(read.remaining_at(started + MENU_READ_BUDGET), None);
        assert_eq!(read.remaining_at(started + Duration::from_millis(100)), None);
    }

    #[test]
    fn menu_bar_notch_domain_reserves_the_foreground_menu_prefix() {
        let left = NSRect::new(NSPoint::new(400.0, -64.0), NSSize::new(1200.0, 64.0));
        let domain = left_menu_domain(left, 700.0).unwrap();
        assert_eq!(domain.origin, NSPoint::new(1108.0, -64.0));
        assert_eq!(domain.size, NSSize::new(492.0, 64.0));
        assert!(left_menu_domain(left, f64::NAN).is_none());
        assert!(left_menu_domain(left, -1.0).is_none());
        assert!(left_menu_domain(left, 1200.0).is_none());
    }
}
