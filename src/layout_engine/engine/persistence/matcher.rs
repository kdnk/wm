// Modified by kdnk for wm on 2026-11-19. Original attribution is preserved in LICENSE.
use super::*;

mod selection;

/// Which saved destinations a live window may adopt.
#[derive(Clone, Copy)]
pub(super) enum MatchScope<'a> {
    /// Discovery: the window's current native Space.
    Space(SpaceId),
    /// An explicit restore: exactly the workspaces it replaced.
    Workspaces(&'a [VirtualWorkspaceId]),
}

impl LayoutEngine {
    fn saved_window_in_scope(&self, saved: &SavedWindow, scope: MatchScope<'_>) -> bool {
        match scope {
            MatchScope::Workspaces(targets) => targets.contains(&saved.workspace),
            MatchScope::Space(space) => {
                let destination = self.workspaces[saved.workspace].space;
                // A shared workspace carries its windows between native Spaces, while a
                // per-display workspace is defined by the one it belongs to.
                !self.persistence.unresolved_spaces.contains(&destination)
                    && (destination == space
                        || self.workspaces.effective_mode() == WorkspaceMode::Global)
            }
        }
    }

    pub(super) fn reconcile_saved_window(
        &mut self,
        window_store: &mut WindowStore,
        window: WindowId,
        live: &WindowFingerprint,
        scope: MatchScope<'_>,
    ) -> bool {
        let decision = selection::match_window(
            &self.persistence.pending,
            window,
            live,
            window_store.workspace_for_window(window),
            |saved| self.saved_window_in_scope(saved, scope),
        );
        self.discard_saved_windows(decision.discard);
        let Some(selected) = decision.adopt else {
            return false;
        };
        let saved = self.persistence.pending.remove(&selected).expect("selected window is pending");
        self.adopt_saved_window(window_store, selected, window, saved);
        true
    }

    fn adopt_saved_window(
        &mut self,
        window_store: &mut WindowStore,
        old: WindowId,
        live: WindowId,
        saved: SavedWindow,
    ) {
        if let Some(previous) =
            window_store.workspace_for_window(live).filter(|id| *id != saved.workspace)
        {
            self.workspaces[previous].layout_system.remove_window(live);
            self.floating_positions.remove_workspace_window(previous, live);
        }
        self.transfer_persistent_window_identity(old, live);
        self.floating.remove_floating(live);
        self.floating_positions.remove_workspace_window(saved.workspace, live);
        let space = self.workspaces[saved.workspace].space;
        let _ =
            self.workspaces
                .assign_window_to_workspace(window_store, space, live, saved.workspace);
    }

    pub(super) fn discard_saved_window(&mut self, window: WindowId, saved: SavedWindow) {
        let workspace = &mut self.workspaces[saved.workspace];
        workspace.layout_system.remove_window(window);
        if workspace.last_focused() == Some(window) {
            workspace.set_last_focused(None);
        }
        if self.floating.last_focus() == Some(window) {
            self.floating.set_last_focus(None);
        }
    }

    pub(super) fn discard_saved_windows(&mut self, windows: Vec<WindowId>) -> usize {
        let count = windows.len();
        for window in windows {
            self.forget_persisted_window(window);
        }
        count
    }

    pub(crate) fn discard_unmatched_candidates_for_app(
        &mut self,
        pid: pid_t,
        discovered_spaces: &[SpaceId],
    ) -> usize {
        if self.persistence.pending.is_empty() {
            return 0;
        }
        if let Some(discoveries) = &mut self.persistence.deferred_discoveries {
            discoveries.push((pid, discovered_spaces.to_vec()));
            return 0;
        }
        let finished = self
            .persistence
            .pending
            .iter_mut()
            .filter_map(|(&window, saved)| {
                (discovered_spaces.contains(&self.workspaces[saved.workspace].space)
                    && saved.finish_discovery(window, pid))
                .then_some(window)
            })
            .collect();
        self.discard_saved_windows(finished)
    }

    /// Catch up on what happened while the topology was unknown: windows assigned then, in
    /// discovery's own terms, and then the discoveries that finished.
    pub(super) fn settle_awaited_windows(
        &mut self,
        window_store: &mut WindowStore,
        discoveries: Vec<(pid_t, Vec<SpaceId>)>,
    ) {
        let assigned: Vec<_> = (window_store.iter_windows())
            .filter_map(|(window, state)| {
                let workspace = window_store.workspace_for_window(window)?;
                Some((window, WindowFingerprint::of(window, state), workspace))
            })
            .collect();
        for (window, live, workspace) in assigned {
            let scope = MatchScope::Space(self.workspaces[workspace].space);
            if self.is_restoring()
                && self.reconcile_saved_window(window_store, window, &live, scope)
            {
                let owner = window_store.workspace_for_window(window).unwrap_or(workspace);
                self.add_window_to_layout(window_store, self.workspaces[owner].space, window);
            }
        }
        for (pid, spaces) in discoveries {
            self.discard_unmatched_candidates_for_app(pid, &spaces);
        }
    }

    /// A stale WindowServer id is not enough to reject a candidate: the same application may have
    /// restarted and can still supply a fuzzy match. Only candidates with neither a running
    /// application nor an exact live window are removed, so the per-window query runs only for a
    /// window whose application is not running.
    pub(super) fn discard_unmatchable_startup_candidates(
        &mut self,
        mut window_server_identity_exists: impl FnMut(WindowId, u32) -> bool,
        mut running_bundle_pids: impl FnMut(&str) -> Vec<pid_t>,
    ) -> usize {
        let mut by_bundle = HashMap::default();
        let mut unmatchable = Vec::new();
        for (&window, saved) in &mut self.persistence.pending {
            let pids = saved
                .fingerprint
                .app_id
                .as_deref()
                .map(|app_id| {
                    by_bundle
                        .entry(app_id)
                        .or_insert_with(|| running_bundle_pids(app_id))
                        .as_slice()
                })
                .unwrap_or_default();
            if pids.contains(&window.pid) {
                saved.pending_discovery_pids = vec![window.pid];
            } else if !pids.is_empty() {
                saved.pending_discovery_pids = pids.to_vec();
            } else if saved
                .fingerprint
                .window_server_id
                .is_some_and(|id| window_server_identity_exists(window, id))
            {
                saved.pending_discovery_pids = vec![window.pid];
            } else {
                unmatchable.push(window);
            }
        }
        self.discard_saved_windows(unmatchable)
    }
}
