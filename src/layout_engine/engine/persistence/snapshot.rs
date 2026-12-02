// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
use super::*;

/// A validated checkpoint. Each pending window has a fingerprint and a slot in one workspace.
pub(super) struct LayoutSnapshot {
    pub(super) schema_version: u32,
    pub(super) workspaces: WorkspaceStore,
    pub(super) space_display_map: HashMap<SpaceId, Option<String>>,
    pub(super) display_last_space: HashMap<String, SpaceId>,
    pub(super) saved_active_space: Option<SpaceId>,
    pub(super) pending: HashMap<WindowId, SavedWindow>,
}

impl LayoutSnapshot {
    pub(super) fn into_engine(self) -> LayoutEngine {
        LayoutEngine {
            space_display_map: self.space_display_map,
            display_last_space: self.display_last_space,
            persistence: PersistenceState {
                pending: self.pending,
                ..PersistenceState::default()
            },
            ..LayoutEngine::from_workspaces(self.workspaces, LayoutSettings::default())
        }
    }
}
