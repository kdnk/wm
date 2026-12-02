// Modified by kdnk for wm on 2026-12-03. Original attribution is preserved in LICENSE.
use super::fullscreen::FullscreenExitEvidence;
use super::{NativeFullscreenRecord, NativeFullscreenTransition};
use crate::actor::app::WindowId;
use crate::common::collections::HashMap;
use crate::model::VirtualWorkspaceId;
use crate::sys::screen::SpaceId;
use crate::sys::window_server::WindowServerId;

#[derive(Debug, Default)]
pub(super) struct FullscreenRecords {
    by_original: HashMap<WindowId, NativeFullscreenRecord>,
    original_by_current: HashMap<WindowId, WindowId>,
    original_by_server: HashMap<WindowServerId, WindowId>,
}

impl FullscreenRecords {
    fn original(&self, window: WindowId) -> Option<WindowId> {
        if self.by_original.contains_key(&window) {
            Some(window)
        } else {
            self.original_by_current.get(&window).copied()
        }
    }

    pub(super) fn for_window(&self, window: WindowId) -> Option<NativeFullscreenRecord> {
        self.by_original.get(&self.original(window)?).copied()
    }

    pub(super) fn for_server(&self, server: WindowServerId) -> Option<NativeFullscreenRecord> {
        self.by_original.get(self.original_by_server.get(&server)?).copied()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = NativeFullscreenRecord> + '_ {
        self.by_original.values().copied()
    }

    fn remove_aliases(&mut self, record: NativeFullscreenRecord) {
        self.original_by_current.remove(&record.current_window_id);
        if let Some(server) = record.window_server_id {
            self.original_by_server.remove(&server);
        }
    }

    pub(super) fn insert(&mut self, record: NativeFullscreenRecord) -> NativeFullscreenRecord {
        if let Some(previous) = self.by_original.insert(record.original_window_id, record) {
            self.remove_aliases(previous);
        }
        self.original_by_current
            .insert(record.current_window_id, record.original_window_id);
        if let Some(server) = record.window_server_id {
            self.original_by_server.insert(server, record.original_window_id);
        }
        record
    }

    pub(super) fn remove(&mut self, window: WindowId) -> Option<NativeFullscreenRecord> {
        let original = self.original(window)?;
        let record = self.by_original.remove(&original)?;
        self.remove_aliases(record);
        Some(record)
    }

    fn update(&mut self, window: WindowId, change: impl FnOnce(&mut NativeFullscreenRecord)) {
        if let Some(mut record) = self.remove(window) {
            change(&mut record);
            self.insert(record);
        }
    }

    pub(super) fn set_server(&mut self, window: WindowId, server: WindowServerId) {
        self.update(window, |record| record.window_server_id = Some(server));
    }

    pub(super) fn set_workspace(&mut self, window: WindowId, workspace: VirtualWorkspaceId) {
        self.update(window, |record| record.workspace = Some(workspace));
    }

    pub(super) fn rekey(
        &mut self,
        from: WindowId,
        to: WindowId,
        workspace: Option<VirtualWorkspaceId>,
        native_space: Option<SpaceId>,
    ) {
        self.update(from, |record| {
            if record.current_window_id == from {
                record.current_window_id = to;
            }
            record.workspace = record.workspace.or(workspace);
            record.last_known_user_space = record.last_known_user_space.or(native_space);
        });
    }

    pub(super) fn remove_app(&mut self, pid: i32) {
        let originals: Vec<_> =
            self.by_original.keys().copied().filter(|id| id.pid == pid).collect();
        for window in originals {
            self.remove(window);
        }
    }

    pub(super) fn remap_workspace(
        &mut self,
        old: VirtualWorkspaceId,
        replacement: Option<VirtualWorkspaceId>,
    ) {
        for record in self.by_original.values_mut() {
            if record.workspace == Some(old) {
                record.workspace = replacement;
            }
        }
    }

    pub(super) fn remap_space(&mut self, old: SpaceId, new: SpaceId) {
        for record in self.by_original.values_mut() {
            record.transition.remap_user_space(old, new);
            if record.last_known_user_space == Some(old) {
                record.last_known_user_space = Some(new);
            }
        }
    }

    pub(super) fn note_exit(&mut self, window: WindowId, space: SpaceId) {
        if let Some(original) = self.original(window) {
            self.by_original.get_mut(&original).unwrap().transition =
                NativeFullscreenTransition::ExitObserved(Some(space));
        }
    }

    pub(super) fn note_exits(&mut self, evidence: &FullscreenExitEvidence<'_>) {
        use NativeFullscreenTransition::ExitObserved;

        for record in self.by_original.values_mut() {
            if let Some(observed) =
                evidence.observed(record.window_server_id, record.fullscreen_space)
            {
                record.transition = match (observed, record.transition) {
                    (ExitObserved(None), previous @ ExitObserved(_)) => previous,
                    _ => observed,
                };
            }
        }
    }
}
