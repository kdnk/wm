// Modified by kdnk for wm on 2026-12-03. Original attribution is preserved in LICENSE.
use super::{VirtualWorkspaceId, WorkspaceStore};
use crate::common::config::{WorkspaceMode, WorkspaceSelector};
use crate::layout_engine::Direction;
use crate::model::WindowStore;
use crate::sys::screen::SpaceId;

#[derive(Clone, Copy)]
pub(crate) struct WorkspaceContext<'a> {
    pub space: SpaceId,
    pub visible: &'a [SpaceId],
}

impl From<SpaceId> for WorkspaceContext<'_> {
    fn from(space: SpaceId) -> Self { Self { space, visible: &[] } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkspaceTarget {
    pub id: VirtualWorkspaceId,
    pub space: SpaceId,
}

#[derive(Clone, Copy)]
pub(crate) struct WorkspaceView<'a> {
    store: &'a WorkspaceStore,
    context: WorkspaceContext<'a>,
}

impl WorkspaceStore {
    pub(crate) fn view<'a>(
        &'a self,
        context: impl Into<WorkspaceContext<'a>>,
    ) -> WorkspaceView<'a> {
        WorkspaceView {
            store: self,
            context: context.into(),
        }
    }
}

impl<'a> WorkspaceView<'a> {
    pub(crate) fn target(self, id: VirtualWorkspaceId) -> Option<WorkspaceTarget> {
        let space = self.store.workspace_space(id)?;
        let visible = if self.store.effective_mode() == WorkspaceMode::PerDisplay
            || self.context.visible.is_empty()
        {
            space == self.context.space
        } else {
            self.context.visible.contains(&space)
        };
        visible.then_some(WorkspaceTarget { id, space })
    }

    pub(crate) fn entries(self) -> impl Iterator<Item = (usize, WorkspaceTarget)> + 'a {
        self.store
            .scope_ids(self.context.space)
            .enumerate()
            .filter_map(move |(index, id)| self.target(id).map(|target| (index, target)))
    }

    pub(crate) fn at(self, index: usize) -> Option<WorkspaceTarget> {
        self.target(self.store.scope_ids(self.context.space).nth(index)?)
    }

    pub(crate) fn resolve(self, selector: &WorkspaceSelector) -> Option<WorkspaceTarget> {
        match selector {
            WorkspaceSelector::Index(index) => self.at(*index),
            WorkspaceSelector::Name(name) => {
                let id = self
                    .store
                    .scope_ids(self.context.space)
                    .find(|&id| self.store[id].name == *name)?;
                self.target(id)
            }
        }
    }

    pub(crate) fn previous(self) -> Option<WorkspaceTarget> {
        self.target(self.store.last_workspace(self.context.space)?)
    }

    pub(crate) fn step(
        self,
        windows: &WindowStore,
        current: VirtualWorkspaceId,
        skip_empty: bool,
        direction: Direction,
    ) -> Option<WorkspaceTarget> {
        self.target(current)?;
        let order = &self.store.order;
        let index = order.iter().position(|&id| id == current)?;
        let wrapped = |slice: &'a [VirtualWorkspaceId]| {
            if self.store.settings.prevent_wrapping {
                &[]
            } else {
                slice
            }
        };
        let candidate = |&id: &VirtualWorkspaceId| {
            self.target(id)
                .filter(|_| !skip_empty || windows.workspace_window_count(id) != 0)
        };
        match direction {
            Direction::Right => {
                order[index + 1..].iter().chain(wrapped(&order[..=index])).find_map(candidate)
            }
            Direction::Left => order[..index]
                .iter()
                .rev()
                .chain(wrapped(&order[index..]).iter().rev())
                .find_map(candidate),
            _ => None,
        }
    }
}
