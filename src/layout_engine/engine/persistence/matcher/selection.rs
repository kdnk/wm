// Modified by kdnk for wm on 2026-12-02. Original attribution is preserved in LICENSE.
use std::cmp::Reverse;

use super::{HashMap, SavedWindow, VirtualWorkspaceId, WindowFingerprint, WindowId, pid_t};

pub(super) struct WindowMatch {
    pub(super) adopt: Option<WindowId>,
    pub(super) discard: Vec<WindowId>,
}

/// Exact evidence identifies stale slots even when the destination is outside the restore scope.
pub(super) fn match_window(
    pending: &HashMap<WindowId, SavedWindow>,
    window: WindowId,
    live: &WindowFingerprint,
    assigned: Option<VirtualWorkspaceId>,
    in_scope: impl Fn(&SavedWindow) -> bool,
) -> WindowMatch {
    let exact = pending
        .get(&window)
        .filter(|saved| saved.fingerprint.same_process_window(live))
        .map(|_| window)
        .or_else(|| {
            pending
                .iter()
                .filter(|(_, saved)| saved.fingerprint.same_server_window(live))
                .max_by_key(|(candidate, saved)| {
                    (
                        in_scope(saved),
                        Some(saved.workspace) == assigned,
                        Reverse(**candidate),
                    )
                })
                .map(|(candidate, _)| *candidate)
        });
    let selected = exact.or_else(|| fuzzy_saved_window(pending, window.pid, live, &in_scope));
    let mut discard: Vec<_> = pending
        .iter()
        .filter(|(candidate, saved)| {
            Some(**candidate) != selected
                && (**candidate == window
                    || (exact.is_some()
                        && live.window_server_id.is_some()
                        && saved.fingerprint.window_server_id == live.window_server_id))
        })
        .map(|(candidate, _)| *candidate)
        .collect();
    if let Some(id) = selected
        && !in_scope(&pending[&id])
    {
        discard.push(id);
        return WindowMatch { adopt: None, discard };
    }
    WindowMatch { adopt: selected, discard }
}

/// Size only disambiguates equal titles. A unique title can survive a resize.
fn fuzzy_saved_window(
    pending: &HashMap<WindowId, SavedWindow>,
    pid: pid_t,
    live: &WindowFingerprint,
    in_scope: impl Fn(&SavedWindow) -> bool,
) -> Option<WindowId> {
    let mut closest = None;
    let mut closest_delta = f64::INFINITY;
    for (&window, saved) in pending {
        let fingerprint = &saved.fingerprint;
        if (!saved.pending_discovery_pids.is_empty()
            && !saved.pending_discovery_pids.contains(&pid))
            || !fingerprint.same_known_app(live)
            || !fingerprint.same_title(live)
            || !in_scope(saved)
        {
            continue;
        }
        let delta = fingerprint.size_delta(live);
        if delta < closest_delta {
            closest = Some(window);
            closest_delta = delta;
        } else if delta == closest_delta {
            closest = None;
        }
    }
    closest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_window_outside_scope_prevents_adopting_a_lookalike() {
        let home: VirtualWorkspaceId = slotmap::KeyData::from_ffi(1).into();
        let away: VirtualWorkspaceId = slotmap::KeyData::from_ffi(2).into();
        let live = WindowId::new(7, 1);
        let duplicate = WindowId::new(7, 2);
        let lookalike = WindowId::new(7, 3);
        let fingerprint = WindowFingerprint {
            window_server_id: Some(10),
            title: Some("Document".into()),
            width: 800.0,
            height: 600.0,
            app_id: Some("test.editor".into()),
        };
        let saved = |workspace, window_server_id| SavedWindow {
            fingerprint: WindowFingerprint {
                window_server_id,
                ..fingerprint.clone()
            },
            workspace,
            pending_discovery_pids: Vec::new(),
        };
        let pending = [
            (live, saved(away, Some(10))),
            (duplicate, saved(home, Some(10))),
            (lookalike, saved(home, None)),
        ]
        .into_iter()
        .collect();

        let decision = match_window(&pending, live, &fingerprint, Some(home), |saved| {
            saved.workspace == home
        });

        assert_eq!(decision.adopt, None);
        assert_eq!(decision.discard, [duplicate, live]);
    }
}
