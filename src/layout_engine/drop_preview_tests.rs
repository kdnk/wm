// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
use objc2_core_foundation::{CGPoint, CGRect, CGSize};

use super::*;
use crate::actor::app::WindowId;
use crate::common::collections::HashMap;
use crate::common::config::GapSettings;
use crate::layout_engine::systems::WindowLayoutConstraints;

const ACTIONS: [WindowDropAction; 6] = [
    WindowDropAction::Swap,
    WindowDropAction::Stack,
    WindowDropAction::Insert(Direction::Left),
    WindowDropAction::Insert(Direction::Right),
    WindowDropAction::Insert(Direction::Up),
    WindowDropAction::Insert(Direction::Down),
];

fn w(idx: u32) -> WindowId { WindowId::new(1, idx) }

fn screen() -> CGRect { CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1200.0, 800.0)) }

fn calculated_source<S: LayoutSystem>(system: &S, layout: LayoutId, source: WindowId) -> CGRect {
    system
        .calculate_layout(
            layout,
            screen(),
            0.0,
            &HashMap::<WindowId, WindowLayoutConstraints>::default(),
            &GapSettings::default(),
            Default::default(),
        )
        .into_iter()
        .find_map(|(window, frame)| (window == source).then_some(frame))
        .expect("source frame after successful drop")
}

fn verify_actions(
    baseline: &LayoutSystemKind,
    layout: LayoutId,
    source: WindowId,
    target: WindowId,
) {
    let before = format!("{baseline:?}");
    for action in ACTIONS {
        let mut preview_copy = baseline.preview_clone().unwrap();
        let mut committed = baseline.preview_clone().unwrap();
        let preview_available = preview_copy.apply_window_drop(layout, source, target, action);
        assert_eq!(
            preview_available,
            committed.apply_window_drop(layout, source, target, action),
            "availability differs for {action:?}"
        );
        if !preview_available {
            continue;
        }
        assert_eq!(
            calculated_source(&preview_copy, layout, source),
            calculated_source(&committed, layout, source),
            "preview differs for {action:?}"
        );
    }
    assert_eq!(format!("{baseline:?}"), before, "preview mutated live layout");
}

fn populate(system: &mut LayoutSystemKind) -> LayoutId {
    let layout = system.create_layout();
    for window in [w(1), w(2), w(3), w(4)] {
        system.add_window_after_selection(layout, window);
    }
    layout
}

#[test]
fn previews_match_committed_frames_for_every_layout_and_action() {
    for mut system in [LayoutSystemKind::Scrolling(ScrollingLayoutSystem::default())] {
        let layout = populate(&mut system);
        verify_actions(&system, layout, w(4), w(2));
    }
}

#[test]
fn move_drop_matches_keyboard_move_without_mutating_preview_source() {
    for mut system in [LayoutSystemKind::Scrolling(ScrollingLayoutSystem::default())] {
        let layout = populate(&mut system);
        let before = format!("{system:?}");
        let mut preview = system.preview_clone().unwrap();
        let mut keyboard = system.preview_clone().unwrap();
        let moved =
            preview.apply_window_drop(layout, w(2), w(2), WindowDropAction::Move(Direction::Right));
        assert!(keyboard.select_window(layout, w(2)));
        assert_eq!(moved, keyboard.move_selection(layout, Direction::Right));
        assert_eq!(format!("{preview:?}"), format!("{keyboard:?}"));
        assert_eq!(format!("{system:?}"), before);
    }
}

#[test]
fn drop_preview_marks_same_slot_edge_inserts_and_real_moves() {
    use crate::common::config::{
        LayoutMode, LayoutSettings, StackLineSettings, VirtualWorkspaceSettings,
    };
    use crate::model::WindowStore;
    use crate::sys::screen::SpaceId;

    let settings = LayoutSettings {
        mode: LayoutMode::Scrolling,
        ..Default::default()
    };
    let mut engine = LayoutEngine::new(&VirtualWorkspaceSettings::default(), &settings, None);
    let mut store = WindowStore::default();
    let space = SpaceId::new(1);
    let _ = engine.handle_event(&mut store, LayoutEvent::SpaceExposed(space, screen().size));
    for idx in 1..=3 {
        let _ = engine.handle_event(&mut store, LayoutEvent::WindowAdded(space, w(idx)));
    }
    let stack_line = StackLineSettings::default();
    let same_slot = engine
        .drop_preview_frame(
            space,
            w(1),
            w(2),
            screen(),
            WindowDropAction::Insert(Direction::Left),
            screen(),
            None,
            &stack_line,
        )
        .unwrap();
    assert!(same_slot.same_slot);

    let real_column_move = engine
        .drop_preview_frame(
            space,
            w(1),
            w(3),
            screen(),
            WindowDropAction::Insert(Direction::Left),
            screen(),
            None,
            &stack_line,
        )
        .unwrap();
    assert!(!real_column_move.same_slot);

    let vertical_split = engine
        .drop_preview_frame(
            space,
            w(1),
            w(2),
            screen(),
            WindowDropAction::Insert(Direction::Up),
            screen(),
            None,
            &stack_line,
        )
        .unwrap();
    assert!(!vertical_split.same_slot);
}
