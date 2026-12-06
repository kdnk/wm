// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use cgs::menu::StatusItem;
use dispatchr::qos::QoS;
use dispatchr::queue;
use dispatchr::time::Time;
use objc2::MainThreadOnly;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSPanel, NSRunningApplication, NSScreen, NSView,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGNullWindowID, kCGWindowBounds, kCGWindowLayer, kCGWindowOwnerPID,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize};

use super::window_list::{
    StripPresentation, WindowListView, WorkspaceWindows, viewport_width, workspace_windows,
};
use super::{
    BuiltStatusMenu, MenuActionHandler, MenuShortcuts, add_action_item, build_static_menu,
    layout_library_files_in, rebuild_restore_menu, set_menu_item_checked, set_menu_item_hotkey,
    workspace_menu_title,
};
use crate::actor::menu_bar::DisplayWorkspaces;
use crate::actor::wm_controller::WmCommand;
use crate::common::config::MenuBarSettings;
use crate::sys::dispatch::DispatchExt;
use crate::sys::hotkey::Hotkey;
use crate::sys::screen::{CoordinateConverter, NSScreenExt, ScreenId, SpaceId};

struct Controls {
    built: BuiltStatusMenu,
    handler: Rc<MenuActionHandler>,
}

impl Controls {
    fn new(
        display: &DisplayWorkspaces,
        parent: &MenuActionHandler,
        hotkeys: &[(Hotkey, WmCommand)],
        folder: &Path,
        mtm: MainThreadMarker,
    ) -> Self {
        let handler = parent.scoped(display.space);
        handler.set_layout_folder(folder.to_path_buf());
        let built = build_static_menu(mtm, &handler);
        let shortcuts = MenuShortcuts::from_hotkeys(hotkeys);
        set_menu_item_hotkey(&built.next_workspace_item, shortcuts.next_workspace.as_ref());
        set_menu_item_hotkey(&built.prev_workspace_item, shortcuts.prev_workspace.as_ref());
        set_menu_item_hotkey(&built.tiling_item, shortcuts.toggle_space_activation.as_ref());
        set_menu_item_hotkey(&built.reload_item, shortcuts.reload_config.as_ref());
        set_menu_item_hotkey(&built.quit_item, shortcuts.quit_wm.as_ref());
        for workspace in &display.workspaces {
            let item = add_action_item(
                &built.workspace_submenu,
                mtm,
                &handler,
                &workspace_menu_title(workspace),
                MenuActionHandler::on_switch_workspace,
            );
            item.setTag(workspace.index as isize);
            set_menu_item_checked(&item, workspace.is_active);
            set_menu_item_hotkey(
                &item,
                shortcuts
                    .switch_workspace_by_index
                    .get(&workspace.index)
                    .or_else(|| shortcuts.switch_workspace_by_name.get(&workspace.name)),
            );
        }
        built.workspace_item.setEnabled(!display.workspaces.is_empty());
        set_menu_item_checked(&built.tiling_item, display.space_is_activated);
        let files = layout_library_files_in(folder);
        handler.set_layout_files(files.iter().map(|(_, path)| path.clone()).collect());
        rebuild_restore_menu(
            mtm,
            &handler,
            &built.restore_workspace_menu,
            &files,
            MenuActionHandler::on_restore_master_file_workspace,
            MenuActionHandler::on_restore_library_workspace,
            MenuActionHandler::on_restore_workspace,
        );
        rebuild_restore_menu(
            mtm,
            &handler,
            &built.restore_space_menu,
            &files,
            MenuActionHandler::on_restore_master_file_space,
            MenuActionHandler::on_restore_library_space,
            MenuActionHandler::on_restore_space,
        );
        Self { built, handler }
    }
}

struct Panel {
    window: Retained<NSPanel>,
    root: Retained<NSView>,
    strip: WindowListView,
}
impl Panel {
    fn new(mtm: MainThreadMarker) -> Self {
        let window = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            NSRect::ZERO,
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        unsafe {
            window.setReleasedWhenClosed(false);
        }
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(false);
        window.setHidesOnDeactivate(false);
        window.setBecomesKeyOnlyIfNeeded(true);
        window.setFloatingPanel(true);
        window.setMovable(false);
        window.setExcludedFromWindowsMenu(true);
        window.setLevel(25);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        let root = NSView::new(mtm);
        window.setContentView(Some(&root));
        Self {
            window,
            root,
            strip: WindowListView::new(mtm),
        }
    }

    fn project(
        &mut self,
        workspaces: &[WorkspaceWindows],
        grouped: bool,
        presentation: StripPresentation,
        controls: &Controls,
    ) {
        unsafe {
            self.root.setMenu(Some(controls.built.menu.ns_menu()));
        }
        self.strip
            .update(workspaces, grouped, presentation, &self.root, &controls.handler);
        self.strip.set_context_menu(controls.built.menu.ns_menu());
    }

    fn show(&self, frame: NSRect, mode: bool) {
        self.root.setFrame(NSRect::new(NSPoint::ZERO, frame.size));
        self.strip.position_after(
            (frame.size.width - self.strip.width()).max(0.0),
            frame.size.height,
        );
        self.strip.set_mode(mode);
        self.window.setFrame_display(frame, true);
        self.window.orderFrontRegardless();
    }

    fn hide(&self) {
        self.strip.stop_motion();
        super::drag::cancel_window(Some(&self.window));
        self.window.orderOut(None);
    }
}
impl Drop for Panel {
    fn drop(&mut self) { self.hide(); }
}

struct DisplayPresentation {
    space: SpaceId,
    controls: Controls,
    signature: Vec<(String, usize, String, String, bool)>,
    activated: bool,
    generation: u64,
    panel: Panel,
    intervals: [Option<NSRect>; 2],
    menu_widths: MenuWidthSnapshots<Retained<NSRunningApplication>>,
    placement_grace: MenuPlacementGrace,
}

const MENU_WIDTH_RETRY_GRACE: Duration = Duration::from_millis(250);
const MENU_PLACEMENT_GRACE: Duration = Duration::from_millis(500);

struct MenuWidthSnapshot<A> {
    application: A,
    width: f64,
    first_unavailable_at: Option<Instant>,
}

struct MenuWidthSnapshots<A> {
    entries: HashMap<i32, MenuWidthSnapshot<A>>,
}

impl<A> Default for MenuWidthSnapshots<A> {
    fn default() -> Self { Self { entries: HashMap::new() } }
}

impl<A: Clone + PartialEq> MenuWidthSnapshots<A> {
    fn clear(&mut self) { self.entries.clear(); }

    fn resolve(
        &mut self,
        pid: i32,
        application: &A,
        measured: Option<f64>,
        now: Instant,
    ) -> Option<f64> {
        tracing::debug!(pid, measured_width = ?measured,
            cached_width = ?self.entries.get(&pid).map(|snapshot| snapshot.width),
            unavailable_age_ms = ?self.entries.get(&pid).and_then(|snapshot| snapshot.first_unavailable_at).map(|first| now.duration_since(first).as_millis()),
            identity_matches = self.entries.get(&pid).is_some_and(|snapshot| snapshot.application == *application),
            "Wm menu width observed");
        let resolved = if let Some(width) = measured {
            self.entries.insert(pid, MenuWidthSnapshot {
                application: application.clone(),
                width,
                first_unavailable_at: None,
            });
            Some(width)
        } else {
            self.entries
                .get_mut(&pid)
                .filter(|snapshot| snapshot.application == *application)
                .and_then(|snapshot| {
                    let first = snapshot.first_unavailable_at.get_or_insert(now);
                    (now.duration_since(*first) < MENU_WIDTH_RETRY_GRACE).then_some(snapshot.width)
                })
        };
        tracing::debug!(pid, resolved_width = ?resolved, "Wm menu width resolved");
        resolved
    }
}

#[derive(Clone, PartialEq)]
struct MenuGeometrySource {
    application: Option<Retained<NSRunningApplication>>,
    active_display: Option<ScreenId>,
    screen_height: f64,
    bands: Vec<(ScreenId, NSRect)>,
}

impl MenuGeometrySource {
    fn current(
        screens: &objc2_foundation::NSArray<NSScreen>,
        displays: &[DisplayWorkspaces],
    ) -> Option<Self> {
        let screen_height = screens.firstObject()?.frame().max().y;
        let converter = CoordinateConverter::from_height(screen_height);
        let bands = screens
            .iter()
            .filter_map(|screen| {
                let id = screen.get_number().ok()?;
                let frame = screen.frame();
                let bottom = screen.visibleFrame().max().y;
                converter
                    .convert_rect(NSRect::new(
                        NSPoint::new(frame.origin.x, bottom),
                        NSSize::new(frame.size.width, frame.max().y - bottom),
                    ))
                    .map(|band| (id, band))
            })
            .collect();
        Some(Self {
            application: NSWorkspace::sharedWorkspace().frontmostApplication(),
            active_display: displays.iter().find(|d| d.is_active_context).map(|d| d.screen_id),
            screen_height,
            bands,
        })
    }

    fn measure(&self) -> NativeMenus {
        let bands: Vec<_> = self.bands.iter().map(|(_, band)| *band).collect();
        let items =
            native_menu_item_frames(CoordinateConverter::from_height(self.screen_height), &bands);
        let widths = if objc2::available!(macos = 27.0) {
            self.bands
                .iter()
                .filter(|(_, band)| band.size.height >= 20.0)
                .filter_map(|(id, band)| {
                    let application = super::notch::menu_application_for_band(*band)?;
                    let width =
                        super::notch::menu_width_for_band(application.processIdentifier(), *band);
                    Some((*id, NativeMenuWidth { application, width }))
                })
                .collect()
        } else if let Some(application) =
            self.application.as_ref().filter(|app| !app.isTerminated())
        {
            let width = super::notch::menu_width_for_pid(application.processIdentifier());
            self.bands
                .iter()
                .map(|(id, _)| {
                    (*id, NativeMenuWidth {
                        application: application.clone(),
                        width,
                    })
                })
                .collect()
        } else {
            HashMap::new()
        };
        NativeMenus { items, widths }
    }
}

struct NativeMenuWidth {
    application: Retained<NSRunningApplication>,
    width: Option<f64>,
}

struct NativeMenus {
    items: Option<Vec<NSRect>>,
    widths: HashMap<ScreenId, NativeMenuWidth>,
}

enum MenuWidthRead {
    Pending,
    Missing,
    Measured,
}

#[derive(Default)]
struct MenuPlacementGrace {
    first_missing_width: Option<Instant>,
}

impl MenuPlacementGrace {
    fn allows_reuse(&mut self, same_bands: bool, width: MenuWidthRead, now: Instant) -> bool {
        if !same_bands || matches!(width, MenuWidthRead::Measured) {
            self.first_missing_width = None;
            return false;
        }
        if matches!(width, MenuWidthRead::Missing) {
            self.first_missing_width.get_or_insert(now);
        }
        self.first_missing_width
            .is_none_or(|missing| now.duration_since(missing) < MENU_PLACEMENT_GRACE)
    }
}

#[derive(Default)]
struct MenuMeasurements {
    reading: Option<(
        Option<MenuGeometrySource>,
        tokio::sync::oneshot::Receiver<NativeMenus>,
    )>,
    latest: Option<(MenuGeometrySource, NativeMenus)>,
}

impl MenuMeasurements {
    fn ready(&self) -> bool { self.reading.as_ref().is_some_and(|(_, rx)| !rx.is_empty()) }

    fn invalidate(&mut self) {
        self.latest = None;
        if let Some((source, _)) = &mut self.reading {
            *source = None;
        }
    }

    fn update(
        &mut self,
        source: &MenuGeometrySource,
        start: impl FnOnce() -> tokio::sync::oneshot::Receiver<NativeMenus>,
    ) -> Option<&NativeMenus> {
        use tokio::sync::oneshot::error::TryRecvError;

        match self.reading.as_mut().map(|(_, rx)| rx.try_recv()) {
            Some(Ok(menus)) => {
                if let Some((Some(measured), _)) = self.reading.take()
                    && measured == *source
                {
                    self.latest = Some((measured, menus));
                    return self.latest.as_ref().map(|(_, menus)| menus);
                }
            }
            Some(Err(TryRecvError::Closed)) => self.reading = None,
            Some(Err(TryRecvError::Empty)) | None => {}
        }
        if self.reading.is_none() {
            self.reading = Some((Some(source.clone()), start()));
        }
        self.latest.as_ref().filter(|(key, _)| key == source).map(|(_, menus)| menus)
    }
}

#[derive(Default)]
pub(super) struct DisplayPanels {
    displays: HashMap<ScreenId, DisplayPresentation>,
    generation: u64,
    measurements: MenuMeasurements,
}
impl DisplayPanels {
    pub(super) fn invalidate_controls(&mut self) { self.generation += 1; }

    pub(super) fn is_empty(&self) -> bool { self.displays.is_empty() }

    pub(super) fn measurement_ready(&self) -> bool { self.measurements.ready() }

    pub(super) fn clear(&mut self) {
        self.displays.clear();
        self.measurements.invalidate();
    }

    pub(super) fn update(
        &mut self,
        displays: &[DisplayWorkspaces],
        settings: &MenuBarSettings,
        mode: bool,
        parent: &Rc<MenuActionHandler>,
        hotkeys: &[(Hotkey, WmCommand)],
        folder: &Path,
        item: &StatusItem,
        mtm: MainThreadMarker,
    ) {
        self.displays.retain(|id, _| {
            let keep = displays.iter().any(|display| display.screen_id == *id);
            if !keep { tracing::debug!(screen = ?id, display_count = displays.len(), "Wm display panels removed"); }
            keep
        });
        let unlocked = super::notch::session_unlocked();
        if !unlocked || displays.is_empty() {
            self.measurements.invalidate();
        }
        if super::drag::busy() {
            for display in displays {
                for workspace in &display.workspaces {
                    let columns = workspace
                        .columns
                        .iter()
                        .map(|column| super::drag::ColumnIdentity {
                            id: column.id,
                            members: column.members.clone(),
                        })
                        .collect::<Vec<_>>();
                    super::drag::invalidate_if_changed(
                        display.space,
                        workspace.key,
                        if workspace.is_active { &columns } else { &[] },
                    );
                }
                if let Some(entry) = self.displays.get(&display.screen_id) {
                    if unlocked && entry.space == display.space {
                        entry.panel.strip.set_mode(mode);
                    } else {
                        entry.panel.hide();
                    }
                }
            }
            return;
        }

        let native = item.ns_status_item();
        let retiring_native = native.isVisible() || native.length() != 0.0;
        if native.isVisible() {
            native.setVisible(false);
        }
        if native.length() != 0.0 {
            native.setLength(0.0);
        }
        let screens = NSScreen::screens(mtm);
        let generation = self.generation;
        let mut menus = None;
        let mut same_bands = false;
        if unlocked
            && !displays.is_empty()
            && let Some(source) = MenuGeometrySource::current(&screens, displays)
        {
            same_bands = self.measurements.latest.as_ref().is_some_and(|(old, _)| {
                old.screen_height == source.screen_height && old.bands == source.bands
            });
            menus = self.measurements.update(&source, || {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let work = (source.clone(), tx, parent.action_tx.clone());
                queue::global(QoS::UserInitiated).unwrap().after_f_s(
                    Time::NOW,
                    work,
                    |(source, tx, wake)| {
                        let menus = objc2::rc::autoreleasepool(|_| source.measure());
                        if tx.send(menus).is_ok() {
                            let _ = wake.send(super::MenuAction::MenuGeometryReady);
                        }
                    },
                );
                rx
            });
        }
        let now = Instant::now();
        let items = menus.and_then(|menus| menus.items.as_deref());
        for display in displays {
            let Some(screen) =
                screens.iter().find(|screen| screen.get_number() == Ok(display.screen_id))
            else {
                continue;
            };
            let signature = display
                .workspaces
                .iter()
                .map(|w| {
                    (
                        w.id.clone(),
                        w.index,
                        w.name.clone(),
                        w.layout_mode.clone(),
                        w.is_active,
                    )
                })
                .collect::<Vec<_>>();
            let entry =
                self.displays.entry(display.screen_id).or_insert_with(|| DisplayPresentation {
                    space: display.space,
                    controls: Controls::new(display, parent, hotkeys, folder, mtm),
                    signature: signature.clone(),
                    activated: display.space_is_activated,
                    generation,
                    panel: Panel::new(mtm),
                    intervals: [None, None],
                    menu_widths: MenuWidthSnapshots::default(),
                    placement_grace: MenuPlacementGrace::default(),
                });
            let same_space = entry.space == display.space;
            if !super::drag::busy()
                && !entry.controls.handler.tracking.get()
                && (entry.space != display.space
                    || entry.signature != signature
                    || entry.activated != display.space_is_activated
                    || entry.generation != generation)
            {
                entry.controls = Controls::new(display, parent, hotkeys, folder, mtm);
                entry.space = display.space;
                entry.signature = signature;
                entry.activated = display.space_is_activated;
                entry.generation = generation;
            }
            let workspaces = workspace_windows(display, settings);
            let notch = super::notch::area_for(display, &screen);
            let frame = screen.frame();
            let visible = screen.visibleFrame();
            let band_height =
                frame.origin.y + frame.size.height - visible.origin.y - visible.size.height;
            let eligible = unlocked && !retiring_native && band_height >= 20.0;
            if !same_bands {
                entry.menu_widths.clear();
            }
            entry
                .menu_widths
                .entries
                .retain(|_, snapshot| !snapshot.application.isTerminated());
            let width = menus
                .and_then(|menus| menus.widths.get(&display.screen_id))
                .filter(|width| !width.application.isTerminated());
            let native_menu_width = width.and_then(|width| {
                let application = &width.application;
                entry.menu_widths.resolve(
                    application.processIdentifier(),
                    application,
                    width.width,
                    now,
                )
            });
            let width_read = match (menus, width.and_then(|width| width.width)) {
                (None, _) => MenuWidthRead::Pending,
                (Some(_), None) => MenuWidthRead::Missing,
                (Some(_), Some(_)) => MenuWidthRead::Measured,
            };
            let keep_intervals =
                entry.placement_grace.allows_reuse(same_bands && same_space, width_read, now);
            let domains = [
                right_menu_domain(
                    frame,
                    visible,
                    notch.as_ref().map(|_| screen.auxiliaryTopRightArea()),
                    native_menu_width,
                ),
                notch.and_then(|area| {
                    native_menu_width
                        .and_then(|width| super::notch::left_menu_domain(area.left, width))
                }),
            ];
            let can_reuse = eligible && keep_intervals;
            if !(can_reuse && menus.is_none()) {
                let previous = if can_reuse && native_menu_width.is_none() {
                    entry.intervals
                } else {
                    [None, None]
                };
                entry.intervals = items.filter(|_| eligible).map_or([None, None], |items| {
                    std::array::from_fn(|index| {
                        resolve_menu_interval(frame, domains[index], items, previous[index])
                    })
                });
            }
            let choice = choose_placement(
                entry.intervals,
                viewport_width(display, settings, StripPresentation::Combined),
                viewport_width(display, settings, StripPresentation::WorkspaceOverview),
                viewport_width(display, settings, StripPresentation::WindowPicker),
            );
            if let Some((presentation, frame)) = choice {
                entry.panel.project(
                    &workspaces,
                    settings.group_app_icons,
                    presentation,
                    &entry.controls,
                );
                entry.panel.show(frame, mode);
            } else {
                entry.panel.hide();
            }
        }
    }
}

fn right_menu_domain(
    screen: NSRect,
    visible: NSRect,
    notch: Option<NSRect>,
    native_menu_width: Option<f64>,
) -> Option<NSRect> {
    if let Some(area) = notch {
        return Some(area);
    }
    let menu_width = native_menu_width?;
    let band = screen.origin.y + screen.size.height - visible.origin.y - visible.size.height;
    if !menu_width.is_finite()
        || menu_width < 0.0
        || menu_width + 8.0 >= screen.size.width
        || !band.is_finite()
        || band < 20.0
    {
        return None;
    }
    Some(NSRect::new(
        NSPoint::new(
            screen.origin.x + menu_width + 8.0,
            screen.origin.y + screen.size.height - band,
        ),
        NSSize::new(screen.size.width - menu_width - 8.0, band),
    ))
}

fn choose_placement(
    intervals: [Option<NSRect>; 2],
    combined_width: f64,
    overview_width: f64,
    picker_width: f64,
) -> Option<(StripPresentation, NSRect)> {
    let presentations = [
        (StripPresentation::Combined, combined_width),
        (StripPresentation::WorkspaceOverview, overview_width),
        (StripPresentation::WindowPicker, picker_width),
    ];
    intervals.into_iter().flatten().find_map(|interval| {
        presentations.into_iter().find_map(|(presentation, width)| {
            fit_right(interval, width).map(|frame| (presentation, frame))
        })
    })
}

fn native_menu_item_frames(
    converter: CoordinateConverter,
    bands: &[NSRect],
) -> Option<Vec<NSRect>> {
    if objc2::available!(macos = 27.0) {
        return super::notch::hosted_menu_item_frames(bands)?
            .into_iter()
            .map(|frame| converter.convert_rect(frame))
            .collect();
    }
    let windows = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    )?;
    let windows: CFRetained<CFArray<CFDictionary<CFString, CFType>>> =
        unsafe { CFRetained::cast_unchecked(windows) };
    Some(
        windows
            .iter()
            .filter_map(|window| converter.convert_rect(status_window_frame(&window)?))
            .collect(),
    )
}

fn status_window_frame(window: &CFDictionary<CFString, CFType>) -> Option<NSRect> {
    let number = |key: &CFString| window.get(key)?.downcast::<CFNumber>().ok()?.as_i64();
    if number(unsafe { kCGWindowLayer })? != 25
        || number(unsafe { kCGWindowOwnerPID })? == i64::from(super::own_pid())
    {
        return None;
    }
    let bounds = window.get(unsafe { kCGWindowBounds })?.downcast::<CFDictionary>().ok()?;
    let mut frame = NSRect::ZERO;
    unsafe { CGRectMakeWithDictionaryRepresentation(Some(&bounds), &mut frame) }.then_some(frame)
}

fn free_menu_interval(screen: NSRect, domain: NSRect, items: &[NSRect]) -> Option<NSRect> {
    let band_top = domain.origin.y + domain.size.height;
    let mut measured = false;
    let occupied = items
        .iter()
        .filter(|rect| {
            (rect.size.height - domain.size.height).abs() <= 2.0
                && (rect.origin.y - domain.origin.y).abs() <= 2.0
                && rect.origin.x >= screen.origin.x - 2.0
                && rect.origin.x + rect.size.width <= screen.origin.x + screen.size.width + 2.0
                && rect.size.width > 0.0
        })
        .filter_map(|rect| {
            measured = true;
            (rect.origin.x + rect.size.width > domain.origin.x).then_some(rect.origin.x)
        })
        .reduce(f64::min);
    let domain_right = domain.origin.x + domain.size.width;
    let right = occupied.unwrap_or(domain_right).min(domain_right) - 8.0;
    (measured && right > domain.origin.x).then_some(NSRect::new(
        domain.origin,
        NSSize::new(right - domain.origin.x, band_top - domain.origin.y),
    ))
}

fn resolve_menu_interval(
    screen: NSRect,
    domain: Option<NSRect>,
    items: &[NSRect],
    previous: Option<NSRect>,
) -> Option<NSRect> {
    if let Some(domain) = domain {
        return free_menu_interval(screen, domain, items);
    }
    let previous = previous?;
    let band = NSRect::new(
        previous.origin,
        NSSize::new(screen.max().x - previous.origin.x, previous.size.height),
    );
    let mut interval = free_menu_interval(screen, band, items)?;
    interval.size.width = interval.size.width.min(previous.size.width);
    Some(interval)
}

fn fit_right(interval: NSRect, width: f64) -> Option<NSRect> {
    (width.is_finite() && width > 0.0 && width <= interval.size.width).then_some(NSRect::new(
        NSPoint::new(
            interval.origin.x + interval.size.width - width,
            interval.origin.y + (interval.size.height - super::window_list::CAPSULE_HEIGHT) / 2.0,
        ),
        NSSize::new(width, super::window_list::CAPSULE_HEIGHT),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::menu_bar::window_list::WINDOW_PICKER_VIEWPORT_WIDTH as PICKER_WIDTH;

    #[test]
    fn menu_bar_placement_keeps_a_verified_interval_while_the_menu_width_is_unavailable() {
        let screen = NSRect::new(NSPoint::ZERO, NSSize::new(1920.0, 1080.0));
        let previous = NSRect::new(NSPoint::new(400.0, 1049.0), NSSize::new(1000.0, 31.0));
        let status = |x| NSRect::new(NSPoint::new(x, 1049.0), NSSize::new(24.0, 31.0));

        assert_eq!(
            resolve_menu_interval(screen, None, &[status(1408.0)], Some(previous)),
            Some(previous),
        );
        assert_eq!(
            resolve_menu_interval(screen, None, &[status(1308.0)], Some(previous)),
            Some(NSRect::new(previous.origin, NSSize::new(900.0, 31.0))),
        );
        assert_eq!(
            resolve_menu_interval(screen, None, &[status(1508.0)], Some(previous)),
            Some(previous),
        );
        assert_eq!(resolve_menu_interval(screen, None, &[], Some(previous)), None);

        let measured_domain = NSRect::new(NSPoint::new(1416.0, 1049.0), NSSize::new(504.0, 31.0));
        assert_eq!(
            resolve_menu_interval(screen, Some(measured_domain), &[status(1408.0)], Some(previous)),
            None,
        );
    }

    #[test]
    fn menu_bar_placement_expires_a_run_of_missing_width_reads() {
        use MenuWidthRead::{Measured, Missing, Pending};

        let mut grace = MenuPlacementGrace::default();
        let start = Instant::now();
        let time = |ms| start + Duration::from_millis(ms);

        assert!(grace.allows_reuse(true, Pending, start));
        assert!(grace.allows_reuse(true, Missing, time(100)));
        assert!(grace.allows_reuse(true, Missing, time(350)));
        assert!(grace.allows_reuse(true, Pending, time(599)));
        assert!(!grace.allows_reuse(true, Missing, time(600)));
        assert!(!grace.allows_reuse(true, Pending, time(650)));
        assert!(!grace.allows_reuse(true, Measured, time(700)));
        assert!(grace.allows_reuse(true, Missing, time(800)));
        assert!(!grace.allows_reuse(false, Missing, time(900)));
    }

    fn geometry_source(screen_height: f64) -> MenuGeometrySource {
        MenuGeometrySource {
            application: None,
            active_display: None,
            screen_height,
            bands: vec![],
        }
    }

    fn measured_menus(width: f64) -> NativeMenus {
        NativeMenus {
            items: Some(vec![NSRect::new(NSPoint::ZERO, NSSize::new(width, 30.0))]),
            widths: HashMap::new(),
        }
    }

    #[test]
    fn native_menu_reads_coalesce_and_discard_results_for_a_previous_display() {
        let mut measurements = MenuMeasurements::default();
        let first = geometry_source(900.0);
        let current = geometry_source(1200.0);
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        assert!(measurements.update(&first, || first_rx).is_none());
        for height in [1000.0, 1100.0, current.screen_height] {
            assert!(
                measurements
                    .update(&geometry_source(height), || panic!("overlapping AX read"))
                    .is_none()
            );
        }
        assert!(!measurements.ready());
        assert!(first_tx.send(measured_menus(200.0)).is_ok());
        assert!(measurements.ready());
        let (current_tx, current_rx) = tokio::sync::oneshot::channel();
        assert!(measurements.update(&current, || current_rx).is_none());
        assert!(!measurements.ready());
        assert!(current_tx.send(measured_menus(400.0)).is_ok());
        let menus = measurements
            .update(&current, || panic!("completion started a polling loop"))
            .unwrap();
        assert_eq!(menus.items, measured_menus(400.0).items);
        assert!(!measurements.ready());
        let (_refresh_tx, refresh_rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            measurements.update(&current, || refresh_rx).unwrap().items,
            measured_menus(400.0).items
        );
        assert!(!measurements.ready());
    }

    #[test]
    fn native_menu_reads_recover_after_a_dropped_sender_and_ignore_pre_lock_geometry() {
        let mut measurements = MenuMeasurements::default();
        let source = geometry_source(900.0);
        let (dropped, closed) = tokio::sync::oneshot::channel();
        drop(dropped);
        assert!(measurements.update(&source, || closed).is_none());
        let (before_lock, before_lock_rx) = tokio::sync::oneshot::channel();
        assert!(measurements.update(&source, || before_lock_rx).is_none());
        measurements.invalidate();
        assert!(measurements.update(&source, || panic!("overlapping AX read")).is_none());
        assert!(before_lock.send(measured_menus(200.0)).is_ok());
        let (after_unlock, after_unlock_rx) = tokio::sync::oneshot::channel();
        assert!(measurements.update(&source, || after_unlock_rx).is_none());
        assert!(after_unlock.send(measured_menus(400.0)).is_ok());
        assert_eq!(
            measurements.update(&source, || unreachable!()).unwrap().items,
            measured_menus(400.0).items
        );
    }

    #[test]
    fn legacy_menu_bar_reserves_only_other_processes_status_windows() {
        let screen = NSRect::new(NSPoint::ZERO, NSSize::new(1800.0, 1169.0));
        let domain = NSRect::new(NSPoint::new(1010.0, 1131.0), NSSize::new(790.0, 38.0));
        let bounds = objc2_core_graphics::CGRectCreateDictionaryRepresentation(NSRect::new(
            NSPoint::new(1650.0, 0.0),
            NSSize::new(38.0, 38.0),
        ));
        let converter = CoordinateConverter::from_height(screen.size.height);
        let interval = |pid, layer| {
            let pid = CFNumber::new_i32(pid);
            let layer = CFNumber::new_i32(layer);
            let info = CFDictionary::<CFString, CFType>::from_slices(
                &unsafe { [kCGWindowOwnerPID, kCGWindowLayer, kCGWindowBounds] },
                &[pid.as_ref(), layer.as_ref(), bounds.as_ref()],
            );
            let item = converter.convert_rect(status_window_frame(&info)?)?;
            free_menu_interval(screen, domain, &[item])
        };
        assert_eq!(interval(-1, 25).unwrap().max().x, 1642.0);
        assert!(interval(super::super::own_pid(), 25).is_none());
        assert!(interval(-1, 24).is_none());
    }

    #[test]
    fn menu_bar_single_strip_keeps_the_right_anchor_when_it_compacts() {
        let right = NSRect::new(NSPoint::new(1600.0, -64.0), NSSize::new(400.0, 64.0));
        let left = NSRect::new(NSPoint::new(1108.0, -64.0), NSSize::new(484.0, 64.0));
        let (presentation, frame) =
            choose_placement([Some(right), Some(left)], 300.0, 100.0, PICKER_WIDTH).unwrap();
        assert!(presentation == StripPresentation::Combined);
        assert_eq!(frame.origin, NSPoint::new(1700.0, -45.0));
        assert_eq!(frame.size, NSSize::new(300.0, 26.0));
        let (presentation, frame) =
            choose_placement([Some(right), Some(left)], 484.0, 100.0, PICKER_WIDTH).unwrap();
        assert!(presentation == StripPresentation::WorkspaceOverview);
        assert_eq!(frame.origin.x + frame.size.width, 2000.0);
        let (presentation, frame) =
            choose_placement([Some(right), Some(left)], 484.0, 401.0, PICKER_WIDTH).unwrap();
        assert!(presentation == StripPresentation::WindowPicker);
        assert_eq!(frame.size.width, PICKER_WIDTH);
        assert_eq!(frame.origin.x + frame.size.width, 2000.0);
    }

    #[test]
    fn menu_bar_single_strip_uses_left_only_when_no_right_control_fits() {
        let right = NSRect::new(NSPoint::new(1600.0, -64.0), NSSize::new(20.0, 64.0));
        let left = NSRect::new(NSPoint::new(1108.0, -64.0), NSSize::new(200.0, 64.0));
        let (presentation, frame) =
            choose_placement([Some(right), Some(left)], 200.0, 101.0, PICKER_WIDTH).unwrap();
        assert!(presentation == StripPresentation::Combined);
        assert_eq!(frame.origin.x, 1108.0);
        let (presentation, frame) =
            choose_placement([Some(right), Some(left)], 300.0, 101.0, PICKER_WIDTH).unwrap();
        assert!(presentation == StripPresentation::WorkspaceOverview);
        assert_eq!(frame.origin.x, 1207.0);
        let (presentation, frame) =
            choose_placement([Some(right), Some(left)], 300.0, 201.0, PICKER_WIDTH).unwrap();
        assert!(presentation == StripPresentation::WindowPicker);
        assert_eq!(frame.origin.x + frame.size.width, 1308.0);
        assert!(choose_placement([None, None], 100.0, 50.0, PICKER_WIDTH).is_none());
        assert!(choose_placement([Some(right), None], f64::NAN, 101.0, PICKER_WIDTH).is_none());
    }

    #[test]
    fn menu_bar_left_fallback_preserves_menu_notch_and_native_item_gutters() {
        let screen = NSRect::new(NSPoint::new(400.0, -1169.0), NSSize::new(2400.0, 1169.0));
        let left = NSRect::new(NSPoint::new(400.0, -64.0), NSSize::new(1200.0, 64.0));
        let domain = super::super::notch::left_menu_domain(left, 700.0).unwrap();
        let mut windows = [NSRect::new(
            NSPoint::new(2100.0, -64.0),
            NSSize::new(38.0, 64.0),
        )];
        let interval = free_menu_interval(screen, domain, &windows).unwrap();
        let (_, frame) =
            choose_placement([None, Some(interval)], 300.0, 100.0, PICKER_WIDTH).unwrap();
        assert_eq!(frame.origin.x + frame.size.width, 1592.0);
        assert!(frame.origin.x >= 1108.0);
        windows[0].origin.x = 1500.0;
        let interval = free_menu_interval(screen, domain, &windows).unwrap();
        let (_, frame) =
            choose_placement([None, Some(interval)], 300.0, 100.0, PICKER_WIDTH).unwrap();
        assert_eq!(frame.origin.x + frame.size.width, 1492.0);
        windows[0].origin.x = 1100.0;
        assert!(free_menu_interval(screen, domain, &windows).is_none());
        assert!(free_menu_interval(screen, domain, &[]).is_none());
    }

    #[test]
    fn menu_bar_recent_menu_widths_survive_alternating_app_measurement_failures() {
        let start = Instant::now();
        let mut widths = MenuWidthSnapshots::default();
        assert_eq!(widths.resolve(10, &1, Some(374.0), start), Some(374.0));
        assert_eq!(
            widths.resolve(20, &2, Some(628.0), start + Duration::from_millis(100)),
            Some(628.0)
        );
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(200)),
            Some(374.0)
        );
        assert_eq!(
            widths.resolve(20, &2, None, start + Duration::from_millis(300)),
            Some(628.0)
        );
        assert_eq!(
            widths.resolve(30, &3, None, start + Duration::from_millis(350)),
            None
        );
        assert_eq!(
            widths.resolve(10, &99, None, start + Duration::from_millis(400)),
            None
        );
    }

    #[test]
    fn menu_bar_recent_menu_width_known_app_return_starts_failure_grace() {
        let start = Instant::now();
        let mut widths = MenuWidthSnapshots::default();
        widths.resolve(20, &2, Some(628.0), start);
        widths.resolve(10, &1, Some(374.0), start + Duration::from_millis(400));
        assert_eq!(
            widths.resolve(20, &2, None, start + Duration::from_millis(525)),
            Some(628.0)
        );
        assert_eq!(
            widths.resolve(20, &2, None, start + Duration::from_millis(615)),
            Some(628.0)
        );
        assert_eq!(
            widths.resolve(20, &2, Some(628.0), start + Duration::from_millis(780)),
            Some(628.0)
        );
    }

    #[test]
    fn menu_bar_recent_menu_width_failures_do_not_extend_expiry() {
        let start = Instant::now();
        let mut widths = MenuWidthSnapshots::default();
        widths.resolve(10, &1, Some(374.0), start);
        for millis in [250, 400, 499] {
            assert_eq!(
                widths.resolve(10, &1, None, start + Duration::from_millis(millis)),
                Some(374.0)
            );
        }
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(500)),
            None
        );
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(550)),
            None
        );
        assert_eq!(
            widths.resolve(10, &1, Some(410.0), start + Duration::from_millis(600)),
            Some(410.0)
        );
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(1000)),
            Some(410.0)
        );
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(1249)),
            Some(410.0)
        );
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(1250)),
            None
        );
    }

    #[test]
    fn menu_bar_recent_menu_width_app_switches_do_not_reset_expired_failure_grace() {
        let start = Instant::now();
        let mut widths = MenuWidthSnapshots::default();
        widths.resolve(10, &1, Some(374.0), start);
        widths.resolve(20, &2, Some(628.0), start + Duration::from_millis(100));
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(525)),
            Some(374.0)
        );
        widths.resolve(20, &2, Some(628.0), start + Duration::from_millis(600));
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(774)),
            Some(374.0)
        );
        assert_eq!(
            widths.resolve(20, &2, None, start + Duration::from_millis(775)),
            Some(628.0)
        );
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(775)),
            None
        );
        widths.resolve(20, &2, Some(628.0), start + Duration::from_millis(800));
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(900)),
            None
        );
        widths.resolve(10, &1, Some(410.0), start + Duration::from_millis(1000));
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(1500)),
            Some(410.0)
        );
    }

    #[test]
    fn menu_bar_recent_menu_width_fresh_no_fit_overrides_fallback_and_clear_forgets_apps() {
        let start = Instant::now();
        let mut widths = MenuWidthSnapshots::default();
        let left = NSRect::new(NSPoint::ZERO, NSSize::new(899.0, 43.0));
        let measured = widths.resolve(10, &1, Some(374.0), start).unwrap();
        assert!(
            super::super::notch::left_menu_domain(left, measured)
                .and_then(|domain| fit_right(domain, 190.0))
                .is_some()
        );
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(50)),
            Some(374.0)
        );
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(300)),
            None
        );
        let measured =
            widths.resolve(10, &1, Some(890.0), start + Duration::from_millis(400)).unwrap();
        assert!(
            super::super::notch::left_menu_domain(left, measured)
                .and_then(|domain| fit_right(domain, 38.0))
                .is_none()
        );
        widths.resolve(20, &2, Some(628.0), start + Duration::from_millis(450));
        widths.clear();
        assert_eq!(
            widths.resolve(10, &1, None, start + Duration::from_millis(500)),
            None
        );
        assert_eq!(
            widths.resolve(20, &2, None, start + Duration::from_millis(500)),
            None
        );
    }

    #[test]
    fn menu_bar_external_domain_uses_native_menu_prefix_without_a_managed_main_window() {
        let screen = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(2560.0, 1440.0));
        let visible = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(2560.0, 1409.0));
        let measured_native_menu = 420.0;
        let domain = right_menu_domain(screen, visible, None, Some(measured_native_menu)).unwrap();
        assert_eq!(domain.origin, NSPoint::new(428.0, 1409.0));
        let microphone = NSRect::new(NSPoint::new(2018.0, 1410.0), NSSize::new(48.0, 30.0));
        let panel =
            fit_right(free_menu_interval(screen, domain, &[microphone]).unwrap(), 258.0).unwrap();
        assert_eq!(panel.origin.x + panel.size.width, 2010.0);
        assert!(panel.origin.x > measured_native_menu);
        assert!(right_menu_domain(screen, visible, None, None).is_none());
    }

    #[test]
    fn menu_bar_panels_use_each_displays_free_interval_before_native_items() {
        let external = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(2560.0, 1440.0));
        let builtin = NSRect::new(NSPoint::new(416.0, -1169.0), NSSize::new(1800.0, 1169.0));
        let external_domain = NSRect::new(NSPoint::new(600.0, 1409.0), NSSize::new(1960.0, 31.0));
        let builtin_domain = NSRect::new(NSPoint::new(1426.0, -38.0), NSSize::new(790.0, 38.0));
        let mut windows = vec![
            NSRect::new(NSPoint::new(2061.0, 1410.0), NSSize::new(38.0, 30.0)),
            NSRect::new(NSPoint::new(1719.0, -39.0), NSSize::new(38.0, 39.0)),
        ];
        let ext = fit_right(
            free_menu_interval(external, external_domain, &windows).unwrap(),
            258.0,
        )
        .unwrap();
        let internal = fit_right(
            free_menu_interval(builtin, builtin_domain, &windows).unwrap(),
            114.0,
        )
        .unwrap();
        assert_eq!(ext.origin.x + ext.size.width, 2053.0);
        assert_eq!(internal.origin.x + internal.size.width, 1711.0);
        assert!(internal.origin.x + internal.size.width < windows[1].origin.x);
        let same = internal;
        let wider = fit_right(
            free_menu_interval(external, external_domain, &windows).unwrap(),
            500.0,
        )
        .unwrap();
        assert_eq!(wider.origin.x + wider.size.width, ext.origin.x + ext.size.width);
        assert_eq!(
            fit_right(
                free_menu_interval(builtin, builtin_domain, &windows).unwrap(),
                114.0
            )
            .unwrap(),
            same
        );
        windows[1].origin.x = 1660.0;
        let moved = fit_right(
            free_menu_interval(builtin, builtin_domain, &windows).unwrap(),
            114.0,
        )
        .unwrap();
        assert_eq!(moved.origin.x + moved.size.width, 1652.0);
        assert!(
            fit_right(
                free_menu_interval(builtin, builtin_domain, &windows).unwrap(),
                700.0
            )
            .is_none()
        );
        assert!(free_menu_interval(builtin, builtin_domain, &[]).is_none());
    }
    #[test]
    fn menu_bar_placement_ignores_status_items_wholly_before_the_domain() {
        let screen = NSRect::new(NSPoint::ZERO, NSSize::new(1800.0, 1169.0));
        let right = NSRect::new(NSPoint::new(1010.0, 1131.0), NSSize::new(790.0, 38.0));
        let left = NSRect::new(NSPoint::new(400.0, 1131.0), NSSize::new(400.0, 38.0));
        let mut windows = vec![NSRect::new(
            NSPoint::new(650.0, 1131.0),
            NSSize::new(38.0, 38.0),
        )];
        let interval = free_menu_interval(screen, right, &windows).unwrap();
        assert_eq!(interval.origin, right.origin);
        assert_eq!(interval.size, NSSize::new(782.0, 38.0));
        windows.push(NSRect::new(
            NSPoint::new(1650.0, 1131.0),
            NSSize::new(38.0, 38.0),
        ));
        let interval = free_menu_interval(screen, right, &windows).unwrap();
        assert_eq!(interval.size, NSSize::new(632.0, 38.0));
        let (presentation, frame) = choose_placement(
            [Some(interval), free_menu_interval(screen, left, &windows)],
            300.0,
            100.0,
            PICKER_WIDTH,
        )
        .unwrap();
        assert!(presentation == StripPresentation::Combined);
        assert_eq!(frame.origin.x, 1342.0);
        assert_eq!(frame.origin.x + frame.size.width, 1642.0);
    }

    #[test]
    fn menu_bar_placement_preserves_native_boundary_collisions_and_measurement_requirements() {
        let screen = NSRect::new(NSPoint::ZERO, NSSize::new(1800.0, 1169.0));
        let domain = NSRect::new(NSPoint::new(1010.0, 1131.0), NSSize::new(790.0, 38.0));
        let mut windows = [NSRect::new(
            NSPoint::new(1000.0, 1131.0),
            NSSize::new(38.0, 38.0),
        )];
        assert!(
            free_menu_interval(screen, domain, &windows).is_none(),
            "a native item straddling the domain start still blocks placement"
        );
        windows[0].origin.x = 972.0;
        let interval = free_menu_interval(screen, domain, &windows).unwrap();
        assert_eq!(
            interval.size,
            NSSize::new(782.0, 38.0),
            "an item ending at the domain start cannot occupy its interior"
        );
        windows[0].origin.x = 1762.0;
        let interval = free_menu_interval(screen, domain, &windows).unwrap();
        assert_eq!(
            interval.origin.x + interval.size.width,
            1754.0,
            "items at the screen edge retain the native-item gutter"
        );
        assert!(free_menu_interval(screen, domain, &[]).is_none());
    }
}
