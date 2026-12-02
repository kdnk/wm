// Modified by kdnk for wm on 2026-12-03. Original attribution is preserved in LICENSE.
use super::{HashMap, HashSet, SpaceId, VirtualWorkspaceId, WindowId, WindowServerId, WindowStore};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeFullscreenTransition {
    EnterRequested,
    Suspended,
    ExitRequested,
    /// Native exit is confirmed; identity/admission recovery still owns suspension.
    ExitObserved(Option<SpaceId>),
}

impl NativeFullscreenTransition {
    fn is_suspended(self) -> bool { matches!(self, Self::Suspended | Self::ExitObserved(_)) }

    pub(super) fn remap_user_space(&mut self, old: SpaceId, new: SpaceId) {
        if *self == Self::ExitObserved(Some(old)) {
            *self = Self::ExitObserved(Some(new));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeFullscreenRecord {
    pub original_window_id: WindowId,
    pub current_window_id: WindowId,
    pub window_server_id: Option<WindowServerId>,
    pub workspace: Option<VirtualWorkspaceId>,
    pub last_known_user_space: Option<SpaceId>,
    pub fullscreen_space: SpaceId,
    pub transition: NativeFullscreenTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingNativeFullscreenRecord {
    pub pid: i32,
    pub window_server_id: WindowServerId,
    pub last_known_user_space: Option<SpaceId>,
    pub fullscreen_space: SpaceId,
    pub transition: NativeFullscreenTransition,
}

impl PendingNativeFullscreenRecord {
    pub(super) fn remap_user_space(&mut self, old: SpaceId, new: SpaceId) {
        if self.last_known_user_space == Some(old) {
            self.last_known_user_space = Some(new);
        }
        self.transition.remap_user_space(old, new);
    }
}

pub(super) struct FullscreenExitEvidence<'a> {
    existing: &'a HashSet<SpaceId>,
    destroyed: &'a HashSet<SpaceId>,
    membership: &'a HashMap<WindowServerId, SpaceId>,
}

impl FullscreenExitEvidence<'_> {
    pub(super) fn observed(
        &self,
        server: Option<WindowServerId>,
        fullscreen: SpaceId,
    ) -> Option<NativeFullscreenTransition> {
        if self.existing.contains(&fullscreen) {
            return None;
        }
        let desktop = server.and_then(|id| self.membership.get(&id).copied());
        (desktop.is_some() || self.destroyed.contains(&fullscreen))
            .then_some(NativeFullscreenTransition::ExitObserved(desktop))
    }
}

/// Restored native lifecycle facts; placement and actor effects remain external.
pub(crate) struct NativeFullscreenRestoration {
    pub(crate) record: NativeFullscreenRecord,
    pub(crate) window: Option<WindowId>,
    pub(crate) removed_window: Option<WindowId>,
}

impl WindowStore {
    pub(super) fn bind_fullscreen_identity(
        &mut self,
        window: WindowId,
        server: WindowServerId,
        pending: Option<PendingNativeFullscreenRecord>,
    ) {
        match pending {
            Some(record) if record.pid == window.pid => {
                self.suspend_window_to_native_fullscreen(
                    window,
                    Some(server),
                    record.last_known_user_space,
                    record.fullscreen_space,
                    record.transition,
                );
            }
            Some(_) => {}
            None => self.fullscreen.set_server(window, server),
        }
    }

    /// Restore identity for native presence or a return to the recorded user Space.
    pub(crate) fn restore_native_identity(
        &mut self,
        wsid: Option<WindowServerId>,
        original: WindowId,
    ) -> Option<NativeFullscreenRestoration> {
        let record = wsid
            .and_then(|wsid| self.native_fullscreen_record_for_window_server_id(wsid))
            .or_else(|| self.native_fullscreen_record_for_window(original))?;
        if !matches!(record.transition, NativeFullscreenTransition::ExitObserved(_)) {
            return None;
        }
        let bound = record.window_server_id.and_then(|id| self.tracked_window_id(id));
        // A specific appearance follows the record's current AX identity first;
        // a Space return follows its surviving native binding first.
        let window = [
            wsid.map(|_| record.current_window_id),
            bound,
            Some(record.current_window_id),
            wsid.and_then(|id| self.tracked_window_id(id)),
            wsid.map(|_| original),
        ]
        .into_iter()
        .flatten()
        .find(|wid| self.is_admitted(*wid));
        let removed_window = window
            .filter(|wid| *wid != original)
            .and_then(|_| self.remove_window_assignment(original))
            .map(|_| original);
        Some(NativeFullscreenRestoration { record, window, removed_window })
    }

    /// Native fullscreen suspends admission while retaining identity and ownership.
    /// Only positive entry/discovery evidence may establish this suspension.
    pub(crate) fn observe_native_fullscreen(
        &mut self,
        wsid: WindowServerId,
        space: SpaceId,
        fallback_user_space: Option<SpaceId>,
        pid: Option<i32>,
    ) -> Option<WindowId> {
        let lifecycle = self
            .native_fullscreen_record_for_window_server_id(wsid)
            .map(|record| (record.fullscreen_space, record.transition))
            .or_else(|| {
                self.pending_native_fullscreen_record_for_window_server_id(wsid)
                    .map(|record| (record.fullscreen_space, record.transition))
            });
        if lifecycle.is_some_and(|(fullscreen, transition)| {
            fullscreen == space && matches!(transition, NativeFullscreenTransition::ExitObserved(_))
        }) {
            return None;
        }
        self.set_window_server_space(wsid, Some(space));
        if let Some(wid) = self.tracked_window_id(wsid) {
            let assignment = self.workspace_for_window(wid);
            self.suspend_window_to_native_fullscreen(
                wid,
                Some(wsid),
                fallback_user_space,
                space,
                NativeFullscreenTransition::Suspended,
            );
            assignment.map(|_| wid)
        } else {
            if let Some(pid) =
                pid.or_else(|| self.get_window_server_info(wsid).map(|info| info.pid))
            {
                self.suspend_window_server_to_native_fullscreen(
                    pid,
                    wsid,
                    fallback_user_space,
                    space,
                    NativeFullscreenTransition::Suspended,
                );
            }
            None
        }
    }

    pub fn suspend_window_to_native_fullscreen(
        &mut self,
        window_id: WindowId,
        window_server_id: Option<WindowServerId>,
        fallback_last_known_user_space: Option<SpaceId>,
        fullscreen_space: SpaceId,
        transition: NativeFullscreenTransition,
    ) -> NativeFullscreenRecord {
        let existing = self.fullscreen.for_window(window_id);
        let workspace = self.workspace_for_window(window_id);
        let record = NativeFullscreenRecord {
            original_window_id: existing.map_or(window_id, |record| record.original_window_id),
            current_window_id: window_id,
            window_server_id: window_server_id
                .or_else(|| existing.and_then(|record| record.window_server_id)),
            workspace: workspace.or_else(|| existing.and_then(|record| record.workspace)),
            last_known_user_space: fallback_last_known_user_space
                .or_else(|| existing.and_then(|record| record.last_known_user_space)),
            fullscreen_space,
            transition,
        };
        self.windows.entry(window_id).or_default();
        self.app_windows.entry(window_id.pid).or_default().insert(window_id);
        self.fullscreen.insert(record)
    }

    pub fn suspend_window_server_to_native_fullscreen(
        &mut self,
        pid: i32,
        window_server_id: WindowServerId,
        fallback_last_known_user_space: Option<SpaceId>,
        fullscreen_space: SpaceId,
        transition: NativeFullscreenTransition,
    ) -> PendingNativeFullscreenRecord {
        let pending = &mut self.server_record_mut(window_server_id).pending_native_fullscreen;
        let record = PendingNativeFullscreenRecord {
            pid,
            window_server_id,
            last_known_user_space: fallback_last_known_user_space
                .or_else(|| pending.and_then(|record| record.last_known_user_space)),
            fullscreen_space,
            transition,
        };
        *pending = Some(record);
        record
    }

    pub fn native_fullscreen_record_for_window(
        &self,
        window_id: WindowId,
    ) -> Option<NativeFullscreenRecord> {
        self.fullscreen.for_window(window_id)
    }

    pub fn native_fullscreen_record_for_window_server_id(
        &self,
        wsid: WindowServerId,
    ) -> Option<NativeFullscreenRecord> {
        self.fullscreen.for_server(wsid)
    }

    pub fn pending_native_fullscreen_record_for_window_server_id(
        &self,
        wsid: WindowServerId,
    ) -> Option<PendingNativeFullscreenRecord> {
        self.window_servers.get(&wsid)?.pending_native_fullscreen
    }

    pub fn iter_native_fullscreen_records(
        &self,
    ) -> impl Iterator<Item = NativeFullscreenRecord> + '_ {
        self.fullscreen.iter()
    }

    /// Absence is inconclusive. Exit evidence is positive user membership or a
    /// corroborated destruction, and either counts only once the fullscreen Space
    /// is gone: a window listed beside its live fullscreen Space is transitional.
    pub(crate) fn note_fullscreen_exits(
        &mut self,
        existing: &HashSet<SpaceId>,
        destroyed: &HashSet<SpaceId>,
        membership: &HashMap<WindowServerId, SpaceId>,
    ) {
        let evidence = FullscreenExitEvidence {
            existing,
            destroyed,
            membership,
        };
        self.fullscreen.note_exits(&evidence);
        for server in self.window_servers.values_mut() {
            if let Some(record) = server.pending_native_fullscreen.as_mut()
                && let Some(transition) =
                    evidence.observed(Some(record.window_server_id), record.fullscreen_space)
            {
                record.transition = transition;
            }
        }
    }

    pub(crate) fn note_window_server_fullscreen_exit(
        &mut self,
        wsid: WindowServerId,
        space: SpaceId,
    ) {
        if let Some(record) = self.native_fullscreen_record_for_window_server_id(wsid) {
            self.note_fullscreen_exit(record.current_window_id, space);
        }
        if let Some(record) = self
            .window_servers
            .get_mut(&wsid)
            .and_then(|server| server.pending_native_fullscreen.as_mut())
        {
            record.transition = NativeFullscreenTransition::ExitObserved(Some(space));
        }
    }

    /// AX destruction during native fullscreen can be an identity replacement.
    /// Retain ownership, classification, transfer intent and the native binding.
    pub(crate) fn suspend_fullscreen_ax_identity(&mut self, window: WindowId) -> bool {
        if self.native_fullscreen_record_for_window(window).is_none() {
            return false;
        }
        if let Some(record) = self.windows.get_mut(&window) {
            record.state = None;
        }
        true
    }

    pub(crate) fn note_fullscreen_exit(&mut self, window: WindowId, space: SpaceId) {
        self.fullscreen.note_exit(window, space);
    }

    pub fn restore_window_from_native_fullscreen(
        &mut self,
        window_id: WindowId,
    ) -> Option<NativeFullscreenRecord> {
        self.fullscreen.remove(window_id)
    }

    pub fn is_window_native_fullscreen_suspended(&self, window_id: WindowId) -> bool {
        self.fullscreen
            .for_window(window_id)
            .is_some_and(|record| record.transition.is_suspended())
    }

    pub fn is_window_server_id_native_fullscreen_suspended(&self, wsid: WindowServerId) -> bool {
        self.fullscreen
            .for_server(wsid)
            .is_some_and(|record| record.transition.is_suspended())
    }

    pub fn pending_native_fullscreen_pid_for_window_server_id(
        &self,
        wsid: WindowServerId,
    ) -> Option<i32> {
        self.pending_native_fullscreen_record_for_window_server_id(wsid)
            .map(|record| record.pid)
    }
}
