// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2_core_foundation::CGRect;
use tracing::trace;
use wm_protocol::StackInfo;

use super::replay::Record;
use super::{AppState, Event, WorkspaceSwitchOrigin, WorkspaceSwitchState};
use crate::actor;
use crate::actor::app::{AppThreadHandle, WindowId, WindowInventoryToken, pid_t};
use crate::actor::reactor::Reactor;
use crate::actor::reactor::animation::AnimationManager;
use crate::actor::spaces::ForwardedSpaceState;
use crate::actor::{input, menu_bar, raise_manager, stack_line, window_notify, wm_controller};
use crate::common::collections::{HashMap, HashSet};
use crate::common::config::{DragDropSettings, LayoutMode};
use crate::layout_engine::{Direction, LayoutEngine};
use crate::model::broadcast::{BroadcastEvent, BroadcastSender, protocol_workspace_id};
use crate::sys::screen::SpaceId;

/// Manages application state and rules
pub struct AppManager {
    pub apps: HashMap<pid_t, AppState>,
}

impl AppManager {
    pub fn new() -> Self { AppManager { apps: HashMap::default() } }

    pub fn reject_duplicate(&self, pid: pid_t, handle: &AppThreadHandle) -> bool {
        let Some(existing) = self.apps.get(&pid) else {
            return false;
        };
        tracing::error!(pid, "Duplicate app actor registration; retaining original actor");
        if !existing.handle.same_actor(handle) {
            _ = handle.send(crate::actor::app::Request::Terminate);
        }
        true
    }
}

/// Manages drag operations and window swapping
pub struct DragManager {
    pub actor: crate::actor::drag::DragActor,
    pub native_motion_active: Arc<AtomicBool>,
    pub externally_controlled_window: Option<WindowId>,
    pub(super) preview: Option<crate::ui::drag_preview::DragPreview>,
    pub(super) preview_enabled: bool,
    pub(super) preview_suppressed: bool,
    pub(super) haptics_enabled: bool,
}

impl DragManager {
    pub fn sync_motion_gate(&self) {
        let active = self.actor.is_active()
            && matches!(
                self.actor.kind(),
                Some(
                    crate::actor::drag::DragKind::NativeMove
                        | crate::actor::drag::DragKind::NativeResize
                )
            );
        self.native_motion_active.store(active, Ordering::Release);
    }

    /// A window leaving Wm's control can no longer be dragged by it.
    pub fn forget_window(&mut self, wid: WindowId) {
        if self.actor.window_removed(wid) && self.externally_controlled_window == Some(wid) {
            self.externally_controlled_window = None;
        }
        self.sync_motion_gate();
        self.sync_preview();
    }

    pub fn reset(&mut self) {
        self.actor.cancel();
        self.sync_motion_gate();
        self.release_preview();
        self.externally_controlled_window = None;
    }

    pub fn update_config(&mut self, config: DragDropSettings) {
        self.haptics_enabled = config.haptics_enabled;
        self.actor.update_config(config);
        self.preview_enabled = config.enabled && config.preview;
        if !config.enabled || !config.preview {
            self.release_preview();
        }
        if !config.enabled {
            self.externally_controlled_window = None;
        }
        self.sync_preview();
    }

    pub fn sync_preview(&mut self) {
        if cfg!(test) {
            return;
        }
        let Some(target) = self
            .actor
            .preview_target()
            .filter(|_| self.preview_enabled && !self.preview_suppressed)
        else {
            self.hide_preview();
            return;
        };
        let result = if let Some(preview) = &mut self.preview {
            preview.show(target)
        } else {
            crate::ui::drag_preview::DragPreview::new(target).and_then(|mut preview| {
                if let crate::actor::drag::PreviewAnchor::Display(space) = target.anchor {
                    crate::sys::window_server::move_window_to_space(preview.window_id(), space)
                        .map_err(cgs::compositor::CgsWindowError::Property)?;
                }
                preview.show(target)?;
                self.preview = Some(preview);
                Ok(())
            })
        };
        if let Err(error) = result {
            tracing::warn!(?error, "failed to update drag preview");
            self.release_preview();
        }
    }

    pub fn hide_preview(&mut self) {
        if let Some(preview) = &mut self.preview {
            preview.hide();
        }
    }

    pub fn finish_preview(&mut self) {
        if let Some(preview) = &mut self.preview {
            preview.finish();
        }
    }

    pub fn release_preview(&mut self) { drop(self.preview.take()); }

    pub fn suppress_preview(&mut self, suppressed: bool) {
        self.preview_suppressed = suppressed;
        if suppressed {
            self.release_preview();
        }
    }
}

/// Manages window notifications
pub struct NotificationManager {
    pub last_sls_notification_ids: Vec<u32>,
    pub last_scrolling_by_space: HashMap<SpaceId, bool>,
    pub _window_notify_tx: Option<window_notify::Sender>,
}

/// Manages menu state and interactions
pub struct MenuManager {
    pub menu_state: super::MenuState,
    pub menu_tx: Option<menu_bar::Sender>,
    pub last_projection_signature: Option<u64>,
}

/// Manages Mission Control state
pub struct MissionControlManager {
    pub mission_control_state: super::MissionControlState,
}

/// Owns ordering and coalescing for asynchronous AX window inventories.
pub struct WindowInventoryManager {
    pub next_request_id: u64,
    pub in_flight: HashMap<pid_t, WindowInventoryToken>,
    pub pending: HashSet<pid_t>,
    pub refocus_after_refresh: HashMap<pid_t, WindowId>,
}

/// Manages workspace switching state
pub struct WorkspaceSwitchManager {
    pub workspace_switch_state: super::WorkspaceSwitchState,
    pub workspace_switch_generation: u64,
    pub active_workspace_switch: Option<u64>,
    pub pending_workspace_switch_origin: Option<WorkspaceSwitchOrigin>,
    pub pending_focus_mouse_warp: Option<WindowId>,
    pub pending_display_warp: Option<crate::sys::screen::SpaceId>,
}

impl WorkspaceSwitchManager {
    pub fn start_workspace_switch(&mut self, origin: WorkspaceSwitchOrigin) {
        self.workspace_switch_generation = self.workspace_switch_generation.wrapping_add(1);
        self.active_workspace_switch = Some(self.workspace_switch_generation);
        self.workspace_switch_state = WorkspaceSwitchState::Active;
        self.pending_workspace_switch_origin = Some(origin);
    }

    pub fn manual_switch_in_progress(&self) -> bool {
        self.workspace_switch_state == WorkspaceSwitchState::Active
            && self.pending_workspace_switch_origin == Some(WorkspaceSwitchOrigin::Manual)
    }

    pub fn mark_workspace_switch_inactive(&mut self) {
        self.workspace_switch_state = WorkspaceSwitchState::Inactive;
        self.pending_workspace_switch_origin = None;
    }
}

/// Manages refocus and cleanup state
pub struct RefocusManager {
    pub stale_cleanup_state: super::StaleCleanupState,
    pub refocus_state: super::RefocusState,
}

/// Manages communication channels to other actors
pub struct CommunicationManager {
    pub input_tx: Option<input::Sender>,
    pub stack_line_tx: Option<stack_line::Sender>,
    pub raise_manager_tx: raise_manager::Sender,
    pub event_broadcaster: BroadcastSender,
    pub wm_sender: Option<wm_controller::Sender>,
    pub events_tx: Option<actor::Sender<Event>>,
}

/// Manages recording state
pub struct RecordingManager {
    pub record: Record,
}

/// Manages layout engine state
pub struct LayoutManager {
    pub layout_engine: LayoutEngine,
}

pub(super) type LayoutResult = Vec<(SpaceId, PositionedLayout)>;

#[derive(Clone, Copy)]
pub(super) struct EdgeClip {
    pub edge: Direction,
    pub parked_frame: CGRect,
}

#[derive(Default)]
pub(super) struct PositionedLayout {
    pub frames: Vec<(WindowId, CGRect)>,
    pub clips: HashMap<WindowId, EdgeClip>,
}

pub(super) use crate::model::hidden_window_placement::ScrollingDisplayBounds;

fn bound_scrolling_tiled_frames_to_screen(
    reactor: &Reactor,
    layout: &mut PositionedLayout,
    bounds: ScrollingDisplayBounds,
    active_workspace_windows: &HashSet<WindowId>,
) {
    for (wid, frame) in &mut layout.frames {
        if !active_workspace_windows.contains(wid)
            || reactor.layout_manager.layout_engine.is_window_floating(*wid)
        {
            continue;
        }
        let minimum_width = reactor
            .state
            .windows
            .window(*wid)
            .and_then(|window| window.info.scrolling_min_width());
        let tile = bounds.place_resizable_tile(*frame, minimum_width);
        if let Some(edge) = tile.clipped_edge {
            layout.clips.insert(*wid, EdgeClip {
                edge,
                parked_frame: bounds.place_tile(*frame),
            });
        }
        *frame = tile.frame;
    }
}

impl LayoutManager {
    fn publish_stack_tabs(
        reactor: &Reactor,
        space: SpaceId,
        group_infos: &[crate::layout_engine::engine::GroupContainerInfo],
        active_workspace_for_space_has_fullscreen: bool,
        reorder: bool,
    ) {
        if reactor.config.settings.ui.stack_line.enabled
            && let Some(tx) = &reactor.communication_manager.stack_line_tx
        {
            let groups: Vec<crate::actor::stack_line::GroupInfo> = group_infos
                .iter()
                .map(|g| crate::actor::stack_line::GroupInfo {
                    node_id: g.node_id,
                    space_id: space,
                    frame: g.frame,
                    horizontal: g.container_kind != crate::layout_engine::LayoutKind::VerticalStack,
                    selected_index: g.selected_index,
                    tabs: g
                        .window_ids
                        .iter()
                        .map(|&window_id| {
                            let info = reactor.state.windows.window(window_id).map(|w| &w.info);
                            crate::actor::stack_line::TabInfo {
                                window_id,
                                title: info.map(|i| i.title.clone()).unwrap_or_default(),
                                bundle_id: info.and_then(|i| i.bundle_id.clone()),
                                window_server_id: reactor
                                    .state
                                    .windows
                                    .record(window_id)
                                    .and_then(|record| record.window_server_id()),
                            }
                        })
                        .collect(),
                })
                .collect();
            let active_space_ids: Vec<crate::sys::screen::SpaceId> =
                reactor.iter_active_spaces().collect();

            if let Err(e) = tx.try_send(crate::actor::stack_line::Event::GroupsUpdated {
                active_space_ids,
                space_id: space,
                groups,
                active_workspace_for_space_has_fullscreen,
                reorder,
            }) {
                tracing::warn!("Failed to send groups update to stack_line: {}", e);
            }
        }
    }

    pub(super) fn refresh_stack_tabs(reactor: &mut Reactor, space: SpaceId) {
        if !reactor.config.settings.ui.stack_line.enabled
            || reactor.communication_manager.stack_line_tx.is_none()
            || !reactor.is_space_active(space)
        {
            return;
        }
        let Some(screen) = reactor.space_state.screen_by_space(space) else {
            return;
        };
        let frame = screen.frame;
        let gaps = reactor
            .config
            .settings
            .layout
            .gaps
            .effective_for_display(screen.display_uuid_owned().as_deref());
        let groups = reactor.layout_manager.layout_engine.collect_group_containers(
            space,
            frame,
            &gaps,
            reactor.config.settings.ui.stack_line.reserve(),
        );
        let fullscreen = reactor
            .layout_manager
            .layout_engine
            .active_workspace_for_space_has_fullscreen(space);
        Self::publish_stack_tabs(reactor, space, &groups, fullscreen, true);
    }

    pub fn update_layout(
        reactor: &mut Reactor,
        is_resize: bool,
        is_workspace_switch: bool,
        space_scope: Option<SpaceId>,
    ) -> Result<bool, crate::model::reactor::ReactorError> {
        if reactor.refreshes_blocked() {
            return Ok(false);
        }
        let layout_result = Self::calculate_layout(reactor, space_scope);
        Self::apply_layout(
            reactor,
            layout_result,
            is_resize,
            is_workspace_switch,
            false,
            false,
        )
    }

    pub fn update_layout_instant(
        reactor: &mut Reactor,
        space_scope: Option<SpaceId>,
        force_frames: bool,
    ) -> Result<bool, crate::model::reactor::ReactorError> {
        if reactor.refreshes_blocked() {
            return Ok(false);
        }
        let layout = Self::calculate_layout(reactor, space_scope);
        // Finish the logical scrolling viewport here, without queueing a second
        // animation behind the overview's own transition.
        for &(space, _) in &layout {
            let engine = &mut reactor.layout_manager.layout_engine;
            if let Some((workspace, layout)) = engine.workspaces().active_layout_for_space(space)
                && let crate::layout_engine::LayoutSystemKind::Scrolling(system) =
                    &mut engine.workspaces_mut().workspaces[workspace].layout_system
                && let Some((mut camera, _)) = system.presentation(layout)
            {
                camera.finish();
                system
                    .commit_presented_viewport(layout, &camera.snapshot(std::time::Instant::now()));
            }
        }
        let layout = Self::calculate_layout(reactor, space_scope);
        Self::apply_layout(reactor, layout, false, false, true, force_frames)
    }

    pub(super) fn calculate_layout(
        reactor: &mut Reactor,
        space_scope: Option<SpaceId>,
    ) -> LayoutResult {
        if reactor.state.windows.tracked_window_count() == 0 {
            return LayoutResult::new();
        }
        let all_screen_frames: Vec<CGRect> =
            reactor.space_state.screens.iter().map(|s| s.frame).collect();
        let mut layout_result = LayoutResult::new();

        for index in 0..reactor.space_state.screens.len() {
            let screen = &reactor.space_state.screens[index];
            let (Some(space), frame) = (screen.space, screen.frame) else {
                continue;
            };
            if space_scope.is_some_and(|scope| scope != space) {
                continue;
            }
            if !reactor.is_space_active(space) {
                continue;
            }
            let display_uuid_opt = screen.display_uuid_owned();
            let gaps = reactor
                .config
                .settings
                .layout
                .gaps
                .effective_for_display(display_uuid_opt.as_deref());
            reactor
                .layout_manager
                .layout_engine
                .update_space_display(space, display_uuid_opt.clone());
            let frames =
                reactor.layout_manager.layout_engine.calculate_layout_with_virtual_workspaces(
                    &reactor.state.windows,
                    space,
                    frame,
                    &gaps,
                    reactor.config.settings.ui.stack_line.reserve(),
                    |wid| reactor.state.windows.window(wid).map(|w| w.frame_monotonic),
                    &all_screen_frames,
                );
            let mut layout = PositionedLayout { frames, ..Default::default() };
            if reactor.layout_manager.layout_engine.active_layout_mode_at(space)
                == LayoutMode::Scrolling
                && let Some(bounds) = ScrollingDisplayBounds::for_screen(frame, &all_screen_frames)
            {
                let active_workspace_windows: HashSet<WindowId> = reactor
                    .layout_manager
                    .layout_engine
                    .workspaces()
                    .windows_in_active_workspace(&reactor.state.windows, space)
                    .into_iter()
                    .collect();
                bound_scrolling_tiled_frames_to_screen(
                    reactor,
                    &mut layout,
                    bounds,
                    &active_workspace_windows,
                );
            }
            layout_result.push((space, layout));
        }

        layout_result
    }

    fn apply_layout(
        reactor: &mut Reactor,
        layout_result: LayoutResult,
        is_resize: bool,
        is_workspace_switch: bool,
        instant: bool,
        force_frames: bool,
    ) -> Result<bool, crate::model::reactor::ReactorError> {
        let main_window = reactor.main_window();
        trace!(?main_window);
        let skip_wid = reactor.drag_manager.externally_controlled_window;
        let mut any_frame_changed = false;

        let active_space = reactor.workspace_command_space();
        for (space, layout) in layout_result {
            // Start native workspace moves before collecting stack tabs and building
            // IPC events. App actors can perform AX work while we publish the UI.
            let switch_dispatched = is_workspace_switch && !instant && !force_frames;
            if switch_dispatched {
                any_frame_changed |= AnimationManager::apply_static_layout(
                    reactor,
                    space,
                    &layout.frames,
                    &layout.clips,
                    skip_wid,
                    true,
                    false,
                );
            }
            if let Some(screen) = reactor.space_state.screen_by_space(space) {
                let screen_frame = screen.frame;
                let display_uuid = screen.display_uuid_owned();
                let gaps = reactor
                    .config
                    .settings
                    .layout
                    .gaps
                    .effective_for_display(display_uuid.as_deref());
                let stack_has_fullscreen = reactor
                    .layout_manager
                    .layout_engine
                    .active_workspace_for_space_has_fullscreen(space);
                let active_workspace_for_space_has_fullscreen =
                    active_space == Some(space) && stack_has_fullscreen;
                let group_infos = reactor.layout_manager.layout_engine.collect_group_containers(
                    space,
                    screen_frame,
                    &gaps,
                    reactor.config.settings.ui.stack_line.reserve(),
                );

                Self::publish_stack_tabs(reactor, space, &group_infos, stack_has_fullscreen, false);

                if let Some(workspace_id) =
                    reactor.layout_manager.layout_engine.workspaces().active_workspace(space)
                {
                    let workspace_index = reactor
                        .layout_manager
                        .layout_engine
                        .workspaces()
                        .active_workspace_idx(space);
                    let workspace_name = reactor
                        .layout_manager
                        .layout_engine
                        .workspace_name(space, workspace_id)
                        .unwrap_or_else(|| format!("Workspace {:?}", workspace_id));

                    let stacks: Vec<StackInfo> = group_infos
                        .iter()
                        .map(|g| {
                            // Clients have always received vertical stacks bottom to top.
                            let mut windows: Vec<_> =
                                g.window_ids.iter().map(WindowId::to_debug_string).collect();
                            let mut selected_index = g.selected_index;
                            if g.container_kind == crate::layout_engine::LayoutKind::VerticalStack {
                                windows.reverse();
                                selected_index =
                                    windows.len().saturating_sub(1).saturating_sub(selected_index);
                            }
                            StackInfo {
                                total_count: g.total_count,
                                container_kind: match g.container_kind {
                                    crate::layout_engine::LayoutKind::Horizontal => {
                                        wm_protocol::LayoutKind::Horizontal
                                    }
                                    crate::layout_engine::LayoutKind::Vertical => {
                                        wm_protocol::LayoutKind::Vertical
                                    }
                                    crate::layout_engine::LayoutKind::HorizontalStack => {
                                        wm_protocol::LayoutKind::HorizontalStack
                                    }
                                    crate::layout_engine::LayoutKind::VerticalStack => {
                                        wm_protocol::LayoutKind::VerticalStack
                                    }
                                },
                                selected_index,
                                windows,
                            }
                        })
                        .collect();

                    if stacks.len() > 0 {
                        let event = BroadcastEvent::StacksChanged {
                            workspace_id: protocol_workspace_id(workspace_id),
                            workspace_index,
                            workspace_name,
                            stacks,
                            active_workspace_has_fullscreen:
                                active_workspace_for_space_has_fullscreen,
                            space_id: space.get(),
                            display_uuid,
                        };
                        let _ = reactor.communication_manager.event_broadcaster.send(event);
                    }
                }
            }

            if force_frames || instant {
                any_frame_changed |= AnimationManager::apply_static_layout(
                    reactor,
                    space,
                    &layout.frames,
                    &layout.clips,
                    skip_wid,
                    false,
                    force_frames,
                );
            } else if switch_dispatched {
                // Already submitted before UI publication above.
            } else if reactor.workspace_switch_manager.active_workspace_switch.is_some() {
                any_frame_changed |= AnimationManager::apply_static_layout(
                    reactor,
                    space,
                    &layout.frames,
                    &layout.clips,
                    skip_wid,
                    false,
                    false,
                );
            } else {
                any_frame_changed |= AnimationManager::animate_projected_layout(
                    reactor,
                    space,
                    &layout.frames,
                    &layout.clips,
                    is_resize,
                    skip_wid,
                    true,
                );
            }
            if let Some(window) = reactor.workspace_switch_manager.pending_focus_mouse_warp
                && reactor.workspace_switch_manager.pending_display_warp.is_none()
                && reactor.layout_manager.layout_engine.active_layout_mode_at(space)
                    == LayoutMode::Scrolling
                && layout.frames.iter().any(|(wid, _)| *wid == window)
            {
                reactor.workspace_switch_manager.pending_focus_mouse_warp = None;
                reactor.warp_mouse_for_focus(window);
            }
        }

        Ok(any_frame_changed)
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGSize};

    use super::*;
    use crate::actor::app::{FrameMode, Request};
    use crate::actor::reactor::testing::{Apps, make_windows, space_state_event, test_reactor};

    #[test]
    fn workspace_switch_keeps_strict_width_for_clipped_tiles() {
        let rect = |x, width| CGRect::new(CGPoint::new(x, 0.), CGSize::new(width, 800.));
        let (screen, neighbor) = (rect(0., 1000.), rect(-1000., 1000.));
        let space = SpaceId::new(1);
        let mut reactor = test_reactor();
        reactor.handle_event(space_state_event(vec![screen, neighbor], vec![
            Some(space),
            Some(SpaceId::new(2)),
        ]));
        let mut apps = Apps::new();
        apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
        apps.requests();
        let (left, right) = (WindowId::new(1, 1), WindowId::new(1, 2));
        reactor.state.windows.window_mut(left).unwrap().frame_monotonic = rect(20., 250.);
        reactor.state.windows.window_mut(right).unwrap().frame_monotonic = rect(270., 500.);

        let mut layout = PositionedLayout {
            frames: vec![(left, rect(-250., 500.)), (right, rect(250., 500.))],
            ..Default::default()
        };
        bound_scrolling_tiled_frames_to_screen(
            &reactor,
            &mut layout,
            ScrollingDisplayBounds::for_screen(screen, &[screen, neighbor]).unwrap(),
            &[left, right].into_iter().collect(),
        );
        assert!(
            LayoutManager::apply_layout(
                &mut reactor,
                vec![(space, layout)],
                false,
                true,
                false,
                false,
            )
            .unwrap()
        );
        let writes = apps.requests();
        for (wid, target, mode) in [
            (left, rect(0., 250.), FrameMode::ScrollingClip(Direction::Left)),
            (right, rect(250., 500.), FrameMode::Position),
        ] {
            assert!(
                writes.iter().any(|request| matches!(
                    request,
                    Request::SetWindowFrames(frames, _, requested, true, _)
                        if *requested == mode && frames == &[(wid, target)]
                )),
                "missing {mode:?} write for {wid:?}: {writes:?}"
            );
        }
    }
}

/// Manages pending space changes
pub struct PendingSpaceChangeManager {
    pub pending_space_change: Option<ForwardedSpaceState>,
}
