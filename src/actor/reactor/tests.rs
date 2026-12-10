// Modified by kdnk for wm on 2026-11-15. Original attribution is preserved in LICENSE.
use objc2_core_foundation::{CGPoint, CGSize};
use test_log::test;

use super::testing::*;
use super::*;
use crate::actor::app::{AppThreadHandle, Request, pid_t};
use crate::actor::wm_controller::WmEvent;
use crate::common::config::{LayoutMode, WorkspaceSelector};
use crate::layout_engine::systems::LayoutSystem;
use crate::layout_engine::{Direction, LayoutCommand, LayoutEvent};
use crate::model::window_store::NativeFullscreenTransition;
use crate::sys::app::{AppInfo, WindowInfo};
use crate::sys::geometry::SameAs;
use crate::sys::window_server::NativeTransient::Blocking;
use crate::sys::window_server::WindowServerId;

mod display_recovery;

#[test]
fn rapid_focus_navigation_owns_selection_until_the_native_raise_finishes() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    let mut windows = [1, 2, 3].map(|idx| WindowId::new(1, idx));
    windows.sort_by(|a, b| apps.windows[a].frame.mid().x.total_cmp(&apps.windows[b].frame.mid().x));
    let [left, middle, right] = windows;
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_tx;
    reactor.handle_event(Event::WindowServerFocusChanged(left, space));

    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(middle)
    );
    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(right)
    );
    reactor.handle_event(Event::WindowServerFocusChanged(middle, space));
    assert_eq!(reactor.main_window_tracker.window_server_focus(), Some(middle));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(right)
    );
    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Left));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(middle)
    );

    reactor.handle_event(Event::NativeMouseDown(None));
    reactor.handle_event(Event::WindowServerFocusChanged(left, space));
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(left));
    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
    reactor.handle_event(Event::WindowServerFocusChanged(right, space));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(right)
    );

    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Left));
    while raise_rx.try_recv().is_ok() {}
    reactor.handle_event(Event::WindowServerFocusChanged(right, space));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(right)
    );
}

#[test]
fn reduce_motion_settles_navigation_and_isolates_runtime_preferences() {
    use super::animation::{AnimationManager, AnimationSender};

    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    reactor.config.settings.animate = true;
    reactor.config.settings.layout.scrolling.animate = Some(true);
    reactor.config.settings.layout.scrolling.column_width_ratio = 1.;
    reactor.config.settings.layout.scrolling.preserve_window_sizes = false;
    reactor
        .layout_manager
        .layout_engine
        .set_layout_settings(&reactor.config.settings.layout);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, WindowId::new(1, 1)));
    reactor.update_layout_or_warn(false, false, Some(space));
    apps.simulate_until_quiet(&mut reactor);
    let (sender, receiver) = AnimationSender::channel();
    reactor.animation_tx = Some(sender);
    let mut presenter = AnimationManager::new();
    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
    for message in receiver.commands.try_iter() {
        presenter.handle_message(message);
    }
    presenter.tick_at(Instant::now() + Duration::from_millis(40));
    apps.simulate_events();
    reactor.handle_event(Event::ReduceMotionChanged(true));
    for message in receiver.commands.try_iter() {
        presenter.handle_message(message);
    }
    apps.simulate_events();
    reactor.commit_presentations();
    let selected = reactor.layout_manager.layout_engine.focused_window().unwrap();
    let final_frame = apps.windows[&selected].frame;
    assert!(
        final_frame.min().x >= screen.min().x && final_frame.max().x <= screen.max().x,
        "Reduce Motion must settle the selected window immediately: {final_frame:?}"
    );
    assert!(reactor.config.settings.animate);
    assert_eq!(reactor.config.settings.layout.scrolling.animate, Some(true));
    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
    for message in receiver.commands.try_iter() {
        presenter.handle_message(message);
    }
    presenter.tick_at(Instant::now());
    apps.simulate_events();
    let selected = reactor.layout_manager.layout_engine.focused_window().unwrap();
    let frame = apps.windows[&selected].frame;
    assert!(
        frame.min().x >= screen.min().x && frame.max().x <= screen.max().x,
        "the explicit layout override cannot re-enable animation: {frame:?}"
    );
    reactor.handle_event(Event::ReduceMotionChanged(false));
    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Left));
    let messages: Vec<_> = receiver.commands.try_iter().collect();
    assert!(messages.iter().any(|m| matches!(m, super::animation::Message::Camera(_))));
    for message in messages {
        presenter.handle_message(message);
    }
    presenter.tick_at(Instant::now() + Duration::from_millis(40));
    apps.simulate_events();
    let selected = reactor.layout_manager.layout_engine.focused_window().unwrap();
    let moving = apps.windows[&selected].frame;
    presenter.tick_at(Instant::now() + Duration::from_secs(2));
    apps.simulate_events();
    let settled = apps.windows[&selected].frame;
    assert_ne!(
        moving, settled,
        "disabling Reduce Motion must restore animated travel for later navigation"
    );
    assert!(settled.min().x >= screen.min().x);
    let (_, independent) = test_context();
    assert!(!independent.reduce_motion);
}

#[test]
fn duplicate_space_snapshot_does_not_stop_keyboard_navigation_midway() {
    use super::animation::{AnimationManager, AnimationSender, Message};

    for duplicate in [false, true] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let snapshot =
            forwarded_space_state(make_screen_snapshots(vec![screen], vec![Some(space)]));
        let mut config = reactor.config.clone();
        config.settings.layout.scrolling.column_width_ratio = 1.;
        config.settings.layout.scrolling.animate = Some(true);
        config.settings.layout.scrolling.preserve_window_sizes = false;
        reactor
            .layout_manager
            .layout_engine
            .set_layout_settings(&config.settings.layout);
        reactor.config = config;
        reactor.handle_event(Event::SpaceStateChanged(snapshot.clone()));
        apps.make_app_and_settle(&mut reactor, 1, make_windows(3));

        apps.simulate_until_quiet(&mut reactor);
        reactor.send_layout_event(LayoutEvent::WindowFocused(space, WindowId::new(1, 1)));
        reactor.update_layout_or_warn(false, false, Some(space));
        apps.simulate_until_quiet(&mut reactor);

        let (sender, receiver) = AnimationSender::channel();
        reactor.animation_tx = Some(sender);
        reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
        let target = reactor.layout_manager.layout_engine.focused_window().unwrap();
        assert_ne!(target, WindowId::new(1, 1));
        let mut presenter = AnimationManager::new();
        for message in receiver.commands.try_iter() {
            presenter.handle_message(message);
        }
        let started = Instant::now();
        presenter.tick_at(started + Duration::from_millis(50));
        apps.simulate_events();
        reactor.commit_presentations();
        let midway = test_layout(&mut reactor, space, screen)
            .into_iter()
            .find(|(wid, _)| *wid == target)
            .unwrap()
            .1;
        assert!(
            midway.min().x > screen.min().x
                && midway.min().x < screen.max().x
                && midway.max().x > screen.max().x,
            "snapshot must arrive after the target starts moving but remains clipped: {midway:?}"
        );

        if duplicate {
            reactor.handle_loop_event(Event::SpaceStateChanged(snapshot));
            for message in receiver.commands.try_iter() {
                presenter.handle_message(message);
            }
        }
        presenter.tick_at(started + Duration::from_secs(2));
        presenter.handle_message(Message::Stop(Vec::new()));
        apps.simulate_events();
        reactor.commit_presentations();
        let final_frame = test_layout(&mut reactor, space, screen)
            .into_iter()
            .find(|(wid, _)| *wid == target)
            .unwrap()
            .1;
        let native = apps.windows[&target].frame;
        assert!(
            native.same_as(final_frame),
            "native={native:?}, model={final_frame:?}"
        );
        assert!(
            final_frame.min().x >= screen.min().x && final_frame.max().x <= screen.max().x,
            "keyboard target remained clipped after duplicate={duplicate}: midway={midway:?}, final={final_frame:?}"
        );
    }
}

#[test]
fn startup_ready_waits_for_queryable_authoritative_space_and_fires_once() {
    let mut reactor = test_reactor_with_workspace_count(9);
    reactor.config.settings.default_disable = true;
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    reactor.startup_ready = Some(tx);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);

    reactor.handle_event(space_state_event(vec![screen], vec![None]));
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    assert_eq!(rx.try_recv(), Ok(()));
    assert!(reactor.startup_ready.is_none());
    assert_eq!(reactor.test_default_query_space(), Some(space));
    assert_eq!(reactor.query_workspaces(None).len(), 9);
    assert_eq!(
        reactor.query_layout_state(None, None).unwrap().space_id,
        space.get()
    );

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    assert!(reactor.startup_ready.is_none());
}

#[test]
fn event_outcome_execution_keeps_phase_order() {
    let mut reactor = test_reactor();
    reactor.apply_event_outcome(EventOutcome::default());
    assert_eq!(reactor.event_outcome_phase_trace, [
        "model",
        "frame-writes",
        "layout",
        "raising",
        "focus",
        "ui",
        "broadcasts"
    ]);
}

#[test]
fn geometry_commands_request_arrangement_without_camera_movement() {
    let (mut reactor, _, _, _, _, _) = reactor_with_window_on_space1();

    for command in [
        LayoutCommand::MoveNode(Direction::Left),
        LayoutCommand::ResizeWindowBy { amount: 0.1 },
        LayoutCommand::JoinWindow(Direction::Right),
        LayoutCommand::CenterSelection,
    ] {
        let outcome = reactor.dispatch_test_layout_command(command.clone());
        assert_eq!(
            outcome.arrange.passes, 1,
            "{command:?} must reconcile window frames"
        );
    }
}

#[test]
fn scrolling_width_commands_keep_adjacent_windows_together_during_resize() {
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    let left = WindowId::new(1, 1);
    let right = WindowId::new(2, 1);
    for (selected, amount, expected_width) in [(left, -0.1, 400.), (right, 0.1, 600.)] {
        let (mut apps, mut reactor) = test_context();
        let layout = &mut reactor.config.settings.layout;
        layout.gaps = Default::default();
        layout.scrolling.animate = Some(true);
        layout.scrolling.column_width_ratio = 0.5;
        layout.scrolling.preserve_window_sizes = false;
        reactor.layout_manager.layout_engine.set_layout_settings(layout);
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
        apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
        reactor.send_layout_event(LayoutEvent::WindowFocused(space, selected));
        reactor.update_layout_or_warn(false, false, Some(space));
        apps.simulate_until_quiet(&mut reactor);

        let original = apps.windows[&selected].frame;
        assert_eq!(original.size.width, 500.);
        assert_eq!(
            apps.windows[&left].frame.max().x,
            apps.windows[&right].frame.min().x
        );
        crate::sys::window_server::set_cursor_location_override(Some(original.mid()));
        let (sender, receiver) = super::animation::AnimationSender::channel();
        reactor.animation_tx = Some(sender);
        reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount });
        crate::sys::window_server::set_cursor_location_override(None);

        let mut presenter = super::animation::AnimationManager::new();
        for message in receiver.commands.try_iter() {
            presenter.handle_message(message);
        }
        let start = Instant::now();
        for elapsed in [0, 35, 83, 2000] {
            presenter.tick_at(start + Duration::from_millis(elapsed));
            apps.simulate_events();
            let left = apps.windows[&left].frame;
            let right = apps.windows[&right].frame;
            assert!(
                (left.max().x - right.min().x).abs() <= 1.,
                "{elapsed}ms: {left:?}, {right:?}"
            );
            if elapsed == 35 {
                let frame = apps.windows[&selected].frame;
                let width = frame.size.width;
                assert!(width > 500_f64.min(expected_width) && width < 500_f64.max(expected_width));
                assert!(frame.min().x >= screen.min().x && frame.max().x <= screen.max().x);
            }
        }
        assert_eq!(apps.windows[&selected].frame.size.width, expected_width);
    }
}

#[test]
fn scrolling_layout_places_the_next_window_after_the_accepted_width() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1920., 1080.));
    let layout = &mut reactor.config.settings.layout;
    layout.gaps = Default::default();
    layout.scrolling.animate = Some(false);
    layout.scrolling.column_width_ratio = 0.5;
    layout.scrolling.min_column_width_ratio = 0.2;
    layout.scrolling.preserve_window_sizes = false;
    reactor.layout_manager.layout_engine.set_layout_settings(layout);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let mut windows = [WindowId::new(1, 1), WindowId::new(1, 2)];
    windows.sort_by(|a, b| apps.windows[a].frame.min().x.total_cmp(&apps.windows[b].frame.min().x));
    let [left, right] = windows;
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, left));
    reactor.update_layout_or_warn(false, false, Some(space));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(apps.windows[&left].frame.size.width, 960.);

    reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: -0.25 });
    let mut events = apps.simulate_events();
    let (frame, txid) = events
        .iter_mut()
        .find_map(|event| match event {
            Event::WindowFrameChanged(window, frame, Some(txid), Requested(true), _)
                if *window == left =>
            {
                Some((frame, *txid))
            }
            _ => None,
        })
        .expect("left window received a resize request");
    assert_eq!(frame.size.width, 480.);
    frame.size.width = 500.;
    apps.windows.get_mut(&left).unwrap().frame = *frame;
    events.push(Event::WindowWidthAdjusted {
        window: left,
        txid,
        requested: 480.,
        accepted: 500.,
    });
    reactor.handle_events(events);
    apps.simulate_until_quiet(&mut reactor);

    let left_frame = apps.windows[&left].frame;
    let right_frame = apps.windows[&right].frame;
    assert_eq!(left_frame.size.width, 500.);
    assert_eq!(left_frame.max().x, right_frame.min().x);

    reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: -0.05 });
    apps.simulate_until_quiet(&mut reactor);
    let left_frame = apps.windows[&left].frame;
    assert!(left_frame.size.width < 480.);
    assert_eq!(left_frame.max().x, apps.windows[&right].frame.min().x);
}

#[test]
fn no_op_layout_command_does_not_schedule_arrange() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

    let outcome = reactor.dispatch_test_layout_command(LayoutCommand::MoveFocus(Direction::Left));

    assert_eq!(outcome.arrange.passes, 0);
    assert_eq!(outcome.layout_responses.len(), 1);
    let before = reactor.layout_update_count;
    reactor.apply_event_outcome(outcome);
    assert_eq!(reactor.layout_update_count, before);
}

#[test]
fn combined_inventory_geometry_changes_arrange_and_notify_once() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    apps.requests();
    let (tx, rx) = super::animation::AnimationSender::channel();
    reactor.animation_tx = Some(tx);
    reactor.config.settings.animate = true;
    let (tx, mut broadcasts) = crate::actor::channel();
    reactor.communication_manager.event_broadcaster = tx;
    let windows: Vec<_> = (1..=3).map(|idx| WindowId::new(1, idx)).collect();
    let observed = windows
        .iter()
        .map(|&wid| {
            let mut info = reactor.state.windows.window(wid).unwrap().info.clone();
            info.frame.origin.x += 40.0;
            (wid, info)
        })
        .collect();
    let before = reactor.layout_update_count;
    reactor.discover_test_windows(1, observed, windows.clone());
    assert_eq!(reactor.layout_update_count - before, 1);
    let message = rx.commands.try_recv().expect("animation command");
    assert!(matches!(message, super::animation::Message::Camera(_)));
    assert!(rx.commands.try_recv().is_err(), "duplicate animation command");
    let mut presenter = super::animation::AnimationManager::new();
    presenter.handle_message(message);
    presenter.tick_at(Instant::now() + Duration::from_secs(1));
    let mut written = HashSet::default();
    for request in apps.requests() {
        match request {
            Request::SetWindowFrames(frames, ..) => {
                written.extend(frames.into_iter().map(|(wid, _)| wid))
            }
            Request::InteractiveFramesPending(queue) => {
                queue.drain_with(|wid, _, _, _, _, _, _| {
                    written.insert(wid);
                })
            }
            _ => {}
        }
    }
    assert_eq!(written, windows.into_iter().collect());
    assert_eq!(
        std::iter::from_fn(|| broadcasts.try_recv().ok())
            .filter(|(_, event)| matches!(event, BroadcastEvent::LayoutChanged { .. }))
            .count(),
        1
    );
}

#[test]
fn secondary_arrangement_only_updates_a_space_outside_primary_scope() {
    for (scope, expected) in [
        (None, 1),
        (Some(SpaceId::new(1)), 1),
        (Some(SpaceId::new(2)), 2),
    ] {
        let (mut reactor, _, _, source, _, _, _) = reactor_with_window_on_space1_two_displays();
        let mut outcome = EventOutcome::layout_changed(false).with_arrange_space_scope(scope);
        outcome.arrange.secondary_space_scope = Some(source);
        let before = reactor.layout_update_count;
        reactor.apply_event_outcome(outcome);
        assert_eq!(reactor.layout_update_count - before, expected);
    }
}

#[test]
fn membership_removal_events_retile_once_and_ignore_repeated_notifications() {
    for kind in 0..3 {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
        let removed = WindowId::new(1, 2);
        let wsid = reactor.test_window_server_id(removed);
        let event = || match kind {
            0 => Event::WindowMinimized(removed),
            1 => Event::WindowDestroyed(removed),
            _ => Event::WindowClosed(wsid),
        };
        let before = reactor.layout_update_count;
        reactor.handle_event(event());
        assert_eq!(reactor.layout_update_count - before, 1, "{:?}", event());
        reactor.handle_event(event());
        assert_eq!(reactor.layout_update_count - before, 1);
        apps.simulate_until_quiet(&mut reactor);
        let layout = test_layout(&mut reactor, space, screen);
        assert_eq!(layout.len(), 1);
        assert_eq!(layout[0].0, WindowId::new(1, 1));
        assert!(apps.windows[&layout[0].0].frame.same_as(layout[0].1));
    }
}

#[test]
fn inventory_does_not_replace_geometry_owned_by_pending_wm_transaction() {
    let (mut reactor, wid, wsid, _, _, frame) = reactor_with_window_on_space1();
    reactor.discover_test_windows(
        wid.pid,
        vec![(wid, make_window_info(frame, Some(wsid), "Window", None))],
        vec![wid],
    );
    let frame = reactor.state.windows.window(wid).unwrap().frame_monotonic;
    let layout_updates = reactor.layout_update_count;

    let mut target = frame;
    target.origin.x = 200.0;
    let txid = reactor.transaction_manager.generate_next_txid(wsid);
    reactor.transaction_manager.store_txid(wsid, txid, target);

    let mut parked = frame;
    parked.origin.x += frame.size.width;
    reactor.discover_test_windows(
        wid.pid,
        vec![(wid, make_window_info(parked, Some(wsid), "Window", None))],
        vec![wid],
    );

    assert!(
        reactor.state.windows.window(wid).unwrap().frame_monotonic.same_as(frame),
        "inventory must not feed a transient Wm-owned frame back into model geometry"
    );
    assert_eq!(reactor.transaction_manager.get_target_frame(wsid), Some(target));
    assert_eq!(
        reactor.layout_update_count, layout_updates,
        "a passive inventory refresh must not schedule another arrange"
    );

    reactor.transaction_manager.clear_target_for_window(wsid);
    reactor.discover_test_windows(
        wid.pid,
        vec![(wid, make_window_info(parked, Some(wsid), "Window", None))],
        vec![wid],
    );
    assert!(
        reactor.state.windows.window(wid).unwrap().frame_monotonic.same_as(frame),
        "after inventory geometry becomes authoritative, arrange must restore the tiled frame"
    );
    assert_eq!(
        reactor.transaction_manager.get_target_frame(wsid),
        Some(frame),
        "the authoritative inventory change must trigger a corrective frame transaction"
    );
    assert_eq!(
        reactor.layout_update_count,
        layout_updates + 1,
        "an authoritative inventory geometry change must still arrange once"
    );
}

#[test]
fn layout_query_exposes_active_and_inactive_workspace_container_trees() {
    let mut reactor = test_reactor();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.send_layout_event(LayoutEvent::SpaceExposed(space, screen.size));
    reactor.send_layout_event(LayoutEvent::WindowAdded(space, WindowId::new(42, 1)));
    reactor.send_layout_event(LayoutEvent::WindowAdded(space, WindowId::new(42, 2)));

    let state = reactor.query_layout_state(None, None).expect("layout state");
    assert_eq!(state.space_id, space.get());
    assert!(state.is_active_workspace);
    assert_eq!(
        state.selected_window,
        state.container_tree.children[1].children[0].window_id
    );
    assert_eq!(
        state.container_tree.node_type,
        wm_protocol::ContainerNodeType::Container
    );
    assert_eq!(state.container_tree.children.len(), 2);
    assert!(state.container_tree.frame.size.width > 0.0);
    assert!(state.container_tree.frame.size.height > 0.0);
    assert!(state.container_tree.children.iter().all(|node| node.frame.size.width > 0.0));
    assert!(state.container_tree.children.iter().all(|node| node.frame.size.height > 0.0));
    assert_eq!(
        state
            .container_tree
            .children
            .iter()
            .flat_map(|column| &column.children)
            .filter(|node| node.window_id.is_some())
            .count(),
        2
    );

    let original_workspace = state.workspace_id;
    reactor.handle_test_layout_command(LayoutCommand::NextWorkspace(Some(false)));
    let inactive = reactor
        .query_layout_state(Some(space.get()), Some(original_workspace))
        .expect("inactive workspace layout state");
    assert!(!inactive.is_active_workspace);
    assert_eq!(inactive.workspace_id, original_workspace);
    assert!(reactor.query_layout_state(Some(space.get()), Some(usize::MAX)).is_none());
}

#[test]
fn config_reload_propagates_non_keybinding_changes_to_wm_controller() {
    let mut reactor = test_reactor();
    let (wm_tx, mut wm_rx) = actor::channel();
    reactor.communication_manager.wm_sender = Some(wm_tx);

    let mut updated = reactor.config.clone();
    updated.settings.focus_follows_mouse = !updated.settings.focus_follows_mouse;
    updated.settings.mouse_follows_focus = !updated.settings.mouse_follows_focus;
    updated.settings.mouse_hides_on_focus = !updated.settings.mouse_hides_on_focus;

    reactor.handle_event(Event::ConfigUpdated(updated.clone()));

    let (_, event) = wm_rx.try_recv().expect("config update should reach wm controller");
    let WmEvent::ConfigUpdated(actual) = event else {
        panic!("expected config update, got {event:?}");
    };
    assert_eq!(
        actual.settings.focus_follows_mouse,
        updated.settings.focus_follows_mouse
    );
    assert_eq!(
        actual.settings.mouse_follows_focus,
        updated.settings.mouse_follows_focus
    );
    assert_eq!(
        actual.settings.mouse_hides_on_focus,
        updated.settings.mouse_hides_on_focus
    );
}

#[test]
fn it_ignores_stale_resize_events() {
    let (mut apps, mut reactor) = test_context();
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
        vec![Some(SpaceId::new(1))],
    ));

    reactor.handle_events(apps.make_app(1, make_windows(2)));
    let requests = apps.requests();
    assert!(!requests.is_empty());
    let events_1 = apps.simulate_events_for_requests(requests);

    reactor.handle_events(apps.make_app(2, make_windows(2)));
    assert!(!apps.requests().is_empty());

    for event in dbg!(events_1) {
        reactor.handle_event(event);
    }
    let requests = apps.requests();
    assert!(
        requests.is_empty(),
        "got requests when there should have been none: {requests:?}"
    );
}

#[test]
fn inventory_from_an_older_space_topology_is_discarded_and_retried() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let old_space = SpaceId::new(1);
    let new_space = SpaceId::new(59);
    let pid = 91;
    let wid = WindowId::new(pid, 1);
    let (app_tx, mut app_rx) = actor::channel();

    reactor.handle_event(space_state_event(vec![screen], vec![Some(old_space)]));
    reactor.app_manager.apps.insert(pid, AppState {
        info: AppInfo {
            bundle_id: Some("com.test.stale-inventory".into()),
            localized_name: Some("Stale Inventory".into()),
        },
        handle: AppThreadHandle::new_for_test(app_tx),
    });

    reactor.request_window_inventory(pid);
    let (_, Request::RefreshWindowInventory(stale_token)) =
        app_rx.try_recv().expect("the initial inventory should be requested")
    else {
        panic!("expected a window inventory request");
    };

    reactor.handle_loop_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_loop_event(Event::WindowsDiscovered {
        pid,
        token: stale_token,
        successful: true,
        new: vec![(wid, make_window_info(screen, None, "Late Window", None))],
        known_visible: vec![wid],
    });

    assert!(
        !reactor.state.windows.contains_window(wid),
        "a reply requested for the old Space topology must not mutate window state"
    );
    assert!(!reactor.window_inventory_manager.in_flight.contains_key(&pid));
    assert!(reactor.window_inventory_manager.pending.contains(&pid));
    assert!(app_rx.try_recv().is_err());
    reactor.handle_loop_event(space_state_event(vec![screen], vec![Some(new_space)]));
    let (_, Request::RefreshWindowInventory(fresh_token)) = app_rx
        .try_recv()
        .expect("discarding a stale reply should immediately request a fresh inventory")
    else {
        panic!("expected a replacement window inventory request");
    };
    assert_ne!(fresh_token.request_id, stale_token.request_id);
    assert_ne!(fresh_token.topology_revision, stale_token.topology_revision);
    for token in [stale_token, fresh_token] {
        reactor.handle_loop_event(Event::WindowsDiscovered {
            pid,
            token,
            successful: true,
            new: vec![],
            known_visible: vec![],
        });
        assert_eq!(
            reactor.window_inventory_manager.in_flight.get(&pid),
            (token == stale_token).then_some(&fresh_token)
        );
    }
    assert!(!reactor.window_inventory_manager.pending.contains(&pid));
}

#[test]
fn it_sends_writes_when_stale_read_state_looks_same_as_written_state() {
    let (mut apps, mut reactor) = test_context();
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
        vec![Some(SpaceId::new(1))],
    ));

    reactor.handle_events(apps.make_app(1, make_windows(2)));
    let events_1 = apps.simulate_events();
    let state_1 = apps.windows.clone();
    assert!(!state_1.is_empty());

    for event in events_1 {
        reactor.handle_event(event);
    }
    assert!(apps.requests().is_empty());

    reactor.handle_events(apps.make_app(2, make_windows(1)));
    let _events_2 = apps.simulate_events();

    reactor.handle_event(Event::WindowDestroyed(WindowId::new(2, 1)));
    let _events_3 = apps.simulate_events();
    let state_3 = apps.windows;

    // These should be the same, because we should have resized the first
    // two windows both at the beginning, and at the end when the third
    // window was destroyed.
    for (wid, state) in dbg!(state_1) {
        assert!(state_3.contains_key(&wid), "{wid:?} not in {state_3:#?}");
        assert_eq!(state.frame, state_3[&wid].frame);
    }
}

#[test]
fn it_manages_windows_on_enabled_spaces() {
    let (mut apps, mut reactor) = test_context();
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(SpaceId::new(1))]));

    reactor.handle_events(apps.make_app(1, make_windows(1)));

    let _events = apps.simulate_events();
    let frame = apps.windows.get(&WindowId::new(1, 1)).expect("Window was not resized").frame;
    assert!(full_screen.contains(frame.mid()));
    assert_eq!(frame.size.height, full_screen.size.height);
}

#[test]
fn it_clears_screen_state_when_no_displays_are_reported() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(SpaceId::new(1))]));
    assert_eq!(1, reactor.space_state.screens.len());

    reactor.handle_event(space_state_event(vec![], vec![]));
    assert!(reactor.space_state.screens.is_empty());
    assert_eq!(reactor.raw_command_space(), None);
    assert_eq!(reactor.space_state.menu_bar_space, None);
    assert!(reactor.space_state.display_space_ids.is_empty());

    reactor.handle_event(space_state_event(vec![], vec![]));
    assert!(reactor.space_state.screens.is_empty());
    assert_eq!(reactor.raw_command_space(), None);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(SpaceId::new(1))]));
    assert_eq!(1, reactor.space_state.screens.len());
}

#[test]
fn workspace_command_space_follows_forwarded_space_snapshot() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let old_space = SpaceId::new(1);
    let new_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(old_space)]));
    make_active_app_with_count(&mut apps, &mut reactor, 1, 1, Some(WindowId::new(1, 1)));

    assert_eq!(reactor.workspace_command_space(), Some(old_space));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(new_space)]));

    assert_eq!(
        reactor.workspace_command_space(),
        Some(new_space),
        "workspace commands must follow the forwarded active screen space, not stale main-window space",
    );
}

#[test]
fn forwarded_active_spaces_filter_active_workspace_context() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let inactive_space = SpaceId::new(1);
    let active_space = SpaceId::new(2);

    reactor.handle_event(space_state_event_with(
        vec![left, right],
        vec![Some(inactive_space), Some(active_space)],
        |state| {
            state.active_spaces = [active_space].into_iter().collect();
            state.menu_bar_space = Some(active_space);
            state.command_space = Some(active_space);
        },
    ));

    assert!(!reactor.is_space_active(inactive_space));
    assert!(reactor.is_space_active(active_space));
    assert_eq!(
        reactor.space_state.active_spaces,
        [active_space].into_iter().collect(),
        "the stored forwarded state should reflect the authority's active-space set",
    );
}

#[test]
fn forwarded_space_snapshot_respects_default_disable_policy() {
    let mut reactor = test_reactor();
    reactor.config.settings.default_disable = true;

    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

    assert!(
        !reactor.is_space_active(space),
        "forwarded raw active spaces must still be filtered by default_disable policy"
    );
}

#[test]
fn forwarded_space_snapshot_respects_one_space_policy() {
    let mut reactor = test_reactor();
    reactor.one_space = true;

    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));

    assert!(reactor.is_space_active(space1));
    assert!(
        !reactor.is_space_active(space2),
        "forwarded raw active spaces must not bypass one_space filtering"
    );
}

#[test]
fn forwarded_space_snapshot_respects_toggled_space_activation_policy() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let other_screen = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let other_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![screen, other_screen], vec![
        Some(space),
        Some(other_space),
    ]));
    assert!(reactor.is_space_active(space));

    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::ToggleSpaceActivated,
    )));
    assert!(!reactor.is_space_active(space));

    reactor.handle_event(space_state_event(vec![screen, other_screen], vec![
        Some(space),
        Some(other_space),
    ]));

    assert!(
        !reactor.is_space_active(space),
        "forwarded raw active spaces must not re-enable a space disabled by ToggleSpaceActivated"
    );

    let displays = reactor.query_displays();
    let display = serde_json::to_value(wm_protocol::DisplayData::from(displays[0].clone()))
        .expect("serialize display query");
    assert_eq!(display["is_visible_space"], true);
    assert_eq!(display["is_active_space"], false);
    assert_eq!(display["is_active_context"], true);
    assert_eq!(display["active_space_ids"], serde_json::json!([]));
    assert_eq!(display["inactive_space_ids"], serde_json::json!([1]));
    assert!(displays[1].is_visible_space);
    assert!(displays[1].is_active_space);
    assert!(!displays[1].is_active_context);

    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::ToggleSpaceActivated,
    )));
    assert!(reactor.query_displays()[0].is_active_space);
}

#[test]
fn display_query_accepts_uuid_in_any_ascii_case() {
    let mut reactor = test_reactor();
    let space = SpaceId::new(11);
    let uuid = "A1B2C3D4-E5F6-7890-ABCD-EF1234567890";
    reactor.handle_event(space_state_event_from_screens(vec![ScreenInfo {
        is_builtin: false,
        backing_scale: 1.,
        id: crate::sys::screen::ScreenId::new(0),
        frame: CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.)),
        space: Some(space),
        display_uuid: uuid.into(),
        name: None,
    }]));

    assert_eq!(reactor.query_space_for_display(uuid), Some(space));
    assert_eq!(
        reactor.query_space_for_display(&uuid.to_ascii_lowercase()),
        Some(space)
    );
    assert_eq!(
        reactor.query_space_for_display("A1B2C3D4-E5F6-7890-ABCD-EF1234567891"),
        None
    );
}

#[test]
fn gesture_routes_exclude_disabled_displays_and_clear_when_all_are_disabled() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);
    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));
    let (input_tx, mut input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);
    reactor.update_event_tap_scrolling_availability();
    let initial = input_rx.try_recv().unwrap().1;
    assert!(
        matches!(initial, input::Request::ScrollingAvailabilityChanged(modes) if modes.len() == 2)
    );

    for (space, expected) in [
        (left_space, vec![right_space]),
        (right_space, vec![]),
        (left_space, vec![left_space]),
    ] {
        reactor.space_state.command_space = Some(space);
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::ToggleSpaceActivated,
        )));
        let modes = std::iter::from_fn(|| input_rx.try_recv().ok())
            .filter_map(|(_, request)| match request {
                input::Request::ScrollingAvailabilityChanged(modes) => Some(modes),
                _ => None,
            })
            .last()
            .expect("activation changes must update gesture routing, including an empty set");
        assert_eq!(
            modes.into_iter().map(|(space, _)| space).collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn layout_commands_follow_active_display_space_across_active_displays() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let right = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);
    let source = WindowId::new(1, 1);
    let target_a = WindowId::new(1, 2);
    let target_b = WindowId::new(1, 3);
    let windows = [
        (source, WindowServerId::new(101), left_space, left),
        (target_a, WindowServerId::new(102), right_space, right),
        (target_b, WindowServerId::new(103), right_space, right),
    ];

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));

    reactor.add_test_app(1);

    reactor.send_layout_event(LayoutEvent::SpaceExposed(left_space, left.size));
    reactor.send_layout_event(LayoutEvent::SpaceExposed(right_space, right.size));

    let left_workspace = reactor.test_workspace(left_space, 0);
    let right_workspace = reactor.test_workspace(right_space, 0);

    for (wid, wsid, space, frame) in windows {
        reactor.add_test_window(wid, wsid, Some(space), frame);
        let workspace = if space == left_space {
            left_workspace
        } else {
            right_workspace
        };
        assert!(reactor.assign_test_window_to_workspace(space, wid, workspace));
        reactor.send_layout_event(LayoutEvent::WindowAdded(space, wid));
    }

    reactor.send_layout_event(LayoutEvent::WindowFocused(right_space, target_a));

    assert_eq!(reactor.workspace_command_space(), Some(left_space));
    assert_eq!(reactor.command_context_space(), Some(left_space));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(target_a)
    );

    reactor.handle_test_layout_command(LayoutCommand::NextWindow);

    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(source),
        "non-workspace layout commands should follow the active display space"
    );
}

#[test]
fn workspace_commands_follow_active_display_space_across_active_displays() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let right = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);
    let source = WindowId::new(1, 1);
    let target = WindowId::new(1, 2);
    let windows = [
        (source, WindowServerId::new(201), left_space, left),
        (target, WindowServerId::new(202), right_space, right),
    ];

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));

    reactor.add_test_app(1);

    reactor.send_layout_event(LayoutEvent::SpaceExposed(left_space, left.size));
    reactor.send_layout_event(LayoutEvent::SpaceExposed(right_space, right.size));

    let left_workspaces = reactor.test_workspace_ids(left_space);
    let right_workspaces = reactor.test_workspace_ids(right_space);
    let left_workspace = left_workspaces[0];
    let next_left_workspace = left_workspaces[1];
    let right_workspace = right_workspaces[0];

    for (wid, wsid, space, frame) in windows {
        reactor.add_test_window(wid, wsid, Some(space), frame);
        let workspace = if space == left_space {
            left_workspace
        } else {
            right_workspace
        };
        assert!(reactor.assign_test_window_to_workspace(space, wid, workspace));
        reactor.send_layout_event(LayoutEvent::WindowAdded(space, wid));
    }

    reactor.send_layout_event(LayoutEvent::WindowFocused(right_space, target));

    assert_eq!(reactor.workspace_command_space(), Some(left_space));
    assert_eq!(reactor.command_context_space(), Some(left_space));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(right_space),
        Some(right_workspace)
    );

    reactor.handle_test_layout_command(LayoutCommand::NextWorkspace(None));

    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(left_space),
        Some(next_left_workspace),
        "workspace commands should follow the active display space"
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(right_space),
        Some(right_workspace),
        "workspace commands should not switch the focused window's display when it is not active"
    );
}

#[test]
fn workspace_switch_arrange_is_scoped_to_its_command_space() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let right = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));

    let switch = reactor.dispatch_test_layout_command(LayoutCommand::NextWorkspace(None));
    assert_eq!(switch.arrange.space_scope, Some(left_space));

    let ordinary = reactor.dispatch_test_layout_command(LayoutCommand::NextWindow);
    assert_eq!(ordinary.arrange.space_scope, None);
}

#[test]
fn no_op_workspace_switch_does_not_request_arrangement() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let space = SpaceId::new(1);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

    let already_active = reactor.dispatch_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    assert!(already_active.arrange.passes == 0);
    assert!(already_active.layout_responses.is_empty());

    let missing =
        reactor.dispatch_test_layout_command(LayoutCommand::SwitchToWorkspace(usize::MAX));
    assert!(missing.arrange.passes == 0);
    assert!(missing.layout_responses.is_empty());
}

#[test]
fn scrolling_focus_warps_to_revealed_window() {
    for (ratio, animated, enabled) in [
        (1.0, false, true),
        (1.0, true, true),
        (0.5, false, true),
        (0.5, true, true),
        (1.0, true, false),
    ] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let focused = WindowId::new(1, 2);
        let target = WindowId::new(1, 1);
        let mut config = reactor.config.clone();
        config.settings.layout.scrolling.column_width_ratio = ratio;
        config.settings.layout.scrolling.animate = Some(animated);
        config.settings.layout.scrolling.preserve_window_sizes = false;
        reactor
            .layout_manager
            .layout_engine
            .set_layout_settings(&config.settings.layout);
        reactor.config = config;
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

        make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(focused));
        reactor.send_layout_event(LayoutEvent::WindowFocused(space, focused));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(
            reactor.window_center_on_known_screen(target).is_none(),
            ratio == 1.0
        );
        let (animation_tx, _animation_rx) = super::animation::AnimationSender::channel();
        reactor.animation_tx = Some(animation_tx);
        reactor.config.settings.mouse_follows_focus = enabled;
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        let (input_tx, mut input_rx) = actor::channel();
        reactor.communication_manager.input_tx = Some(input_tx);

        reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Left));

        let (_, raise_manager::Event::RaiseRequest(request)) = raise_rx.try_recv().unwrap() else {
            panic!("expected focus request");
        };
        let (window, warp) = request.focus_window.unwrap();
        assert_eq!(window, target);
        let center = CGPoint::new(if ratio == 1.0 { 450.0 } else { 250.0 }, 500.0);
        let mut warps: Vec<_> = warp.into_iter().collect();
        while let Ok((_, request)) = input_rx.try_recv() {
            match request {
                input::Request::Warp(point) => warps.push(point),
                input::Request::FocusPointer(pointer) => warps.push(pointer.visible.mid()),
                _ => {}
            }
        }
        assert_eq!(
            warps,
            if enabled { vec![center] } else { vec![] },
            "ratio={ratio}, animated={animated}, enabled={enabled}"
        );
        assert!(
            std::iter::from_fn(|| raise_rx.try_recv().ok())
                .all(|(_, event)| matches!(event, raise_manager::Event::MouseRaisesCancelled))
        );
    }
}

#[test]
fn cross_display_workspace_focus_keeps_relative_warp() {
    for mode in [LayoutMode::Scrolling] {
        for enabled in [true, false] {
            let (mut apps, mut reactor, left, right) = two_displays(shared_settings());

            apps.simulate_until_quiet(&mut reactor);
            let mut source_window = make_window(1);
            source_window.frame.origin = CGPoint::new(1100., 100.);
            make_active_app(
                &mut apps,
                &mut reactor,
                2,
                vec![source_window],
                Some(WindowId::new(2, 1)),
            );
            let source_frame =
                reactor.state.windows.window(WindowId::new(2, 1)).unwrap().frame_monotonic;
            assert!(shared_right().contains(source_frame.mid()));
            let target = WindowId::new(1, 1);
            let frame = reactor.state.windows.window(target).unwrap().frame_monotonic;
            reactor.space_state.command_space = Some(right);
            reactor.config.settings.mouse_follows_focus = enabled;
            let (input_tx, mut input_rx) = actor::channel();
            reactor.communication_manager.input_tx = Some(input_tx);
            let (raise_tx, mut raise_rx) = actor::channel();
            reactor.communication_manager.raise_manager_tx = raise_tx;
            let outcome = reactor.dispatch_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
            assert_eq!(outcome.display_switch_warp, Some(left));

            reactor.apply_event_outcome(outcome);

            let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
                .filter_map(|(_, request)| match request {
                    input::Request::Warp(_)
                    | input::Request::FocusPointer(_)
                    | input::Request::WarpRelative { .. } => Some(request),
                    _ => None,
                })
                .collect();
            assert!(
                matches!(warps.as_slice(), [input::Request::WarpRelative { from: Some(from), to }]
                if *from == source_frame && *to == frame),
                "{mode:?}, enabled={enabled}: {warps:?}"
            );
            let (_, raise_manager::Event::RaiseRequest(request)) = raise_rx.try_recv().unwrap()
            else {
                panic!("expected focus request");
            };
            assert_eq!(request.focus_window, Some((target, None)));
            assert!(raise_rx.try_recv().is_err());
        }
    }
}

#[test]
fn only_move_node_requests_post_arrange_mouse_warp() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let focused = WindowId::new(1, 2);

    reactor.config.settings.mouse_follows_focus = true;
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(focused));

    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.main_window(), Some(focused));

    let move_node = reactor.dispatch_test_layout_command(LayoutCommand::MoveNode(Direction::Left));
    assert_eq!(move_node.post_arrange_mouse_warp, Some(focused));

    let move_focus =
        reactor.dispatch_test_layout_command(LayoutCommand::MoveFocus(Direction::Left));
    assert_eq!(move_focus.post_arrange_mouse_warp, None);
}

#[test]
fn command_space_only_snapshot_does_not_trigger_full_space_reconcile() {
    let (mut apps, mut reactor) = test_context();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));

    apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
    assert!(apps.requests().is_empty());

    let event =
        space_state_event_with(vec![left, right], vec![Some(space1), Some(space2)], |state| {
            state.menu_bar_space = Some(space2);
            state.command_space = Some(space2);
        });
    let Event::SpaceStateChanged(snapshot) = event else {
        panic!()
    };
    reactor.handle_event(Event::SpaceStateChanged(snapshot.clone()));
    let before = reactor.window_inventory_manager.in_flight.clone();
    let outcome = reactor.dispatch_workflow(Event::SpaceStateChanged(snapshot)).unwrap();
    assert_eq!(outcome.arrange.passes, 0);
    reactor.apply_event_outcome(outcome);
    assert_eq!(reactor.window_inventory_manager.in_flight, before);
    assert!(reactor.window_inventory_manager.pending.is_empty());

    assert_eq!(reactor.workspace_command_space(), Some(space2));
    assert!(
        apps.requests().is_empty(),
        "changing only command_space should not trigger visible-window refresh or space reconciliation"
    );
}

#[test]
fn active_display_update_only_changes_command_context() {
    let (mut apps, mut reactor) = test_context();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
    assert!(apps.requests().is_empty());

    reactor.handle_event(Event::ActiveDisplayChanged {
        menu_bar_space: Some(right_space),
        command_space: Some(right_space),
    });

    assert_eq!(reactor.workspace_command_space(), Some(right_space));
    assert_eq!(reactor.space_state.menu_bar_space, Some(right_space));
    assert!(
        apps.requests().is_empty(),
        "active-display updates must not trigger window discovery"
    );
}

fn display_focus_context() -> (Reactor, SpaceId, SpaceId) {
    crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| display.take());
    let mut reactor = test_reactor_with_workspace_count(3);
    let (left, right) = (SpaceId::new(1), SpaceId::new(2));
    let frames = [0., 1000.].map(|x| CGRect::new(CGPoint::new(x, 0.), CGSize::new(1000., 1000.)));
    reactor.handle_event(space_state_event(frames.to_vec(), vec![Some(left), Some(right)]));
    (reactor, left, right)
}

fn focus_display_command(selector: DisplaySelector) -> Event {
    Event::Command(Command::Reactor(ReactorCommand::FocusDisplay(selector)))
}

#[test]
fn focus_display_empty_target_routes_workspace_commands_and_return_direction() {
    let (mut reactor, left, right) = display_focus_context();
    let left_workspace = reactor.test_workspace(left, 0);
    let next_right_workspace = reactor.test_workspace(right, 1);
    let outcome = reactor
        .dispatch_workflow(focus_display_command(DisplaySelector::Direction(
            Direction::Right,
        )))
        .unwrap();
    assert_eq!(reactor.raw_command_space(), Some(right));
    assert_eq!(reactor.space_state.menu_bar_space, Some(right));
    crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| {
        assert_eq!(display.borrow().as_deref(), Some("test-display-1"));
    });
    assert_eq!(outcome.mouse_warps, vec![CGPoint::new(1500., 500.)]);
    assert!(outcome.raise_requests.is_empty() && outcome.make_key_windows.is_empty());
    reactor.apply_event_outcome(outcome);
    let engine = &reactor.layout_manager.layout_engine;
    assert!(
        engine
            .workspaces()
            .windows_in_active_workspace(&reactor.state.windows, right)
            .is_empty()
    );
    assert_eq!(engine.focused_window(), None);
    reactor.handle_test_layout_command(LayoutCommand::NextWorkspace(Some(false)));
    let engine = &reactor.layout_manager.layout_engine;
    assert_eq!(engine.workspaces().active_workspace(left), Some(left_workspace));
    assert_eq!(
        engine.workspaces().active_workspace(right),
        Some(next_right_workspace)
    );
    // Resolve the return direction without an intervening native notification.
    reactor.handle_event(focus_display_command(DisplaySelector::Direction(
        Direction::Left,
    )));
    assert_eq!(reactor.raw_command_space(), Some(left));
}

#[test]
fn focus_display_with_window_preserves_selection_raise_and_cursor() {
    for remember_focus in [false, true] {
        let (mut reactor, left, right) = display_focus_context();
        reactor.space_state.screens[1].frame.origin = CGPoint::new(0., 1000.);
        reactor.add_test_app(1);
        reactor.handle_event(Event::ApplicationGloballyActivated(1));
        let window = WindowId::new(1, 1);
        let frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(400., 300.));
        reactor.add_test_window(window, WindowServerId::new(101), Some(left), frame);
        let workspace = reactor.test_workspace(left, 0);
        assert!(reactor.assign_test_window_to_workspace(left, window, workspace));
        reactor.send_layout_event(LayoutEvent::WindowAdded(left, window));
        reactor.layout_manager.layout_engine.commit_workspace_focus(
            &mut reactor.state.windows,
            left,
            remember_focus.then_some(window),
        );
        let center = reactor.state.windows.window(window).unwrap().frame_monotonic.mid();
        reactor.handle_event(focus_display_command(DisplaySelector::Direction(
            Direction::Down,
        )));
        let outcome = reactor
            .dispatch_workflow(focus_display_command(DisplaySelector::Direction(Direction::Up)))
            .unwrap();
        assert_eq!(reactor.raw_command_space(), Some(left));
        assert_eq!(outcome.mouse_warps, vec![center]);
        assert!(matches!(outcome.raise_requests.as_slice(),
            [raise_manager::Event::RaiseRequest(RaiseRequest { focus_window: Some((wid, _)), focus_quiet: Quiet::Yes, .. })]
                if *wid == window));
        reactor.apply_event_outcome(outcome);
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(window)
        );
        reactor.handle_event(focus_display_command(DisplaySelector::Direction(
            Direction::Down,
        )));
        assert_eq!(reactor.raw_command_space(), Some(right));
        reactor.handle_event(Event::WindowServerFocusChanged(window, left));
        assert_eq!(reactor.raw_command_space(), Some(left));
        assert_eq!(reactor.main_window(), Some(window));
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(window)
        );
        reactor.space_state.command_space = Some(right);
        reactor.handle_loop_event(Event::MouseMoved(WindowServerId::new(101)));
        assert_eq!(reactor.raw_command_space(), Some(left));
    }
}

#[test]
fn focus_display_invalid_or_inactive_target_preserves_context() {
    let (mut reactor, left, right) = display_focus_context();
    reactor.handle_event(focus_display_command(DisplaySelector::Index(99)));
    assert_eq!(reactor.raw_command_space(), Some(left));
    reactor.space_state.active_spaces.remove(&right);
    reactor.active_spaces.remove(&right);
    reactor.handle_event(focus_display_command(DisplaySelector::Direction(
        Direction::Right,
    )));
    assert_eq!(reactor.raw_command_space(), Some(left));
    crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| assert!(display.borrow().is_none()));
}

#[test]
fn passive_command_space_change_does_not_override_clicked_window_focus() {
    let (mut apps, mut reactor) = test_context();
    let (raise_manager_tx, mut raise_manager_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_manager_tx;

    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);
    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));

    let mut windows = make_windows(2);
    windows[1].frame.origin = CGPoint::new(1100., 100.);
    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    reactor.handle_events(apps.make_app_with_opts(
        1,
        windows,
        Some(WindowId::new(1, 1)),
        true,
        true,
    ));
    apps.simulate_until_quiet(&mut reactor);

    let old_focus = WindowId::new(1, 1);
    let destination_focus = WindowId::new(1, 2);
    reactor.send_layout_event(LayoutEvent::WindowFocused(right_space, destination_focus));
    reactor.send_layout_event(LayoutEvent::WindowFocused(left_space, old_focus));
    while raise_manager_rx.try_recv().is_ok() {}

    reactor.handle_event(space_state_event_with(
        vec![left, right],
        vec![Some(left_space), Some(right_space)],
        |state| {
            state.menu_bar_space = Some(right_space);
            state.command_space = Some(right_space);
        },
    ));

    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(old_focus),
        "a passive display snapshot must leave focus ownership to the AX click event"
    );
    assert!(
        raise_manager_rx.try_recv().is_err(),
        "a passive active-display change must not raise the workspace's stale selection"
    );

    reactor.handle_event(Event::ApplicationMainWindowChanged(
        1,
        Some(destination_focus),
        Quiet::No,
    ));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(destination_focus),
        "the subsequent AX focus event should select the window that activated the display"
    );
}

#[test]
fn discovery_does_not_replay_another_apps_global_main_window() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    reactor.handle_events(apps.make_app_with_opts(
        1,
        make_windows(1),
        Some(WindowId::new(1, 1)),
        true,
        true,
    ));
    reactor.handle_events(apps.make_app_with_opts(2, make_windows(1), None, false, true));
    apps.simulate_until_quiet(&mut reactor);

    let app_two_window = WindowId::new(2, 1);
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, app_two_window));
    let info = reactor
        .state
        .windows
        .window(app_two_window)
        .expect("app two window should be tracked")
        .info
        .clone();

    reactor.discover_test_windows(2, vec![(app_two_window, info)], vec![app_two_window]);

    assert_eq!(reactor.main_window(), Some(WindowId::new(1, 1)));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(app_two_window),
        "app-scoped discovery must not replay another app's global main window"
    );
}

#[test]
fn discovery_with_new_window_does_not_replay_old_focus() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let old = WindowId::new(1, 1);
    let current = WindowId::new(2, 1);
    let new = WindowId::new(1, 2);
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.handle_events(apps.make_app(1, make_windows(1)));
    reactor.handle_events(apps.make_app(2, make_windows(1)));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, current));

    reactor.discover_test_windows(
        1,
        vec![(new, make_window_info(screen, None, "New window", None))],
        vec![old, new],
    );
    assert_ne!(reactor.layout_manager.layout_engine.focused_window(), Some(old));

    reactor.send_layout_event(LayoutEvent::WindowFocused(space, current));
    let info = reactor.state.windows.window(old).unwrap().info.clone();
    for refreshed in [vec![], vec![(old, info)]] {
        reactor.discover_test_windows(1, refreshed, vec![old, new]);
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(current)
        );
    }

    let newest = WindowId::new(1, 3);
    let newest_wsid = WindowServerId::new(10_003);
    reactor.state.windows.track_window_server_info(WindowServerInfo {
        id: newest_wsid,
        pid: 1,
        layer: 0,
        frame: screen,
        min_frame: CGSize::ZERO,
        max_frame: CGSize::ZERO,
    });
    reactor.mark_test_window_visible_in_space(newest_wsid, space);
    reactor.handle_event(Event::ApplicationMainWindowChanged(1, Some(newest), Quiet::No));
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, current));
    reactor.discover_test_windows(
        1,
        vec![(
            newest,
            make_window_info(screen, Some(newest_wsid), "Newest window", None),
        )],
        vec![old, new, newest],
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(newest)
    );
}

#[test]
fn forwarded_space_state_updates_fullscreen_spaces() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());

    reactor.handle_event(space_state_event_with(
        vec![screen],
        vec![Some(user_space)],
        |state| {
            state.fullscreen_spaces.insert(fullscreen_space);
        },
    ));

    assert!(reactor.space_state.fullscreen_spaces.contains(&fullscreen_space));
}

#[test]
fn queries_prefer_authoritative_active_space_over_stale_command_space() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space1)]));
    reactor.handle_test_workspace_command(space1, &LayoutCommand::SwitchToWorkspace(0));
    reactor.handle_test_workspace_command(space2, &LayoutCommand::SwitchToWorkspace(1));

    reactor.handle_event(space_state_event_with(
        vec![screen],
        vec![Some(space2)],
        |state| state.command_space = Some(space1),
    ));

    assert_eq!(
        reactor.query_active_workspace(None),
        reactor.layout_manager.layout_engine.workspaces().active_workspace(space2),
        "default queries must follow authoritative active space state, not stale command_space"
    );
}

#[test]
fn menu_bar_update_groups_visible_displays_and_keeps_command_topology_scoped() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    reactor.handle_event(space_state_event(vec![right, left, left], vec![
        Some(space2),
        Some(space1),
        None,
    ]));
    reactor.handle_test_workspace_command(space1, &LayoutCommand::SwitchToWorkspace(0));
    reactor.handle_test_workspace_command(space2, &LayoutCommand::SwitchToWorkspace(1));
    let (tx, mut rx) = crate::actor::channel();
    reactor.menu_manager.menu_tx = Some(tx);

    for context in [space1, space2] {
        reactor.space_state.menu_bar_space = Some(context);
        reactor.maybe_send_menu_update();
        let (_, menu_bar::Event::Update(update)) = rx.try_recv().unwrap() else {
            panic!("expected menu update")
        };
        assert_eq!(
            update.displays.iter().map(|display| display.space).collect::<Vec<_>>(),
            [space1, space2]
        );
        assert_eq!(
            update.displays[0].workspaces.iter().position(|ws| ws.is_active),
            Some(0)
        );
        assert_eq!(
            update.displays[1].workspaces.iter().position(|ws| ws.is_active),
            Some(1)
        );
        let expected = reactor.query_workspaces(Some(context));
        assert_eq!(
            update
                .context_workspaces()
                .iter()
                .map(|ws| (&ws.id, ws.index))
                .collect::<Vec<_>>(),
            expected.iter().map(|ws| (&ws.id, ws.index)).collect::<Vec<_>>()
        );
    }
    reactor.space_state.screens.retain(|screen| screen.space == Some(space1));
    reactor.maybe_send_menu_update();
    let (_, menu_bar::Event::Update(update)) = rx.try_recv().unwrap() else {
        panic!("expected menu update")
    };
    assert_eq!(update.displays.len(), 1);
    assert!(update.displays[0].is_active_context);
    reactor.space_state.screens.clear();
    reactor.maybe_send_menu_update();
    let (_, menu_bar::Event::Update(update)) = rx.try_recv().unwrap() else {
        panic!("expected menu update")
    };
    assert!(update.displays.is_empty());
}

#[test]
fn menu_bar_space_prefers_active_menu_bar_display_space() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));

    assert_eq!(reactor.test_default_query_space(), Some(space1));
    assert_eq!(
        reactor.test_resolve_menu_bar_space_with_preferred(Some(space2)),
        Some(space2),
        "menubar updates should follow the display currently hosting the menu bar"
    );
}

#[test]
fn menu_bar_space_falls_back_when_preferred_space_is_not_visible() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let visible_space = SpaceId::new(1);
    let hidden_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(visible_space)]));

    assert_eq!(
        reactor.test_resolve_menu_bar_space_with_preferred(Some(hidden_space)),
        Some(visible_space),
        "menubar updates should fall back to the normal active context if the preferred menubar space is unavailable"
    );
}

#[test]
fn workspace_queries_are_isolated_per_macos_space() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));

    reactor.handle_test_workspace_command(space1, &LayoutCommand::SwitchToWorkspace(0));
    reactor.handle_test_workspace_command(space2, &LayoutCommand::SwitchToWorkspace(1));

    let space1_workspaces = reactor.query_workspaces(Some(space1));
    let space2_workspaces = reactor.query_workspaces(Some(space2));

    assert_eq!(space1_workspaces.iter().filter(|ws| ws.is_active).count(), 1);
    assert_eq!(space2_workspaces.iter().filter(|ws| ws.is_active).count(), 1);
    assert_ne!(
        space1_workspaces.iter().position(|ws| ws.is_active),
        space2_workspaces.iter().position(|ws| ws.is_active),
        "each macOS space must retain its own active virtual workspace state",
    );

    reactor.handle_event(space_state_event(vec![left], vec![Some(space2)]));

    let default_workspaces = reactor.query_workspaces(None);
    assert_eq!(
        default_workspaces.iter().position(|ws| ws.is_active),
        space2_workspaces.iter().position(|ws| ws.is_active),
        "default workspace queries must reflect the currently active macOS space",
    );
}

#[test]
fn best_space_prefers_authoritative_window_server_space_over_geometry() {
    let mut reactor = test_reactor();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(1, 1);
    let wsid = WindowServerId::new(11);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space2)]));
    reactor.insert_test_window(wid, wsid, Some(space1), frame, true);

    // The synthetic ID can collide with a real desktop window in unsandboxed tests.
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![space1.get()]));
    let resolved = reactor.best_space_for_window_id(wid);
    crate::sys::window_server::set_window_spaces_override(wsid, None);
    assert_eq!(resolved, Some(space1));
}

#[test]
fn user_space_window_server_events_preserve_hidden_window_state() {
    let mut reactor = test_reactor();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    let wsid = WindowServerId::new(21);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space1)]));
    reactor.insert_test_window(wid, wsid, Some(space1), frame, true);

    // Keep this synthetic ID independent of the desktop's real WindowServer ID 21.
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![space1.get()]));
    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(true));
    window_server_destroyed(&mut reactor, wsid, space1, SpaceEventKind::User);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);
    crate::sys::window_server::set_window_spaces_override(wsid, None);

    assert!(reactor.state.windows.contains_window(wid));
    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space1));
    assert!(!reactor.state.windows.is_window_visible(wsid));
}

#[test]
fn user_space_window_server_destroyed_removes_window_when_window_server_is_gone() {
    let mut reactor = test_reactor();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    let wsid = WindowServerId::new(22);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space1)]));
    reactor.insert_test_window(wid, wsid, Some(space1), frame, true);
    reactor.state.windows.mark_window_visible(wsid);

    // Supply the absent window's native observations explicitly: synthetic ID 22
    // can belong to a real desktop window with a different space or suitability.
    let outcome = topology_workflow::handle_window_server_destroyed(
        &mut reactor.state,
        &reactor.transaction_manager,
        &mut reactor.drag_manager,
        topology_workflow::WindowServerLifecyclePayload {
            window_server_id: wsid,
            space: space1,
            kind: SpaceEventKind::User,
        },
        topology_workflow::WindowServerDestroyedObservations {
            resolved_space: None,
            active_spaces: reactor.active_spaces.clone(),
            ordered_in: Some(false),
            suitable: Some(false),
        },
    )
    .unwrap();
    reactor.apply_event_outcome(outcome);

    assert!(!reactor.state.windows.contains_window(wid));
    assert_eq!(reactor.state.windows.tracked_window_id(wsid), None);
    assert_eq!(reactor.assigned_space_for_window_id(wid), None);
}

/// Builds a reactor with `space1` active on a screen and a single tiled window
/// (`wid`/`wsid`) assigned to `space1`. `space2` exists with workspaces so it can
/// be a reassignment target. Returns the pieces the `appeared` tests need.
fn reactor_with_window_on_space1() -> (Reactor, WindowId, WindowServerId, SpaceId, SpaceId, CGRect)
{
    let mut reactor = test_reactor();
    let pid = 1;
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new(101);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space1)]));

    reactor.add_test_app(pid);

    let space1_workspace = reactor.test_workspace(space1, 0);
    let _ = reactor.test_workspace_ids(space2);

    reactor.add_test_window(wid, wsid, Some(space1), frame);

    assert!(reactor.assign_test_window_to_workspace(space1, wid, space1_workspace));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));

    (reactor, wid, wsid, space1, space2, frame)
}

fn reactor_with_window_moved_to_space2()
-> (Reactor, WindowId, WindowServerId, SpaceId, SpaceId, CGRect) {
    let mut reactor = test_reactor();
    let pid = 1;
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let screen2 = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let moved_frame = CGRect::new(CGPoint::new(1600., 100.), CGSize::new(800., 600.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new(111);

    reactor.handle_event(space_state_event(vec![screen1, screen2], vec![
        Some(space1),
        Some(space2),
    ]));

    reactor.add_test_app(pid);

    let space1_workspace = reactor.test_workspace(space1, 0);
    let space2_workspace = reactor.test_workspace(space2, 0);

    reactor.add_test_window(wid, wsid, Some(space2), moved_frame);

    assert!(reactor.assign_test_window_to_workspace(space1, wid, space1_workspace));
    assert!(reactor.assign_test_window_to_workspace(space2, wid, space2_workspace));
    let txid = reactor.transaction_manager.generate_next_txid(wsid);
    reactor.transaction_manager.store_txid(wsid, txid, moved_frame);
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));

    (reactor, wid, wsid, space1, space2, moved_frame)
}

fn reactor_with_window_on_space1_two_displays() -> (
    Reactor,
    WindowId,
    WindowServerId,
    SpaceId,
    SpaceId,
    CGRect,
    CGRect,
) {
    let mut reactor = test_reactor();
    let pid = 1;
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let screen2 = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let initial_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new(121);

    reactor.handle_event(space_state_event(vec![screen1, screen2], vec![
        Some(space1),
        Some(space2),
    ]));

    reactor.add_test_app(pid);

    let space1_workspace = reactor.test_workspace(space1, 0);
    let _ = reactor.test_workspace_ids(space2);

    reactor.add_test_window(wid, wsid, Some(space1), initial_frame);

    assert!(reactor.assign_test_window_to_workspace(space1, wid, space1_workspace));

    (reactor, wid, wsid, space1, space2, initial_frame, screen2)
}

fn window_server_appeared(
    reactor: &mut Reactor,
    wsid: WindowServerId,
    space: SpaceId,
    kind: SpaceEventKind,
) {
    SpaceEventHandler::handle_window_server_appeared(reactor, wsid, space, kind);
}

fn window_server_destroyed(
    reactor: &mut Reactor,
    wsid: WindowServerId,
    space: SpaceId,
    kind: SpaceEventKind,
) {
    SpaceEventHandler::handle_window_server_destroyed(
        reactor,
        SpaceEventHandler::WindowServerLifecyclePayload {
            window_server_id: wsid,
            space,
            kind,
        },
    )
    .unwrap();
}

#[test]
fn appeared_waits_for_snapshot_before_reassigning_window_without_pending_wm_move() {
    let (mut reactor, wid, wsid, space1, space2, _frame) = reactor_with_window_on_space1();

    let (spaces_tx, mut spaces_rx) = actor::channel();
    let (wm_tx, _wm_rx) = actor::channel();
    reactor.handle_event(Event::RegisterSenders {
        wm: wm_tx,
        spaces: spaces_tx,
        topology_guard: Default::default(),
    });
    // Native presence requests a snapshot; only that snapshot commits ownership.
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));

    window_server_appeared(&mut reactor, wsid, space2, SpaceEventKind::User);
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    assert!(matches!(
        spaces_rx.try_recv().unwrap().1,
        crate::actor::spaces::Event::ReconcileWindowSpaces
    ));
    reactor.handle_event(space_state_event_with(
        vec![_frame],
        vec![Some(space2)],
        |snapshot| {
            snapshot.membership_complete = true;
            snapshot.active_window_spaces.insert(wsid, space2);
        },
    ));

    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "window without an in-flight Wm move must follow a genuine external space change"
    );
}

#[test]
fn geometry_cross_display_frame_change_waits_for_authoritative_membership() {
    let (mut reactor, wid, wsid, _space1, space2, _initial_frame, screen2) =
        reactor_with_window_on_space1_two_displays();
    let moved_frame = CGRect::new(
        CGPoint::new(screen2.origin.x + 100., 100.),
        CGSize::new(800., 600.),
    );

    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        moved_frame,
        None,
        Requested(false),
        Some(MouseState::Up),
    ));

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(_space1));
    let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
    snapshot.membership_complete = true;
    snapshot.active_window_spaces.insert(wsid, space2);
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "geometry-only cross-display move should update workspace ownership"
    );
    assert_eq!(
        reactor.state.windows.window_server_space(wsid),
        Some(space2),
        "geometry-only cross-display move should update authoritative server space"
    );
}

#[test]
fn matching_wm_frame_clears_pending_target() {
    let (mut reactor, wid, wsid, _space1, _space2, frame) = reactor_with_window_on_space1();
    let target_frame = CGRect::new(
        CGPoint::new(frame.origin.x + 40.0, frame.origin.y + 25.0),
        frame.size,
    );
    let txid = reactor.transaction_manager.generate_next_txid(wsid);
    reactor.transaction_manager.store_txid(wsid, txid, target_frame);

    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        target_frame,
        Some(txid),
        Requested(true),
        Some(MouseState::Up),
    ));

    assert_eq!(
        reactor.transaction_manager.get_target_frame(wsid),
        None,
        "a confirmed Wm frame must clear the pending target"
    );
    assert!(
        reactor
            .state
            .windows
            .window(wid)
            .expect("window should still exist")
            .frame_monotonic
            .same_as(target_frame)
    );

    // AX may adjust a requested frame; cache the accepted geometry but keep the target pending.
    let adjusted_target = CGRect::new(CGPoint::new(80.0, 40.0), frame.size);
    let accepted = CGRect::new(CGPoint::new(81.0, 40.0), frame.size);
    let txid = reactor.transaction_manager.generate_next_txid(wsid);
    reactor.transaction_manager.store_txid(wsid, txid, adjusted_target);
    let outcome = reactor
        .dispatch_workflow(Event::WindowFrameChanged(
            wid,
            accepted,
            Some(txid),
            Requested(true),
            Some(MouseState::Up),
        ))
        .unwrap();
    assert!(reactor.state.windows.window(wid).unwrap().frame_monotonic.same_as(accepted));
    assert_eq!(
        reactor.transaction_manager.get_target_frame(wsid),
        Some(adjusted_target)
    );
    assert!(outcome.arrange.passes == 0 && !outcome.refresh_layout_mode);

    // A user drag beginning during the transaction clears it instead of accepting it blindly.
    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        accepted,
        Some(txid),
        Requested(true),
        Some(MouseState::Down),
    ));
    assert_eq!(reactor.transaction_manager.get_target_frame(wsid), None);
}

#[test]
fn genuine_external_frame_changes_invalidate_layout() {
    let (mut reactor, wid, _wsid, _space1, _space2, frame) = reactor_with_window_on_space1();
    let moved_frame = CGRect::new(
        CGPoint::new(frame.origin.x + 40.0, frame.origin.y + 25.0),
        frame.size,
    );

    let outcome = reactor
        .dispatch_workflow(Event::WindowFrameChanged(
            wid,
            moved_frame,
            None,
            Requested(false),
            Some(MouseState::Up),
        ))
        .unwrap();

    assert!(outcome.arrange.passes > 0);
    assert_eq!(outcome.arrange.passes, 1);
    assert!(outcome.refresh_layout_mode);
}

#[test]
fn width_commands_capture_pointer_side_on_the_command_display() {
    use crate::sys::window_server::set_cursor_location_override;
    struct ResetCursor;
    impl Drop for ResetCursor {
        fn drop(&mut self) { set_cursor_location_override(None); }
    }
    let _reset = ResetCursor;
    for (pointer, right) in [
        (Some(CGPoint::new(750.0, 500.0)), true),
        (Some(CGPoint::new(500.0, 500.0)), true),
        (Some(CGPoint::new(250.0, 500.0)), false),
        (Some(CGPoint::new(1500.0, 500.0)), false),
        (None, false),
    ] {
        let (mut apps, mut reactor, a, _) = two_displays(Default::default());
        let window = WindowId::new(1, 1);
        let mut config = reactor.config.clone();
        config.settings.layout.scrolling.column_width_ratio = 1.0;
        config.settings.layout.scrolling.max_column_width_ratio = 1.0;
        config.settings.layout.scrolling.preset_column_widths = vec![1.0, 0.5];
        config.settings.layout.scrolling.preserve_window_sizes = false;
        reactor
            .layout_manager
            .layout_engine
            .set_layout_settings(&config.settings.layout);
        reactor.config = config;
        reactor.space_state.command_space = Some(a);
        set_cursor_location_override(pointer);
        reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: 1.0 });
        apps.simulate_until_quiet(&mut reactor);
        let full = apps.windows[&window].frame;
        reactor.handle_test_layout_command(LayoutCommand::SwitchPresetColumnWidth {
            backwards: false,
        });
        apps.simulate_until_quiet(&mut reactor);
        let half = apps.windows[&window].frame;
        assert!(half.size.width < full.size.width, "{pointer:?}");
        assert_eq!(
            if right { half.max().x } else { half.origin.x },
            if right { full.max().x } else { full.origin.x },
            "{pointer:?}"
        );
        reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: -0.1 });
        apps.simulate_until_quiet(&mut reactor);
        let smaller = apps.windows[&window].frame;
        assert!(smaller.size.width < half.size.width);
        assert_eq!(
            if right {
                smaller.max().x
            } else {
                smaller.origin.x
            },
            if right { half.max().x } else { half.origin.x },
            "{pointer:?}"
        );
    }
}

#[test]
fn moving_an_expanded_column_between_displays_preserves_its_stored_width() {
    let screens = [shared_left(), shared_right()];
    let spaces = [Some(SpaceId::new(1)), Some(SpaceId::new(2))];
    for home in 0..2 {
        let (mut apps, mut reactor) = test_context();
        let scrolling = &mut reactor.config.settings.layout.scrolling;
        scrolling.expand_single_column = true;
        scrolling.preserve_window_sizes = true;
        scrolling.min_column_width_ratio = 0.1;
        scrolling.max_column_width_ratio = 1.0;
        reactor
            .layout_manager
            .layout_engine
            .set_layout_settings(&reactor.config.settings.layout);
        reactor.handle_event(space_state_event(screens.to_vec(), spaces.to_vec()));

        let mut windows = make_windows(2);
        for window in &mut windows {
            window.frame = CGRect::new(screens[home].origin, CGSize::new(480., 400.));
        }
        apps.make_app_and_settle(&mut reactor, 1, windows);
        let moved = WindowId::new(1, 1);
        assert_eq!(apps.windows[&moved].frame.size.width, 480.);
        for (target, width) in [(1 - home, screens[1 - home].size.width), (home, 480.)] {
            reactor.handle_event(Event::Command(Command::Reactor(
                ReactorCommand::MoveWindowToDisplay {
                    selector: DisplaySelector::Index(target),
                    window_id: Some(1),
                },
            )));
            apps.simulate_until_quiet(&mut reactor);
            let frame = apps.windows[&moved].frame;
            assert!(screens[target].contains(frame.mid()), "{frame:?}");
            assert_eq!(frame.size.width, width, "home={home}, target={target}");
        }
    }
}

#[test]
fn moving_a_tile_back_restores_width_after_destination_limits() {
    let screens = [shared_left(), shared_right()];
    for (home, width, clamped) in [(0, 300., 400.), (1, 1200., 1000.)] {
        let (mut apps, mut reactor) = test_context();
        let scrolling = &mut reactor.config.settings.layout.scrolling;
        scrolling.expand_single_column = false;
        scrolling.preserve_window_sizes = true;
        scrolling.min_column_width_ratio = 0.25;
        scrolling.max_column_width_ratio = 1.0;
        reactor
            .layout_manager
            .layout_engine
            .set_layout_settings(&reactor.config.settings.layout);
        reactor.handle_event(space_state_event(screens.to_vec(), vec![
            Some(SpaceId::new(1)),
            Some(SpaceId::new(2)),
        ]));
        let mut windows = make_windows(1);
        windows[0].frame = CGRect::new(screens[home].origin, CGSize::new(width, 400.));
        apps.make_app_and_settle(&mut reactor, 1, windows);
        let window = WindowId::new(1, 1);
        assert_eq!(apps.windows[&window].frame.size.width, width);

        for (target, expected) in [(1 - home, clamped), (home, width)] {
            reactor.handle_event(Event::Command(Command::Reactor(
                ReactorCommand::MoveWindowToDisplay {
                    selector: DisplaySelector::Index(target),
                    window_id: Some(1),
                },
            )));
            apps.simulate_until_quiet(&mut reactor);
            let frame = apps.windows[&window].frame;
            assert!(screens[target].contains(frame.mid()));
            assert_eq!(frame.size.width, expected, "home={home}, target={target}");
        }
    }
}

#[test]
fn scrolling_display_transfer_ignores_intermediate_native_width() {
    let (mut apps, mut reactor, a, _b) = two_displays(Default::default());
    let window = WindowId::new(1, 1);
    let mut config = reactor.config.clone();
    config.settings.layout.scrolling.column_width_ratio = 0.5;
    config.settings.layout.scrolling.preset_column_widths = vec![0.5];
    config.settings.layout.scrolling.preserve_window_sizes = false;
    reactor
        .layout_manager
        .layout_engine
        .set_layout_settings(&config.settings.layout);
    reactor.config = config;
    reactor.space_state.command_space = Some(a);
    reactor.handle_test_layout_command(LayoutCommand::SwitchPresetColumnWidth { backwards: false });
    apps.simulate_until_quiet(&mut reactor);
    let original_width = apps.windows[&window].frame.size.width;

    for index in [1, 0] {
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWindowToDisplay {
                selector: DisplaySelector::Index(index),
                window_id: Some(1),
            },
        )));
        apps.simulate_until_quiet(&mut reactor);
        let expected = apps.windows[&window].frame;
        // A late AX frame can retain a source/clamped width after landing.
        let intermediate = CGRect::new(
            expected.origin,
            CGSize::new(expected.size.width * 0.8, expected.size.height),
        );
        apps.windows.get_mut(&window).unwrap().frame = intermediate;
        reactor.handle_event(Event::WindowFrameChanged(
            window,
            intermediate,
            None,
            Requested(false),
            Some(MouseState::Up),
        ));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(apps.windows[&window].frame.size.width, expected.size.width);
    }
    assert_eq!(apps.windows[&window].frame.size.width, original_width);
}

#[test]
fn native_frame_changes_only_resize_layout_during_user_drag() {
    for mouse in [MouseState::Up, MouseState::Down] {
        let (mut reactor, wid, _wsid, _space1, _space2, frame) = reactor_with_window_on_space1();
        let resized = CGRect::new(
            frame.origin,
            CGSize::new(frame.size.width + 80.0, frame.size.height + 40.0),
        );

        let outcome = reactor
            .dispatch_workflow(Event::WindowFrameChanged(
                wid,
                resized,
                None,
                Requested(false),
                Some(mouse),
            ))
            .unwrap();

        assert!(outcome.arrange.passes > 0);
        assert_eq!(outcome.arrange.passes, 1);
        assert_eq!(
            outcome.layout_events.iter().any(|event| matches!(
                event, LayoutEvent::WindowResized { wid: window, new_frame, .. }
                    if *window == wid && *new_frame == resized
            )),
            mouse == MouseState::Down
        );
        let before = reactor.layout_update_count;
        reactor.apply_event_outcome(outcome);
        assert_eq!(
            reactor.layout_update_count - before,
            usize::from(mouse == MouseState::Up)
        );
    }
}

#[test]
fn crossing_native_spaces_reconciles_membership_with_one_arrange_pass() {
    let (mut reactor, wid, wsid, _space1, space2, frame, screen2) =
        reactor_with_window_on_space1_two_displays();
    let moved = CGRect::new(
        CGPoint::new(screen2.origin.x + 100.0, frame.origin.y),
        frame.size,
    );

    let outcome = reactor
        .dispatch_workflow(Event::WindowFrameChanged(
            wid,
            moved,
            None,
            Requested(false),
            Some(MouseState::Up),
        ))
        .unwrap();

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(_space1));
    let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
    snapshot.membership_complete = true;
    snapshot.active_window_spaces.insert(wsid, space2);
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space2));
    assert!(outcome.arrange.passes > 0);
    assert_eq!(outcome.arrange.passes, 1);
}

#[test]
fn unmanageable_window_crossing_spaces_is_not_reinserted_into_layout() {
    let mut reactor = test_reactor();
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 800.));
    let screen2 = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 800.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(1, 1);
    let wsid = WindowServerId::new(101);
    let initial_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(500., 400.));
    let moved_frame = CGRect::new(CGPoint::new(1100., 100.), CGSize::new(500., 400.));

    reactor.handle_event(space_state_event(vec![screen1, screen2], vec![
        Some(space1),
        Some(space2),
    ]));
    reactor.add_test_window_with_manageability(wid, wsid, Some(space1), initial_frame, false);

    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        moved_frame,
        None,
        Requested(false),
        Some(crate::sys::event::MouseState::Up),
    ));

    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(wid), None);
    assert!(!has_window_in_layout(&mut reactor, space2, screen2, wid));
}

#[test]
fn restoring_minimized_window_retiles_survivor_without_focus_change() {
    let (mut apps, mut reactor) = test_context();
    reactor.config.settings.layout.scrolling.expand_single_column = true;
    reactor
        .layout_manager
        .layout_engine
        .set_layout_settings(&reactor.config.settings.layout);
    let space = SpaceId::new(1);
    let frame = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![frame], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(2));
    let restored = WindowId::new(2, 1);
    let survivor = WindowId::new(2, 2);
    let original = apps.windows[&survivor].frame;
    reactor.handle_event(Event::WindowMinimized(restored));
    // Apply only frame writes: the simulated app inventory has no minimized state.
    let requests = apps.requests();
    let writes = requests
        .into_iter()
        .filter(|request| matches!(request, Request::SetWindowFrames(..)))
        .collect();
    let events = apps.simulate_events_for_requests(writes);
    reactor.handle_events(events);
    let expanded = apps.windows[&survivor].frame;
    assert!(expanded.size.width > original.size.width);
    apps.requests();

    // The log shows inventory can reconcile restoration before the AX notification.
    let mut info = reactor.state.windows.window(restored).unwrap().info.clone();
    info.is_minimized = false;
    reactor.discover_test_windows(restored.pid, vec![(restored, info)], vec![restored, survivor]);
    reactor.handle_event(Event::WindowDeminiaturized(restored));
    let requests = apps.requests();
    assert!(requests.iter().any(|request| matches!(request,
        Request::SetWindowFrames(frames, ..)
            if frames.iter().any(|(wid, frame)| *wid == survivor && frame.size.width < expanded.size.width)
    )), "restoration must write the survivor's tiled frame without a focus event");
}

#[test]
fn deminiaturize_refreshes_stale_snapshot_without_activation() {
    let (mut reactor, wid, _wsid, space, _other, frame) = reactor_with_window_on_space1();
    reactor.send_layout_event(LayoutEvent::WindowAdded(space, wid));
    reactor.handle_event(Event::WindowMinimized(wid));
    let mut restored_info = reactor.state.windows.window(wid).unwrap().info.clone();
    restored_info.is_minimized = false;
    // Some apps expose a nonstandard AX snapshot while minimized.
    reactor.state.windows.window_mut(wid).unwrap().info.is_standard = false;

    let outcome = reactor.dispatch_workflow(Event::WindowDeminiaturized(wid)).unwrap();
    assert!(outcome.window_inventory_requests.contains(&wid.pid));
    reactor.apply_event_outcome(outcome);
    reactor.on_windows_discovered_with_app_info(
        wid.pid,
        vec![(wid, restored_info)],
        vec![wid],
        None,
    );
    assert!(has_window_in_layout(&mut reactor, space, frame, wid));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space));
}

#[test]
fn events_that_change_no_managed_layout_do_not_arrange() {
    let (mut reactor, wid, wsid, _space1, _space2, frame) = reactor_with_window_on_space1();
    let at = |dx| {
        CGRect::new(
            CGPoint::new(frame.origin.x + dx, frame.origin.y + 25.0),
            frame.size,
        )
    };
    let moved = |wid, frame, txid, requested| {
        Event::WindowFrameChanged(wid, frame, txid, Requested(requested), Some(MouseState::Up))
    };
    let txid = reactor.transaction_manager.generate_next_txid(wsid);
    reactor.transaction_manager.store_txid(wsid, txid, at(40.0));
    // Acknowledged, unchanged, and explicitly requested frames.
    for event in [
        moved(wid, at(40.0), Some(txid), true),
        moved(wid, at(40.0), None, false),
        moved(wid, at(50.0), None, true),
    ] {
        let outcome = reactor.dispatch_workflow(event).unwrap();
        assert!(outcome.arrange.passes == 0 && !outcome.refresh_layout_mode);
    }

    // A stale transaction while a newer target is pending, duplicate minimize
    // edges, and events for unknown windows.
    let current = reactor.transaction_manager.generate_next_txid(wsid);
    reactor.transaction_manager.store_txid(wsid, current, at(40.0));
    let unknown = WindowId::new(wid.pid + 100, wid.idx.get());
    for (case, (event, checked)) in [
        (moved(wid, at(60.0), Some(current.next()), false), true),
        (Event::WindowMinimized(wid), false),
        (Event::WindowMinimized(wid), true),
        (Event::WindowDeminiaturized(wid), false),
        (Event::WindowDeminiaturized(wid), true),
        (Event::WindowMinimized(unknown), true),
        (Event::WindowDeminiaturized(unknown), true),
        (moved(unknown, CGRect::default(), None, false), true),
    ]
    .into_iter()
    .enumerate()
    {
        let passes = reactor.dispatch_workflow(event).unwrap().arrange.passes;
        assert!(!checked || passes == 0, "case {case}");
    }

    // Windows rejected by admission keep lifecycle notifications only.
    let popup = WindowId::new(wid.pid, 2);
    let mut info = make_window(2);
    (info.is_standard, info.is_root) = (false, false);
    let created = reactor
        .dispatch_workflow(Event::WindowCreated(popup, info, None, None))
        .unwrap();
    assert!(created.arrange.passes == 0 && created.refresh_window_notifications);
    let destroyed = reactor.dispatch_workflow(Event::WindowDestroyed(popup)).unwrap();
    assert_eq!(destroyed.arrange.passes, 0);

    // Geometry on an inactive native space.
    reactor.transaction_manager.clear_target_for_window(wsid);
    reactor.set_active_spaces(&[]);
    let inactive = reactor.dispatch_workflow(moved(wid, at(70.0), None, false)).unwrap();
    assert_eq!(inactive.arrange.passes, 0);
}

#[test]
fn dragging_on_the_original_display_supersedes_an_unapplied_keyboard_move() {
    use crate::actor::drag::{DragMotion, MouseButton};

    for (modifier, dx) in [(false, 24.), (true, 24.), (true, 0.)] {
        let (_apps, mut reactor, left, right) = two_displays(Default::default());
        let wid = WindowId::new(1, 1);
        let wsid = reactor.test_window_server_id(wid);
        let frame = reactor.state.windows.window(wid).unwrap().frame_monotonic;
        reactor.mark_test_window_visible_in_space(wsid, left);
        window_server::set_window_spaces_override(wsid, Some(vec![left.get()]));
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWindowToDisplay {
                selector: DisplaySelector::Direction(Direction::Right),
                window_id: None,
            },
        )));
        assert_eq!(reactor.assigned_space_for_window_id(wid), Some(right));
        let transaction = reactor.transaction_manager.get_last_sent_txid(wsid);
        reactor.handle_event(Event::WindowFrameChanged(
            wid,
            frame,
            Some(transaction),
            Requested(true),
            Some(MouseState::Up),
        ));
        window_server::set_window_under_cursor_override(Some(Some(wsid)));
        if modifier {
            reactor.handle_event(Event::ModifierMouseDown {
                button: MouseButton::Left,
                point: frame.mid(),
                window: Some(wsid),
                action: crate::common::config::MouseAction::Move,
            });
            reactor.handle_event(Event::DragMotion(DragMotion {
                point: CGPoint::new(frame.mid().x + dx, frame.mid().y),
            }));
        } else {
            reactor.handle_event(Event::WindowFrameChanged(
                wid,
                CGRect::new(CGPoint::new(frame.origin.x + dx, frame.origin.y), frame.size),
                Some(transaction),
                Requested(false),
                Some(MouseState::Down),
            ));
        }
        reactor.handle_event(Event::MouseUp(MouseButton::Left));
        window_server::set_window_under_cursor_override(None);
        reactor
            .reconcile_authoritative_active_window_snapshot(vec![(wsid, Some(left))], false, &[]);
        window_server::set_window_spaces_override(wsid, None);
        let dragged = dx != 0.;
        assert_eq!(
            has_window_in_layout(&mut reactor, left, shared_left(), wid),
            dragged
        );
        assert_eq!(
            has_window_in_layout(&mut reactor, right, shared_right(), wid),
            !dragged
        );
    }
}

#[test]
fn unrelated_native_resize_does_not_steal_a_cross_display_drag() {
    let (mut reactor, source, _, left, right, frame, right_screen) =
        reactor_with_window_on_space1_two_displays();
    let other = WindowId::new(source.pid, 2);
    let workspace = reactor.state.windows.workspace_for_window(source).unwrap();
    reactor.add_test_window(other, WindowServerId::new(122), Some(left), frame);
    assert!(reactor.assign_test_window_to_workspace(left, other, workspace));
    reactor.send_layout_event(LayoutEvent::WindowAdded(left, source));
    reactor.send_layout_event(LayoutEvent::WindowAdded(left, other));

    let moved = CGRect::new(CGPoint::new(right_screen.min().x + 100., 100.), frame.size);
    let changed = |window, frame| {
        Event::WindowFrameChanged(window, frame, None, Requested(false), Some(MouseState::Down))
    };
    reactor.handle_event(changed(source, moved));
    let mut resized = reactor.state.windows.window(other).unwrap().frame_monotonic;
    resized.size.width += 80.;
    reactor.handle_event(changed(other, resized));
    window_server::set_window_under_cursor_override(Some(None));
    reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
    window_server::set_window_under_cursor_override(None);

    assert_eq!(reactor.assigned_space_for_window_id(source), Some(right));
    assert_eq!(reactor.assigned_space_for_window_id(other), Some(left));
}

#[test]
fn native_membership_before_ax_move_keeps_the_pressed_tile_until_release() {
    use crate::actor::drag::{MouseButton, PreviewAnchor};
    let (mut reactor, window, server, left, right, _, right_screen) =
        reactor_with_window_on_space1_two_displays();
    let observed = window_server::window_frame(server).unwrap();
    let start = CGRect::new(right_screen.origin, observed.size);
    reactor.reassign_window_to_authoritative_space(window, right, false);
    reactor.handle_event(Event::NativeMouseDown(Some((server, start))));
    let point = CGPoint::new(observed.min().x + 120., observed.min().y + 12.);
    window_server::set_cursor_location_override(Some(point));
    window_server::set_window_spaces_override(server, Some(vec![left.get()]));
    reactor.reconcile_authoritative_active_window_snapshot(vec![(server, Some(left))], false, &[]);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(right));
    let preview = reactor.drag_manager.actor.preview_target().unwrap();
    assert!(matches!(preview.anchor, PreviewAnchor::Display(space) if space == left));
    window_server::set_window_under_cursor_override(Some(None));
    reactor.handle_event(Event::MouseReleased {
        button: MouseButton::Left,
        point,
    });
    window_server::set_window_under_cursor_override(None);
    window_server::set_window_spaces_override(server, None);
    window_server::set_cursor_location_override(None);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(left));
}

#[test]
fn content_drag_across_displays_keeps_a_stationary_window_in_place() {
    use crate::actor::drag::{DragMotion, MouseButton};
    let (mut reactor, window, server, left, _, _, right_screen) =
        reactor_with_window_on_space1_two_displays();
    let frame = window_server::window_frame(server).unwrap();
    let point = right_screen.mid();
    reactor.handle_event(Event::NativeMouseDown(Some((server, frame))));
    reactor.handle_event(Event::DragMotion(DragMotion { point }));
    assert!(!reactor.drag_manager.actor.is_active());
    window_server::set_window_under_cursor_override(Some(None));
    reactor.handle_event(Event::MouseReleased {
        button: MouseButton::Left,
        point,
    });
    window_server::set_window_under_cursor_override(None);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(left));
}

#[test]
fn native_drag_tracks_the_pointer_before_finishing_the_first_ax_move() {
    use std::sync::atomic::Ordering;

    use crate::actor::drag::{DragMotion, PreviewAnchor};

    let (mut reactor, window, _, left, right, start, right_screen) =
        reactor_with_window_on_space1_two_displays();
    reactor.send_layout_event(LayoutEvent::WindowAdded(left, window));
    let moved = CGRect::new(CGPoint::new(start.min().x + 8., start.min().y), start.size);
    let point = CGPoint::new(start.min().x + 24., start.min().y + 12.);
    window_server::set_cursor_location_override(Some(point));
    let outcome = reactor
        .dispatch_workflow(Event::WindowFrameChanged(
            window,
            moved,
            None,
            Requested(false),
            Some(MouseState::Down),
        ))
        .unwrap();
    window_server::set_cursor_location_override(None);

    assert!(
        reactor.drag_manager.native_motion_active.load(Ordering::Acquire),
        "a crossing during the first AX move must reach the event tap"
    );
    assert_eq!(reactor.drag_manager.actor.pointer(), Some(point));
    reactor.apply_event_outcome(outcome);
    reactor.handle_event(Event::DragMotion(DragMotion { point: right_screen.mid() }));
    let preview = reactor.drag_manager.actor.preview_target().unwrap();
    assert!(matches!(preview.anchor, PreviewAnchor::Display(space) if space == right));
}

#[test]
fn native_drag_across_stacked_displays_commits_only_on_release() {
    use crate::actor::drag::{DragMotion, MouseButton, PreviewAnchor};

    let external = SpaceId::new(1);
    let built_in = SpaceId::new(2);
    let external_screen = CGRect::new(CGPoint::ZERO, CGSize::new(2560., 1440.));
    let built_in_screen = CGRect::new(CGPoint::new(416., 1480.), CGSize::new(1800., 1129.));
    let window = WindowId::new(1, 1);
    let server = WindowServerId::new(121);
    let external_edge = CGPoint::new(736., 1435.);
    let built_in_edge = CGPoint::new(736., 1485.);
    let built_in_return = CGPoint::new(736., 1527.);
    let to_external = (built_in, built_in_screen, external, external_screen);
    let to_built_in = (external, external_screen, built_in, built_in_screen);

    for (
        (source, source_screen, destination, destination_screen),
        edge,
        release,
        observed,
        expected,
    ) in [
        (to_external, external_edge, external_edge, external, external),
        (to_external, external_edge, external_edge, built_in, external),
        (to_external, external_edge, built_in_return, external, built_in),
        (to_built_in, built_in_edge, built_in_edge, external, built_in),
    ] {
        let frame = CGRect::new(
            CGPoint::new(416., source_screen.min().y),
            CGSize::new(640., source_screen.size.height),
        );
        let held_y = if source == built_in {
            external_edge.y - 11.0
        } else {
            60.0
        };
        let held = CGRect::new(CGPoint::new(frame.min().x, held_y), frame.size);
        assert!(source_screen.contains(held.mid()));
        assert!(destination_screen.contains(edge));
        let mut reactor = test_reactor();
        let screens = || vec![external_screen, built_in_screen];
        let spaces = || vec![Some(external), Some(built_in)];
        let snapshot = |space| {
            space_state_event_with(screens(), spaces(), |state| {
                state.active_window_spaces.insert(server, space);
                state.membership_complete = true;
            })
        };
        reactor.handle_event(space_state_event(screens(), spaces()));
        reactor.add_test_app(window.pid);
        let workspace = reactor.test_workspace(source, 0);
        let _ = reactor.test_workspace_ids(destination);
        reactor.add_test_window(window, server, Some(source), frame);
        assert!(reactor.assign_test_window_to_workspace(source, window, workspace));
        reactor.send_layout_event(LayoutEvent::WindowAdded(source, window));

        reactor.handle_event(Event::WindowFrameChanged(
            window,
            held,
            None,
            Requested(false),
            Some(MouseState::Down),
        ));
        window_server::set_window_spaces_override(server, Some(vec![observed.get()]));
        reactor.handle_event(snapshot(observed));
        assert!(!has_window_in_layout(
            &mut reactor,
            destination,
            destination_screen,
            window
        ));
        reactor.handle_event(Event::DragMotion(DragMotion { point: edge }));
        let preview = reactor
            .drag_manager
            .actor
            .preview_target()
            .expect("the destination must show an insertion preview before release");
        assert!(matches!(preview.anchor, PreviewAnchor::Display(space) if space == destination));
        let preview = preview.preview_area;
        assert!(destination_screen.contains(preview.mid()));
        assert_eq!(
            reactor.assigned_space_for_window_id(window),
            Some(source),
            "the source tile must stay in place while the button is held"
        );
        if expected == source {
            reactor.handle_event(Event::DragMotion(DragMotion { point: release }));
            assert_eq!(reactor.drag_manager.actor.transfer_preview_space(), None);
        }

        reactor.handle_event(Event::ActiveDisplayChanged {
            menu_bar_space: Some(source),
            command_space: Some(source),
        });
        window_server::set_window_under_cursor_override(Some(None));
        reactor.handle_event(Event::MouseReleased {
            button: MouseButton::Left,
            point: release,
        });
        window_server::set_window_under_cursor_override(None);
        assert_eq!(reactor.workspace_command_space(), Some(expected));
        reactor.handle_event(snapshot(observed));
        assert_eq!(
            reactor.assigned_space_for_window_id(window),
            Some(expected),
            "a delayed native snapshot must preserve the release destination"
        );
        window_server::set_window_spaces_override(server, Some(vec![expected.get()]));
        reactor.handle_event(snapshot(expected));
        window_server::set_window_spaces_override(server, None);
        if expected == destination {
            let landed = test_layout(&mut reactor, destination, destination_screen)
                .into_iter()
                .find_map(|(id, frame)| (id == window).then_some(frame))
                .expect("the destination must contain the moved tile");
            assert!(
                preview.same_as(landed),
                "preview {preview:?} differs from drop {landed:?}"
            );
        }

        for (space, screen) in [(built_in, built_in_screen), (external, external_screen)] {
            assert_eq!(
                has_window_in_layout(&mut reactor, space, screen, window),
                space == expected,
                "the dropped window must appear only in the release layout"
            );
        }
    }
}

#[test]
fn resizing_across_a_display_boundary_keeps_the_window_on_its_workspace() {
    use crate::actor::drag::MouseButton;

    for (floating, native_crossed) in [(false, false), (false, true), (true, false), (true, true)] {
        let (mut reactor, window, server, source, other, _, other_screen) =
            reactor_with_window_on_space1_two_displays();
        let source_screen = CGRect::new(CGPoint::ZERO, other_screen.size);
        let snapshot = |space| {
            space_state_event_with(
                vec![source_screen, other_screen],
                vec![Some(source), Some(other)],
                |state| {
                    state.active_window_spaces.insert(server, space);
                    state.membership_complete = true;
                },
            )
        };
        reactor.send_layout_event(LayoutEvent::WindowAdded(source, window));
        let workspace = reactor.state.windows.workspace_for_window(window).unwrap();
        if floating {
            reactor.send_layout_event(LayoutEvent::WindowObserved(source, ResolvedWindow {
                info: reactor.state.windows.window(window).unwrap().layout_info(window),
                effects: crate::model::AppRuleEffects {
                    source_workspace: Some(workspace),
                    workspace_id: workspace,
                    floating: true,
                    position: None,
                    size: None,
                    was_rule_floating: false,
                    focus: false,
                },
            }));
        }
        let mut resized = reactor.state.windows.window(window).unwrap().frame_monotonic;
        resized.size.width = 2. * (other_screen.mid().x - resized.origin.x);
        reactor.handle_event(Event::WindowFrameChanged(
            window,
            resized,
            None,
            Requested(false),
            Some(MouseState::Down),
        ));
        let native_space = if native_crossed { other } else { source };
        window_server::set_window_spaces_override(server, Some(vec![native_space.get()]));
        reactor.handle_event(snapshot(native_space));
        window_server::set_window_under_cursor_override(Some(None));
        reactor.handle_event(Event::MouseReleased {
            button: MouseButton::Left,
            point: other_screen.mid(),
        });
        window_server::set_window_under_cursor_override(None);
        let workspace_at_release = reactor.state.windows.workspace_for_window(window);
        reactor.handle_event(snapshot(native_space));
        let workspace_after_snapshot = reactor.state.windows.workspace_for_window(window);
        window_server::set_window_spaces_override(server, Some(vec![source.get()]));
        reactor.handle_event(snapshot(source));
        window_server::set_window_spaces_override(server, None);

        assert_eq!(workspace_at_release, Some(workspace));
        assert_eq!(workspace_after_snapshot, Some(workspace));
        if floating {
            let saved_frame = reactor
                .layout_manager
                .layout_engine
                .get_floating_position(workspace, window)
                .unwrap();
            if native_crossed {
                assert!(source_screen.contains(saved_frame.mid()));
            } else {
                assert!(saved_frame.same_as(resized));
            }
        } else {
            assert!(has_window_in_layout(&mut reactor, source, source_screen, window));
        }
        assert!(!has_window_in_layout(&mut reactor, other, other_screen, window));
    }
}

#[test]
fn resizing_back_to_the_shared_display_edge_keeps_the_tile_on_its_display() {
    let (mut reactor, window, _, source, _, mut frame, other) =
        reactor_with_window_on_space1_two_displays();
    frame.origin.x = other.min().x - frame.size.width;
    reactor.state.windows.window_mut(window).unwrap().frame_monotonic = frame;
    reactor.send_layout_event(LayoutEvent::WindowAdded(source, window));
    let mut narrower = frame;
    narrower.size.width -= 50.;
    for resized in [narrower, frame] {
        reactor.handle_event(Event::WindowFrameChanged(
            window,
            resized,
            None,
            Requested(false),
            Some(MouseState::Down),
        ));
    }
    window_server::set_window_under_cursor_override(Some(None));
    reactor.handle_event(Event::MouseReleased {
        button: crate::actor::drag::MouseButton::Left,
        point: CGPoint::new(other.min().x, frame.mid().y),
    });
    window_server::set_window_under_cursor_override(None);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(source));
}

#[test]
fn native_cross_display_drop_removes_the_source_tile() {
    for already_arrived in [false, true] {
        let (mut reactor, wid, wsid, left, right, frame, right_screen) =
            reactor_with_window_on_space1_two_displays();
        let left_screen = CGRect::new(CGPoint::ZERO, right_screen.size);
        let snapshot = |space| {
            space_state_event_with(
                vec![left_screen, right_screen],
                vec![Some(left), Some(right)],
                |state| {
                    state.active_window_spaces.insert(wsid, space);
                    state.membership_complete = true;
                },
            )
        };
        reactor.send_layout_event(LayoutEvent::WindowAdded(left, wid));
        assert!(has_window_in_layout(&mut reactor, left, left_screen, wid));
        assert!(reactor.state.windows.request_transfer(wid, Some(frame), left, true));
        let moved = CGRect::new(CGPoint::new(right_screen.min().x + 100., 100.), frame.size);
        reactor.handle_event(Event::WindowFrameChanged(
            wid,
            moved,
            None,
            Requested(false),
            Some(MouseState::Down),
        ));
        let at_release = if already_arrived { right } else { left };
        window_server::set_window_spaces_override(wsid, Some(vec![at_release.get()]));
        if already_arrived {
            reactor.handle_event(snapshot(right));
        }
        window_server::set_window_under_cursor_override(Some(None));
        reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
        window_server::set_window_under_cursor_override(None);
        reactor.handle_event(snapshot(at_release));
        assert_eq!(reactor.assigned_space_for_window_id(wid), Some(right));
        window_server::set_window_spaces_override(wsid, Some(vec![right.get()]));
        reactor.handle_event(snapshot(right));
        window_server::set_window_spaces_override(wsid, None);
        assert!(reactor.state.windows.record(wid).unwrap().pending_transfer().is_none());
        assert!(!has_window_in_layout(&mut reactor, left, left_screen, wid));
        assert!(has_window_in_layout(&mut reactor, right, right_screen, wid));
    }
}

#[test]
fn modifier_cross_display_drop_follows_the_pointer_across_the_edge() {
    use crate::actor::drag::{DragMotion, MouseButton};

    let (mut apps, mut reactor, left, right) = two_displays(Default::default());
    let wid = WindowId::new(1, 1);
    let wsid = reactor.test_window_server_id(wid);
    reactor.mark_test_window_visible_in_space(wsid, left);
    let frame = reactor.state.windows.window(wid).unwrap().frame_monotonic;
    let anchor = CGPoint::new(frame.max().x - 10., frame.mid().y);
    window_server::set_window_spaces_override(wsid, Some(vec![left.get()]));
    window_server::set_window_under_cursor_override(Some(Some(wsid)));
    reactor.handle_event(Event::ModifierMouseDown {
        button: MouseButton::Left,
        point: anchor,
        window: Some(wsid),
        action: crate::common::config::MouseAction::Move,
    });
    let pointer = CGPoint::new(shared_right().min().x + 1., anchor.y);
    reactor.handle_event(Event::DragMotion(DragMotion { point: pointer }));
    assert!(frame.mid().x + pointer.x - anchor.x < shared_right().min().x);
    let preview = reactor.drag_manager.actor.preview_target().unwrap().preview_area;
    assert!(shared_right().contains(preview.mid()));
    apps.requests();
    reactor.handle_event(Event::MouseUp(MouseButton::Left));
    window_server::set_window_under_cursor_override(None);

    let target = test_layout(&mut reactor, right, shared_right())
        .into_iter()
        .find_map(|(window, frame)| (window == wid).then_some(frame))
        .expect("the right display must contain the dropped tile");
    assert!(
        preview.same_as(target),
        "preview {preview:?} differs from drop {target:?}"
    );
    assert!(apps.requests().iter().any(|request| matches!(
        request, Request::SetWindowFrames(frames, ..) if frames.iter().any(|&(window, frame)| window == wid && frame.same_as(target))
    )));
    reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: 0.2 });
    let resized = laid_out_frame(&mut reactor, right, shared_right(), wid).unwrap();
    assert!(
        resized.size.width > target.size.width,
        "the first resize after the drop must resize the destination tile: {target:?} -> {resized:?}"
    );
    assert_eq!(reactor.state.windows.native_space(wid), Some(left));
    reactor.reconcile_authoritative_active_window_snapshot(vec![(wsid, Some(left))], false, &[]);
    window_server::set_window_spaces_override(wsid, None);
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(right));
    assert!(!has_window_in_layout(&mut reactor, left, shared_left(), wid));
}

#[test]
fn floating_cross_display_drop_preserves_the_released_frame() {
    use crate::actor::drag::{DragMotion, MouseButton};
    for offset in [1., 600.] {
        let (mut reactor, wid, wsid, left, right, _, right_screen) =
            reactor_with_window_on_space1_two_displays();
        let source = reactor.state.windows.workspace_for_window(wid).unwrap();
        reactor.send_layout_event(LayoutEvent::WindowObserved(left, ResolvedWindow {
            info: reactor.state.windows.window(wid).unwrap().layout_info(wid),
            effects: crate::model::AppRuleEffects {
                source_workspace: Some(source),
                workspace_id: source,
                floating: true,
                position: None,
                size: None,
                was_rule_floating: false,
                focus: false,
            },
        }));
        let frame = reactor.state.windows.window(wid).unwrap().frame_monotonic;
        let anchor = CGPoint::new(frame.max().x - 10., frame.mid().y);
        let pointer = CGPoint::new(right_screen.min().x + offset, anchor.y);
        let released = CGRect::new(
            CGPoint::new(frame.origin.x + pointer.x - anchor.x, frame.origin.y),
            frame.size,
        );
        window_server::set_window_spaces_override(wsid, Some(vec![left.get()]));
        window_server::set_window_under_cursor_override(Some(Some(wsid)));
        reactor.handle_event(Event::ModifierMouseDown {
            button: MouseButton::Left,
            point: anchor,
            window: Some(wsid),
            action: crate::common::config::MouseAction::Move,
        });
        reactor.handle_event(Event::DragMotion(DragMotion { point: pointer }));
        reactor.handle_event(Event::MouseUp(MouseButton::Left));
        window_server::set_window_under_cursor_override(None);
        reactor
            .reconcile_authoritative_active_window_snapshot(vec![(wsid, Some(left))], false, &[]);
        window_server::set_window_spaces_override(wsid, None);
        let expected = if offset == 1. { left } else { right };
        assert_eq!(reactor.assigned_space_for_window_id(wid), Some(expected));
        let workspace = reactor.test_workspace(expected, 0);
        let engine = &reactor.layout_manager.layout_engine;
        assert!(engine.is_window_floating(wid));
        assert_eq!(engine.get_floating_position(workspace, wid), Some(released));
        if expected == right {
            let adjusted = CGRect::new(
                CGPoint::new(released.origin.x + 30., released.origin.y),
                released.size,
            );
            reactor.handle_event(Event::WindowFrameChanged(
                wid,
                adjusted,
                None,
                Requested(false),
                Some(MouseState::Down),
            ));
            window_server::set_window_under_cursor_override(Some(None));
            reactor.handle_event(Event::MouseUp(MouseButton::Left));
            window_server::set_window_under_cursor_override(None);
            reactor.handle_event(space_state_event_with(
                vec![CGRect::new(CGPoint::ZERO, right_screen.size), right_screen],
                vec![Some(left), Some(right)],
                |state| {
                    state.active_window_spaces.insert(wsid, left);
                    state.membership_complete = true;
                },
            ));
            assert_eq!(
                reactor.layout_manager.layout_engine.get_floating_position(workspace, wid),
                Some(adjusted)
            );
        }
    }
}

#[test]
fn layout_events_defer_arrangement_during_drag_except_removal() {
    for modifier in [false, true] {
        let (mut reactor, wid, _, space, _, frame) = reactor_with_window_on_space1();
        reactor.send_layout_event(LayoutEvent::WindowAdded(space, wid));
        let source = crate::actor::drag::DragSource {
            window: wid,
            origin_frame: frame,
            last_frame: frame,
            origin_space: Some(space),
            current_space: Some(space),
            tiled: true,
        };
        if modifier {
            reactor.drag_manager.actor.begin_modifier(
                source,
                frame.mid(),
                crate::common::config::MouseAction::Move,
                crate::actor::drag::DragScene::default(),
            );
            reactor.drag_manager.actor.motion(crate::actor::drag::DragMotion {
                point: CGPoint::new(frame.mid().x + 30.0, frame.mid().y),
            });
        } else {
            reactor.drag_manager.actor.begin_native(source, Default::default());
        }
        assert!(reactor.is_in_drag());
        let added = WindowId::new(1, 2);
        let observe = || {
            LayoutEvent::TestWindowsObserved(
                space,
                vec![crate::layout_engine::WindowLayoutInfo {
                    window_id: added,
                    title: None,
                    ax_role: None,
                    ax_subrole: None,
                    is_resizable: true,
                    current_size: frame.size,
                    min_size: None,
                    max_size: None,
                }],
                None,
            )
        };
        let before = reactor.layout_update_count;
        reactor.send_layout_event(observe());
        assert_eq!(reactor.layout_update_count, before);
        assert!(reactor.test_active_workspace_windows(space).contains(&added));
        reactor.send_layout_event(LayoutEvent::WindowRemoved(added));
        assert_eq!(reactor.layout_update_count, before + 1);
        reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
        assert!(!reactor.is_in_drag());
        let before = reactor.layout_update_count;
        reactor.send_layout_event(observe());
        assert_eq!(reactor.layout_update_count, before + 1);
    }
}

#[test]
fn modifier_drag_handoff_starts_from_last_commanded_frame_without_an_ax_echo() {
    use crate::actor::drag::{DragMotion, DragScene, DragSource, MouseButton};

    for (cancel, stale_echo) in [false, true]
        .into_iter()
        .flat_map(|cancel| [false, true].map(move |echo| (cancel, echo)))
    {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let wid = WindowId::new(1, 1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
        let tile = apps.windows[&wid].frame;
        reactor.config.settings.animate = true;
        reactor.config.settings.layout.scrolling.animate = Some(true);
        reactor
            .layout_manager
            .layout_engine
            .set_layout_settings(&reactor.config.settings.layout);
        let (sender, receiver) = animation::AnimationSender::channel();
        reactor.animation_tx = Some(sender);
        let mut presenter = animation::AnimationManager::new();
        reactor.drag_manager.actor.begin_modifier(
            DragSource {
                window: wid,
                origin_frame: tile,
                last_frame: tile,
                origin_space: Some(space),
                current_space: Some(space),
                tiled: true,
            },
            tile.mid(),
            crate::common::config::MouseAction::Move,
            DragScene::default(),
        );
        reactor.drag_manager.externally_controlled_window = Some(wid);
        let wsid = reactor.test_window_server_id(wid);
        let previous_txid = reactor.transaction_manager.get_last_sent_txid(wsid);
        reactor.handle_event(Event::DragMotion(DragMotion {
            point: CGPoint::new(tile.mid().x + 100., tile.mid().y + 30.),
        }));
        let echoes = apps.simulate_events();
        let dragged = apps.windows[&wid].frame;
        assert_eq!(
            dragged.origin,
            CGPoint::new(tile.origin.x + 100., tile.origin.y + 30.)
        );
        assert!(echoes.iter().any(|event| matches!(event, Event::WindowFrameChanged(..))));
        if stale_echo {
            reactor.handle_event(Event::WindowFrameChanged(
                wid,
                tile,
                Some(previous_txid),
                Requested(false),
                Some(MouseState::Down),
            ));
        }

        crate::sys::window_server::set_window_under_cursor_override(Some(None));
        reactor.handle_event(if cancel {
            Event::DragCancel
        } else {
            Event::MouseUp(MouseButton::Left)
        });
        crate::sys::window_server::set_window_under_cursor_override(None);
        for message in receiver.commands.try_iter() {
            presenter.handle_message(message);
        }
        presenter.tick_at(Instant::now());
        apps.simulate_events();
        let first = apps.windows[&wid].frame;
        assert!(
            (first.origin.x - dragged.origin.x).abs() < 0.1
                && (first.origin.y - dragged.origin.y).abs() < 0.1,
            "cancel={cancel}, stale_echo={stale_echo}: handoff jumped from {dragged:?} to {first:?}"
        );
        presenter.tick_at(Instant::now() + Duration::from_millis(40));
        apps.simulate_events();
        let approaching = apps.windows[&wid].frame;
        assert!(approaching.origin.x > tile.origin.x && approaching.origin.x < dragged.origin.x);
        assert!(approaching.origin.y > tile.origin.y && approaching.origin.y < dragged.origin.y);
        presenter.tick_at(Instant::now() + Duration::from_secs(1));
        apps.simulate_events();
        assert_eq!(apps.windows[&wid].frame, tile);
        assert!(!reactor.drag_manager.actor.is_active());
    }
}

#[test]
fn rejected_modifier_frames_do_not_change_model_geometry() {
    use crate::actor::drag::{DragScene, DragSource};

    for rejected in ["inactive", "minimized", "no-app"] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let wid = WindowId::new(1, 1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
        let tile = apps.windows[&wid].frame;
        if rejected != "inactive" {
            reactor.drag_manager.actor.begin_modifier(
                DragSource {
                    window: wid,
                    origin_frame: tile,
                    last_frame: tile,
                    origin_space: Some(space),
                    current_space: Some(space),
                    tiled: true,
                },
                tile.mid(),
                crate::common::config::MouseAction::Move,
                DragScene::default(),
            );
        }
        if rejected == "minimized" {
            reactor.state.windows.observe_minimized(wid);
        } else if rejected == "no-app" {
            reactor.app_manager.apps.remove(&wid.pid);
        }
        let moved = CGRect::new(CGPoint::new(tile.origin.x + 100., tile.origin.y), tile.size);
        reactor.apply_event_outcome(
            EventOutcome::no_change().with_interactive_window_frame_write(wid, moved, false),
        );
        apps.simulate_events();
        assert_eq!(apps.windows[&wid].frame, tile, "{rejected}");
        assert_eq!(
            reactor.state.windows.window(wid).unwrap().frame_monotonic,
            tile,
            "{rejected}"
        );
    }
}

#[test]
fn cancelling_tiled_modifier_move_reconciles_layout() {
    let (mut reactor, wid, _wsid, space, _space2, frame, _) =
        reactor_with_window_on_space1_two_displays();
    reactor.send_layout_event(LayoutEvent::WindowAdded(space, wid));
    let source = crate::actor::drag::DragSource {
        window: wid,
        origin_frame: frame,
        last_frame: frame,
        origin_space: Some(space),
        current_space: Some(space),
        tiled: true,
    };

    reactor.drag_manager.actor.begin_modifier(
        source,
        frame.mid(),
        crate::common::config::MouseAction::Move,
        crate::actor::drag::DragScene::default(),
    );
    reactor.drag_manager.actor.motion(crate::actor::drag::DragMotion {
        point: CGPoint::new(frame.mid().x + 30.0, frame.mid().y),
    });
    assert!(reactor.is_in_drag());
    let before = reactor.layout_update_count;
    reactor.apply_event_outcome(EventOutcome::layout_changed(false));
    assert_eq!(reactor.layout_update_count, before);
    reactor.apply_event_outcome(EventOutcome::window_membership_changed(true, false));
    assert_eq!(reactor.layout_update_count - before, 1);
    reactor.drag_manager.externally_controlled_window = Some(wid);
    let move_cancel = reactor.dispatch_workflow(Event::DragCancel).unwrap();
    assert!(move_cancel.arrange.passes > 0);
    assert_eq!(reactor.drag_manager.externally_controlled_window, None);

    reactor.drag_manager.actor.begin_modifier(
        source,
        frame.mid(),
        crate::common::config::MouseAction::Move,
        crate::actor::drag::DragScene::default(),
    );
    reactor.drag_manager.actor.motion(crate::actor::drag::DragMotion {
        point: CGPoint::new(frame.mid().x + 30.0, frame.mid().y),
    });
    let mut config = reactor.config.clone();
    config.settings.drag_drop.enabled = false;
    let config_cancel = reactor.dispatch_workflow(Event::ConfigUpdated(config)).unwrap();
    assert_eq!(config_cancel.arrange.passes, 1);
    assert!(!reactor.drag_manager.actor.is_active());
    let before = reactor.layout_update_count;
    reactor.apply_event_outcome(config_cancel);
    assert_eq!(reactor.layout_update_count - before, 1);
}

#[test]
fn frame_echo_reading_mouse_up_does_not_end_a_modifier_drag() {
    let (mut reactor, wid, _wsid, space, _space2, frame, _) =
        reactor_with_window_on_space1_two_displays();
    reactor.send_layout_event(LayoutEvent::WindowAdded(space, wid));
    reactor.drag_manager.actor.begin_modifier(
        crate::actor::drag::DragSource {
            window: wid,
            origin_frame: frame,
            last_frame: frame,
            origin_space: Some(space),
            current_space: Some(space),
            tiled: true,
        },
        frame.mid(),
        crate::common::config::MouseAction::Move,
        crate::actor::drag::DragScene::default(),
    );
    let moved = CGRect::new(CGPoint::new(frame.origin.x + 30.0, frame.origin.y), frame.size);
    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        moved,
        None,
        Requested(false),
        Some(MouseState::Up),
    ));
    assert!(reactor.drag_manager.actor.is_active());

    reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
    assert!(!reactor.drag_manager.actor.is_active());
}

#[test]
fn stale_user_space_disappearance_does_not_restore_old_display_assignment() {
    let (mut reactor, wid, wsid, space1, space2, _) = reactor_with_window_moved_to_space2();

    window_server_destroyed(&mut reactor, wsid, space1, SpaceEventKind::User);

    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert!(reactor.state.windows.is_window_visible(wsid));

    reactor.reconcile_windows_with_authoritative_spaces();

    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "late disappearance from the old display must not drag a moved window back"
    );
}

#[test]
fn stale_user_space_appearance_does_not_restore_old_display_assignment() {
    let (mut reactor, wid, wsid, space1, space2, _) = reactor_with_window_moved_to_space2();

    window_server_appeared(&mut reactor, wsid, space1, SpaceEventKind::User);

    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));

    assert!(reactor.state.windows.is_window_visible(wsid));

    reactor.reconcile_windows_with_authoritative_spaces();

    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "late appearance on the old display must not overwrite the newer target assignment"
    );
}

#[test]
fn stale_user_space_appearance_is_ignored_when_server_state_already_matches_pending_target() {
    let (mut reactor, wid, wsid, space1, space2, _frame) = reactor_with_window_moved_to_space2();
    let space1_workspace = reactor.test_workspace(space1, 0);

    assert!(reactor.assign_test_window_to_workspace(space1, wid, space1_workspace));
    reactor.state.windows.set_window_server_space(wsid, Some(space1));
    let txid = reactor.transaction_manager.generate_next_txid(wsid);
    let target_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));
    reactor.transaction_manager.store_txid(wsid, txid, target_frame);

    window_server_appeared(&mut reactor, wsid, space2, SpaceEventKind::User);

    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space1));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    assert_eq!(
        reactor.authoritative_space_for_window_id(wid),
        Some(space1),
        "late appearance from the old display should be ignored once Wm has already committed the new server-space target"
    );
}

#[test]
fn stale_user_space_appearance_is_ignored_when_authoritative_window_space_differs() {
    let (mut reactor, wid, wsid, space1, space2, _frame) = reactor_with_window_moved_to_space2();
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![space2.get()]));

    window_server_appeared(&mut reactor, wsid, space1, SpaceEventKind::User);

    crate::sys::window_server::set_window_spaces_override(wsid, None);

    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(reactor.authoritative_space_for_window_id(wid), Some(space2));
}

#[test]
fn hidden_window_can_move_to_another_native_space_without_staying_pinned_to_old_display() {
    let mut reactor = test_reactor_with_workspace_count(2);
    let pid = 1;
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let right = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new(121);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));

    reactor.add_test_app(pid);

    let workspaces = reactor.test_workspace_ids(space1);
    let hidden_workspace = workspaces[0];
    let visible_workspace = workspaces[1];
    let _ = reactor.test_workspace_ids(space2);

    reactor.add_test_window(wid, wsid, Some(space1), frame);

    assert!(reactor.set_test_active_workspace(space1, visible_workspace));
    assert!(reactor.assign_test_window_to_workspace(space1, wid, hidden_workspace));
    assert_eq!(reactor.hidden_assigned_space_for_window_id(wid), Some(space1));

    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![space2.get()]));
    window_server_appeared(&mut reactor, wsid, space2, SpaceEventKind::User);
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
    snapshot.membership_complete = true;
    snapshot.active_window_spaces.insert(wsid, space2);
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    crate::sys::window_server::set_window_spaces_override(wsid, None);

    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(reactor.authoritative_space_for_window_id(wid), Some(space2));
}

#[test]
fn discovery_prefers_authoritative_space_over_geometry_when_displays_overlap_workspaces() {
    let (mut reactor, wid, wsid, space1, space2, _moved_frame) =
        reactor_with_window_moved_to_space2();
    let conflicting_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));

    reactor
        .state
        .windows
        .window_mut(wid)
        .expect("window should exist")
        .frame_monotonic = conflicting_frame;
    reactor.track_test_window_server_info(wsid, wid.pid, conflicting_frame);

    assert_eq!(
        reactor
            .discovery_spaces_for_window(wid, reactor.current_reported_space_for_window_id(wid))
            .1,
        Some(space2),
        "discovery should stay in the authoritative native space instead of hopping to another display's geometry"
    );
    assert_ne!(
        reactor
            .discovery_spaces_for_window(wid, reactor.current_reported_space_for_window_id(wid))
            .1,
        Some(space1),
        "same-index workspaces on other displays must stay isolated"
    );
}

#[test]
fn inventory_reuses_one_native_resolution_for_existing_and_replacement_ax_identity() {
    for replacement in [false, true] {
        let (mut reactor, wid, wsid, space, _, _) = reactor_with_window_on_space1();
        reactor.send_layout_event(LayoutEvent::WindowAdded(space, wid));
        let next = if replacement {
            WindowId::new(wid.pid, 99)
        } else {
            wid
        };
        let info = reactor.state.windows.window(wid).unwrap().info.clone();
        let before = crate::sys::window_server::window_space_query_count();
        reactor.on_windows_discovered_with_app_info(wid.pid, vec![(next, info)], vec![next], None);
        assert_eq!(crate::sys::window_server::window_space_query_count() - before, 1);
        assert_eq!(reactor.state.windows.tracked_window_id(wsid), Some(next));
        assert_eq!(reactor.assigned_space_for_window_id(next), Some(space));
        reactor.state.windows.debug_assert_invariants();
    }
}

#[test]
fn recent_cross_display_move_ignores_conflicting_geometry_space_change() {
    let (mut reactor, wid, wsid, _space1, space2, _) = reactor_with_window_moved_to_space2();
    let conflicting_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));

    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        conflicting_frame,
        None,
        Requested(false),
        Some(MouseState::Up),
    ));

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space2));
}

#[test]
fn central_space_resolution_prefers_recent_move_target_over_stale_server_space() {
    let (mut reactor, wid, wsid, space1, space2, moved_frame) =
        reactor_with_window_moved_to_space2();

    reactor.state.windows.set_window_server_space(wsid, Some(space1));

    assert_eq!(reactor.authoritative_space_for_window_id(wid), Some(space2));
    assert_eq!(
        reactor.best_space_for_window(&moved_frame, Some(wsid)),
        Some(space2),
        "core space resolution should prefer the recent move target when geometry and assignment agree"
    );
}

#[test]
fn active_space_membership_refresh_does_not_overwrite_recent_move_target() {
    let (mut reactor, wid, wsid, space1, space2, _) = reactor_with_window_moved_to_space2();

    reactor.reconcile_authoritative_active_window_snapshot(vec![(wsid, Some(space1))], true, &[]);

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(
        reactor.state.windows.window_server_space(wsid),
        Some(space2),
        "active-space reconciliation must not overwrite a recent cross-display move with stale membership"
    );
    assert!(reactor.state.windows.is_window_visible(wsid));
}

#[test]
fn known_fullscreen_window_appearance_removes_window_from_layout() {
    let (mut apps, mut reactor) = test_context();

    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let wid = WindowId::new(1, 1);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(user_space)]));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(wid));

    assert!(has_window_in_layout(&mut reactor, user_space, frame, wid));
    let wsid = reactor.state.windows.window(wid).unwrap().info.sys_id.unwrap();

    let before = reactor.layout_update_count;
    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);
    assert_eq!(reactor.layout_update_count - before, 1);
    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);
    assert_eq!(reactor.layout_update_count - before, 1);
    assert!(reactor.state.windows.contains_window(wid));
    reactor.state.windows.debug_assert_invariants();

    assert!(
        !has_window_in_layout(&mut reactor, user_space, frame, wid),
        "managed window should be removed from layout when it enters native fullscreen"
    );
    assert!(
        reactor
            .state
            .windows
            .native_fullscreen_record_for_window_server_id(wsid)
            .is_some_and(|record| record.fullscreen_space == fullscreen_space),
        "fullscreen transition should record suspended window state"
    );
}

#[test]
fn known_window_server_appearance_restores_same_workspace_after_fullscreen() {
    let (mut apps, mut reactor) = test_context();

    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let wid = WindowId::new(1, 1);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(user_space)]));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(wid));

    let wsid = reactor.state.windows.window(wid).unwrap().info.sys_id.unwrap();
    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);
    assert!(!has_window_in_layout(&mut reactor, user_space, frame, wid));

    window_server_appeared(&mut reactor, wsid, user_space, SpaceEventKind::User);

    assert!(
        has_window_in_layout(&mut reactor, user_space, frame, wid),
        "managed window should return to layout when native fullscreen exits back to the same space"
    );
}

#[test]
fn fullscreen_tracking_survives_until_ax_window_id_arrives() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let pid: pid_t = 61;
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 1);
    let frame = CGRect::new(CGPoint::new(50., 50.), CGSize::new(900., 700.));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(user_space)]));

    let (app_tx, mut app_rx) = crate::actor::channel();
    reactor.app_manager.apps.insert(pid, AppState {
        info: AppInfo {
            bundle_id: Some("com.test.pending-fullscreen".to_string()),
            localized_name: Some("Pending Fullscreen".to_string()),
        },
        handle: AppThreadHandle::new_for_test(app_tx),
    });

    reactor.track_test_window_server_info(wsid, pid, frame);

    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);

    assert!(
        reactor
            .state
            .windows
            .pending_native_fullscreen_record_for_window_server_id(wsid)
            .is_some_and(|record| {
                record.pid == pid
                    && record.last_known_user_space == Some(user_space)
                    && record.fullscreen_space == fullscreen_space
            }),
        "fullscreen lifecycle should be retained by wsid until AX tracking binds the window"
    );
    assert!(
        matches!(app_rx.try_recv(), Ok((_, Request::RefreshWindowInventory(_)))),
        "fullscreen appearance without AX tracking should still request a visible-window refresh"
    );

    window_server_appeared(&mut reactor, wsid, user_space, SpaceEventKind::User);

    assert!(
        app_rx.try_recv().is_err(),
        "fullscreen exit should coalesce behind the in-flight inventory"
    );

    reactor.discover_test_windows(
        pid,
        vec![(
            wid,
            make_window_info(frame, Some(wsid), "Recovered Window", None),
        )],
        vec![wid],
    );
    assert!(
        matches!(app_rx.try_recv(), Ok((_, Request::RefreshWindowInventory(_)))),
        "completing the in-flight inventory should issue the queued refresh"
    );

    assert!(
        reactor
            .state
            .windows
            .pending_native_fullscreen_record_for_window_server_id(wsid)
            .is_none(),
        "binding the AX window id should consume the pending fullscreen record"
    );
    assert!(
        reactor.state.windows.native_fullscreen_record_for_window(wid).is_none(),
        "once the window is back on its user space, the fullscreen lifecycle should retire"
    );
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(user_space));
}

#[test]
fn fullscreen_does_not_suppress_other_same_pid_windows() {
    let (mut reactor, original_wid, original_wsid, user_space, _other_space, frame) =
        reactor_with_window_on_space1();
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let second_wid = WindowId::new(original_wid.pid, 1002);
    let second_wsid = WindowServerId::new(10002);

    window_server_appeared(
        &mut reactor,
        original_wsid,
        fullscreen_space,
        SpaceEventKind::Fullscreen,
    );

    reactor.handle_event(Event::WindowCreated(
        second_wid,
        make_window_info(frame, Some(second_wsid), "Second Window", None),
        Some(crate::sys::window_server::WindowServerInfo {
            id: second_wsid,
            pid: original_wid.pid,
            layer: 0,
            frame,
            min_frame: frame.size,
            max_frame: frame.size,
        }),
        None,
    ));

    assert_eq!(
        reactor.assigned_space_for_window_id(second_wid),
        Some(user_space)
    );
}

#[test]
fn fullscreen_exit_removes_non_queryable_duplicate_from_layout() {
    let (mut reactor, original_wid, original_wsid, user_space, other_space, frame) =
        reactor_with_window_on_space1();
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let duplicate_wid = WindowId::new(original_wid.pid, 27481);
    let duplicate_wsid = WindowServerId::new(27481);
    let active_workspace = reactor
        .layout_manager
        .layout_engine
        .workspaces()
        .active_workspace(user_space)
        .expect("active workspace");

    window_server_appeared(
        &mut reactor,
        original_wsid,
        fullscreen_space,
        SpaceEventKind::Fullscreen,
    );

    reactor.add_test_window_with_manageability(
        duplicate_wid,
        duplicate_wsid,
        Some(fullscreen_space),
        frame,
        false,
    );

    window_server_appeared(
        &mut reactor,
        duplicate_wsid,
        fullscreen_space,
        SpaceEventKind::Fullscreen,
    );

    assert!(reactor.assign_test_window_to_workspace(user_space, duplicate_wid, active_workspace));
    // Seed a stale persisted projection. WindowAdded itself must now reject
    // logically unavailable windows instead of manufacturing this ghost.
    let engine = &mut reactor.layout_manager.layout_engine;
    let layout = engine.workspaces().active_layout(user_space, active_workspace).unwrap();
    engine.workspaces_mut()[active_workspace]
        .layout_system
        .add_window_after_selection(layout, duplicate_wid);
    assert!(has_window_in_layout(
        &mut reactor,
        user_space,
        frame,
        duplicate_wid
    ));
    assert!(
        reactor.create_window_data(duplicate_wid).is_none(),
        "duplicate is absent from query windows because it is not manageable"
    );

    reactor.mark_test_window_visible_in_space(duplicate_wsid, user_space);
    window_server_appeared(&mut reactor, duplicate_wsid, user_space, SpaceEventKind::User);

    assert!(
        !has_window_in_layout(&mut reactor, user_space, frame, duplicate_wid),
        "fullscreen restore must evict non-queryable duplicate layout ghosts"
    );
    assert_eq!(
        reactor.state.windows.workspace_for_window(duplicate_wid),
        Some(active_workspace)
    );

    reactor.handle_event(space_state_event(vec![frame], vec![Some(other_space)]));
    assert_eq!(
        reactor.state.windows.workspace_for_window(duplicate_wid),
        Some(active_workspace)
    );
    reactor.handle_event(space_state_event(vec![frame], vec![Some(user_space)]));
    assert_eq!(
        reactor.state.windows.workspace_for_window(duplicate_wid),
        Some(active_workspace)
    );
    assert!(
        !has_window_in_layout(&mut reactor, user_space, frame, duplicate_wid),
        "ghost must not reappear when switching back to the original space"
    );
}

#[test]
fn fullscreen_restore_uses_live_rekeyed_window_id() {
    let (mut reactor, old_wid, wsid, user_space, _other_space, frame) =
        reactor_with_window_on_space1();
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let new_wid = WindowId::new(old_wid.pid, 1999);

    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);

    reactor.state.windows.set_window_server_space(wsid, Some(fullscreen_space));
    rekey_window(&mut reactor, old_wid, new_wid);

    assert!(
        reactor.state.windows.window(old_wid).is_none(),
        "rekey should retire the old AX window id before fullscreen restore"
    );

    assert!(reactor.state.windows.native_fullscreen_record_for_window(new_wid).is_some());
    window_server_appeared(&mut reactor, wsid, user_space, SpaceEventKind::User);

    assert!(has_window_in_layout(&mut reactor, user_space, frame, new_wid));
    assert!(!has_window_in_layout(&mut reactor, user_space, frame, old_wid));
}

#[test]
fn known_window_server_appearance_restores_layout_membership_without_reassignment() {
    let (mut reactor, wid, wsid, user_space, _other_space, frame) = reactor_with_window_on_space1();

    reactor.send_layout_event(LayoutEvent::WindowAdded(user_space, wid));
    assert!(has_window_in_layout(&mut reactor, user_space, frame, wid));

    reactor.send_layout_event(LayoutEvent::WindowRemovedPreserveFloating(wid));

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(user_space));
    assert!(
        !has_window_in_layout(&mut reactor, user_space, frame, wid),
        "temporary removal should clear active layout membership before the appearance event"
    );

    window_server_appeared(&mut reactor, wsid, user_space, SpaceEventKind::User);

    assert!(
        has_window_in_layout(&mut reactor, user_space, frame, wid),
        "same-space appearance should heal active layout membership even when workspace assignment already matches"
    );
}

#[test]
fn discovery_preserves_hidden_windows_on_their_original_same_display_space() {
    let mut reactor = test_reactor();
    let pid = 1;
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space1)]));
    reactor.add_test_app(pid);

    let space1_workspace = reactor.test_workspace(space1, 0);
    let space2_workspace = reactor.test_workspace(space2, 0);

    let windows = [
        (WindowId::new(pid, 1), WindowServerId::new(101), space1),
        (WindowId::new(pid, 2), WindowServerId::new(102), space1),
        (WindowId::new(pid, 3), WindowServerId::new(103), space2),
    ];

    for (wid, wsid, space) in windows {
        reactor.insert_test_window(wid, wsid, Some(space), frame, true);
    }

    assert!(reactor.assign_test_window_to_workspace(
        space1,
        WindowId::new(pid, 1),
        space1_workspace
    ));
    assert!(reactor.assign_test_window_to_workspace(
        space1,
        WindowId::new(pid, 2),
        space1_workspace
    ));
    assert!(reactor.assign_test_window_to_workspace(
        space2,
        WindowId::new(pid, 3),
        space2_workspace
    ));

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space2)]));
    reactor.state.windows.clear_visible_windows();
    reactor.state.windows.mark_window_visible(WindowServerId::new(103));
    reactor.on_windows_discovered_with_app_info(pid, vec![], vec![WindowId::new(pid, 3)], None);

    let space1_workspaces = reactor.query_workspaces(Some(space1));
    let space2_workspaces = reactor.query_workspaces(Some(space2));
    let space1_count: usize = space1_workspaces.iter().map(|ws| ws.window_count).sum();
    let space2_count: usize = space2_workspaces.iter().map(|ws| ws.window_count).sum();

    assert_eq!(
        space1_count, 2,
        "inactive native space windows must stay on space1"
    );
    assert_eq!(
        space2_count, 1,
        "only the visible window should belong to space2"
    );
    assert!(reactor.test_workspace_for_window(space1, WindowId::new(pid, 1)).is_some());
    assert!(reactor.test_workspace_for_window(space1, WindowId::new(pid, 2)).is_some());
    assert!(reactor.test_workspace_for_window(space2, WindowId::new(pid, 1)).is_none());
    assert!(reactor.test_workspace_for_window(space2, WindowId::new(pid, 2)).is_none());
}

#[test]
fn forwarded_space_state_is_queued_during_mission_control_and_applied_on_exit() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let old_space = SpaceId::new(1);
    let new_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(old_space)]));
    reactor.handle_event(Event::MissionControlNativeEntered);
    reactor.handle_event(space_state_event(vec![screen], vec![Some(new_space)]));

    assert_eq!(
        reactor
            .pending_space_change_manager
            .pending_space_change
            .as_ref()
            .map(|pending| pending.screens.iter().map(|screen| screen.space).collect::<Vec<_>>()),
        Some(vec![Some(new_space)])
    );

    reactor.handle_event(Event::MissionControlNativeExited);

    assert_eq!(reactor.workspace_command_space(), Some(new_space));
    assert!(reactor.pending_space_change_manager.pending_space_change.is_none());
}

#[test]
fn mission_control_exit_does_not_restore_cached_space_without_authoritative_snapshot() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let stale_space = SpaceId::new(1);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(stale_space)]));
    reactor.handle_event(Event::MissionControlNativeEntered);
    reactor.handle_event(space_state_event(vec![screen], vec![None]));
    reactor.handle_event(Event::MissionControlNativeExited);

    assert_eq!(reactor.workspace_command_space(), None);
    assert_eq!(reactor.space_state.screens[0].space, None);
}

#[test]
fn mission_control_exit_refresh_drops_windows_missing_from_origin_space_snapshot() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid: pid_t = 42;
    let moved = WindowId::new(pid, 1);
    let retained = WindowId::new(pid, 2);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, pid, make_windows(2));

    assert!(has_window_in_layout(&mut reactor, space, screen, moved));
    assert!(has_window_in_layout(&mut reactor, space, screen, retained));

    apps.windows.remove(&moved);
    let retained_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 2);
    reactor.space_state.membership_complete = true;
    reactor.refresh_windows_after_mission_control_with_active_windows(vec![(
        retained_wsid,
        Some(space),
    )]);
    apps.simulate_until_quiet(&mut reactor);

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, moved),
        "window moved to another native space during Mission Control should be removed from the origin layout immediately"
    );
    assert!(has_window_in_layout(&mut reactor, space, screen, retained));
}

#[test]
fn mission_control_refresh_known_visible_fallback_does_not_restore_window_moved_to_other_space() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid: pid_t = 45;
    let moved = WindowId::new(pid, 1);
    let retained = WindowId::new(pid, 2);
    let retained_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 2);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, pid, make_windows(2));

    reactor.handle_test_workspace_command(space, &LayoutCommand::CreateWorkspace);

    // Absence alone is ordering evidence. Supply the actual native move that
    // distinguishes this case from a still-valid ordered-out window.
    let moved_wsid = reactor.test_window_server_id(moved);
    let other_space = SpaceId::new(2);
    window_server::set_window_spaces_override(moved_wsid, Some(vec![other_space.get()]));
    reactor.space_state.membership_complete = true;
    reactor.refresh_windows_after_mission_control_with_active_windows(vec![(
        retained_wsid,
        Some(space),
    )]);
    apps.simulate_until_quiet(&mut reactor);

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, moved),
        "known_visible fallback must not recreate a layout ghost for a window missing from the authoritative active-space snapshot"
    );

    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, moved),
        "workspace switching must not re-project a window that Mission Control moved to another native space"
    );
    assert!(has_window_in_layout(&mut reactor, space, screen, retained));
    assert_eq!(reactor.assigned_space_for_window_id(moved), Some(other_space));
    window_server::set_window_spaces_override(moved_wsid, None);
}

#[test]
fn mission_control_enter_clears_active_drag_state() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    let frame = CGRect::new(CGPoint::new(50., 50.), CGSize::new(100., 100.));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.insert_test_window_state(wid, frame, Some(WindowServerId::new(1)), true);
    reactor.ensure_active_drag(wid, &frame);

    assert!(reactor.drag_manager.actor.is_active());
    reactor.drag_manager.sync_motion_gate();
    assert!(
        reactor
            .drag_manager
            .native_motion_active
            .load(std::sync::atomic::Ordering::Acquire)
    );

    let (input_tx, _input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);
    reactor.handle_event(Event::MissionControlNativeEntered);

    assert!(!reactor.drag_manager.actor.is_active());
    assert!(
        !reactor
            .drag_manager
            .native_motion_active
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert!(reactor.drag_manager.externally_controlled_window.is_none());
    assert!(reactor.drag_manager.preview_suppressed);

    reactor.handle_event(Event::MissionControlNativeExited);
    assert!(!reactor.drag_manager.preview_suppressed);
}

#[test]
fn it_ignores_windows_on_disabled_spaces() {
    let (mut apps, mut reactor) = test_context();
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![None]));

    reactor.handle_events(apps.make_app(1, make_windows(1)));

    let state_before = apps.windows.clone();
    let _events = apps.simulate_events();
    assert_eq!(state_before, apps.windows, "Window should not have been moved",);

    // Make sure it doesn't choke on destroyed events for ignored windows.
    reactor.handle_event(Event::WindowDestroyed(WindowId::new(1, 1)));
    reactor.handle_event(Event::WindowCreated(
        WindowId::new(1, 2),
        make_window(2),
        None,
        Some(MouseState::Up),
    ));
    reactor.handle_event(Event::WindowDestroyed(WindowId::new(1, 2)));
}

#[test]
fn it_keeps_discovered_windows_on_their_initial_screen() {
    let (mut apps, mut reactor) = test_context();
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let screen2 = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen1, screen2], vec![
        Some(SpaceId::new(1)),
        Some(SpaceId::new(2)),
    ]));

    let mut windows = make_windows(2);
    windows[1].frame.origin = CGPoint::new(1100., 100.);
    reactor.handle_events(apps.make_app(1, windows));

    let _events = apps.simulate_events();
    assert!(screen1.contains(apps.windows[&WindowId::new(1, 1)].frame.mid()));
    assert!(screen2.contains(apps.windows[&WindowId::new(1, 2)].frame.mid()));
}

#[test]
fn it_ignores_windows_on_nonzero_layers() {
    let (mut apps, mut reactor) = test_context();
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(SpaceId::new(1))]));

    reactor.handle_events(apps.make_app_with_opts(1, make_windows(1), None, true, false));

    let state_before = apps.windows.clone();
    let _events = apps.simulate_events();
    assert_eq!(state_before, apps.windows, "Window should not have been moved",);

    // Make sure it doesn't choke on destroyed events for ignored windows.
    reactor.handle_event(Event::WindowDestroyed(WindowId::new(1, 1)));
    reactor.handle_event(Event::WindowCreated(
        WindowId::new(1, 2),
        make_window(2),
        None,
        Some(MouseState::Up),
    ));
    reactor.handle_event(Event::WindowDestroyed(WindowId::new(1, 2)));
}

#[test]
fn handle_layout_response_groups_windows_by_app_and_screen() {
    let (mut apps, mut reactor) = test_context();
    let (raise_manager_tx, mut raise_manager_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_manager_tx;
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let screen2 = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen1, screen2], vec![
        Some(SpaceId::new(1)),
        Some(SpaceId::new(2)),
    ]));

    reactor.handle_events(apps.make_app(1, make_windows(2)));

    let mut windows = make_windows(2);
    windows[1].frame.origin = CGPoint::new(1100., 100.);
    reactor.handle_events(apps.make_app(2, windows));

    let _events = apps.simulate_events();
    while raise_manager_rx.try_recv().is_ok() {}

    reactor.handle_layout_response(
        layout::EventResponse {
            changed: true,
            raise_windows: vec![
                WindowId::new(1, 1),
                WindowId::new(1, 2),
                WindowId::new(2, 1),
                WindowId::new(2, 2),
            ],
            focus_window: None,
            boundary_hit: None,
            ..crate::layout_engine::EventResponse::default()
        },
        None,
        None,
    );
    let msg = raise_manager_rx.try_recv().expect("Should have sent an event").1;
    match msg {
        raise_manager::Event::RaiseRequest(RaiseRequest {
            raise_windows, focus_window, ..
        }) => {
            let raise_windows: HashSet<Vec<WindowId>> = raise_windows.into_iter().collect();
            let expected = [
                vec![WindowId::new(1, 1), WindowId::new(1, 2)],
                vec![WindowId::new(2, 1)],
                vec![WindowId::new(2, 2)],
            ]
            .into_iter()
            .collect();
            assert_eq!(raise_windows, expected);
            assert!(focus_window.is_none());
        }
        _ => panic!("Unexpected event: {msg:?}"),
    }
}

#[test]
fn handle_layout_response_includes_handles_for_raise_and_focus_windows() {
    let (mut apps, mut reactor) = test_context();
    let (raise_manager_tx, mut raise_manager_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_manager_tx;

    reactor.handle_events(apps.make_app(1, make_windows(1)));
    reactor.handle_events(apps.make_app(2, make_windows(1)));

    let _events = apps.simulate_events();
    while raise_manager_rx.try_recv().is_ok() {}
    reactor.handle_layout_response(
        layout::EventResponse {
            changed: true,
            raise_windows: vec![WindowId::new(1, 1)],
            focus_window: Some(WindowId::new(2, 1)),
            boundary_hit: None,
            ..crate::layout_engine::EventResponse::default()
        },
        None,
        None,
    );
    let msg = raise_manager_rx.try_recv().expect("Should have sent an event").1;
    match msg {
        raise_manager::Event::RaiseRequest(RaiseRequest { app_handles, .. }) => {
            assert!(app_handles.contains_key(&1));
            assert!(app_handles.contains_key(&2));
        }
        _ => panic!("Unexpected event: {msg:?}"),
    }
}

#[test]
fn workspace_switch_batches_all_window_positions_with_eui_enabled() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let _ = apps.requests();

    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(2),
    });
    apps.simulate_until_quiet(&mut reactor);
    let _ = apps.requests();

    let before = reactor.layout_update_count;
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    assert_eq!(reactor.layout_update_count - before, 1);

    let requests = apps.requests();
    assert!(
        requests.iter().any(|req| {
            matches!(
                req,
                Request::SetWindowFrames(positions, _, crate::actor::app::FrameMode::Position, true, _)
                    if positions.iter().any(|(wid, _)| *wid == WindowId::new(1, 1))
            )
        }),
        "expected a position-only workspace-switch batch with eui enabled: {requests:?}"
    );
}

#[test]
fn non_workspace_instant_layout_keeps_full_frame_batch() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let _ = apps.requests();

    let target = CGRect::new(CGPoint::new(25., 30.), CGSize::new(700., 650.));
    assert!(super::animation::AnimationManager::instant_layout(
        &mut reactor,
        space,
        &[(wid, target)],
        None,
    ));

    let requests = apps.requests();
    assert!(
        requests.iter().any(|request| matches!(
            request,
            Request::SetWindowFrames(frames, _, crate::actor::app::FrameMode::Full, true, _)
                if frames.as_slice() == [(wid, target)]
        )),
        "ordinary instant layouts must retain full-frame writes: {requests:?}"
    );
    assert!(
        requests.iter().all(|request| !matches!(
            request,
            Request::SetWindowFrames(_, _, crate::actor::app::FrameMode::Position, _, _)
        )),
        "the workspace-switch-only request escaped into an ordinary instant layout: {requests:?}"
    );
}

#[test]
fn workspace_switch_layout_falls_back_to_full_frames_for_size_changes() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let _ = apps.requests();

    let target = CGRect::new(CGPoint::new(25., 30.), CGSize::new(700., 650.));
    assert!(super::animation::AnimationManager::workspace_switch_layout(
        &mut reactor,
        space,
        &[(wid, target)],
        None,
    ));

    let requests = apps.requests();
    assert!(
        requests.iter().any(|request| matches!(
            request,
            Request::SetWindowFrames(frames, _, crate::actor::app::FrameMode::Full, true, _)
                if frames.as_slice() == [(wid, target)]
        )),
        "workspace layouts with size changes must retain full-frame writes: {requests:?}"
    );
    assert!(
        requests.iter().all(|request| !matches!(
            request,
            Request::SetWindowFrames(_, _, crate::actor::app::FrameMode::Position, _, _)
        )),
        "a size-changing workspace layout must not use position-only writes: {requests:?}"
    );
}

#[test]
fn app_rescue_after_clamped_hide_is_hidden_again() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    let workspaces = reactor.test_workspace_ids(space);
    assert!(reactor.set_test_active_workspace(space, workspaces[1]));
    assert!(reactor.assign_test_window_to_workspace(space, wid, workspaces[0]));
    let _ = apps.requests();
    assert!(reactor.update_layout_or_warn(false, true, None));
    let hidden_target = reactor.transaction_manager.get_target_frame(wsid).unwrap();
    let txid = reactor.transaction_manager.get_last_sent_txid(wsid);
    let _ = apps.requests();
    let clamped = CGRect::new(
        CGPoint::new(hidden_target.origin.x, hidden_target.origin.y - 41.),
        hidden_target.size,
    );
    let outcome = reactor
        .dispatch_workflow(Event::WindowFrameChanged(
            wid,
            clamped,
            Some(txid),
            Requested(true),
            Some(MouseState::Up),
        ))
        .unwrap();
    assert_eq!(outcome.arrange.passes, 0, "clamping must not cause a retry loop");
    reactor.apply_event_outcome(outcome);
    assert!(apps.requests().is_empty());

    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        CGRect::new(CGPoint::new(10., 48.), hidden_target.size),
        Some(txid),
        Requested(false),
        Some(MouseState::Up),
    ));
    let requests = apps.requests();
    assert!(
        requests.iter().any(|req| matches!(req,
            Request::SetWindowFrames(frames, _, _, _, _)
                if frames.iter().any(|(id, frame)| *id == wid && frame.same_as(hidden_target))
        )),
        "an app moving its parked window back on screen must trigger another hide: {requests:?}"
    );
    assert_eq!(
        reactor.test_workspace_for_window(space, wid),
        Some(workspaces[0])
    );
}

#[test]
fn topology_change_clears_stale_pending_hide_target_before_next_workspace_layout() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let _ = apps.requests();

    let wsid = reactor.test_window_server_id(wid);
    let workspaces = reactor.test_workspace_ids(space);
    let hidden_workspace = workspaces[0];
    let active_workspace = workspaces[1];

    assert!(reactor.set_test_active_workspace(space, active_workspace));
    assert!(reactor.assign_test_window_to_workspace(space, wid, hidden_workspace));

    if let Some(window) = reactor.state.windows.window_mut(wid) {
        window.frame_monotonic = CGRect::new(CGPoint::new(200.0, 200.0), CGSize::new(400.0, 400.0));
    }

    let gaps = reactor.config.settings.layout.gaps.clone();
    let hidden_target = reactor
        .layout_manager
        .layout_engine
        .calculate_layout_with_virtual_workspaces(
            &reactor.state.windows,
            space,
            screen,
            &gaps,
            Default::default(),
            |query_wid| {
                reactor.state.windows.window(query_wid).map(|window| window.frame_monotonic)
            },
            &[screen],
        )
        .into_iter()
        .find(|(layout_wid, _)| *layout_wid == wid)
        .map(|(_, frame)| frame)
        .expect("inactive-workspace window should still be laid out to a hidden position");

    let txid = reactor.transaction_manager.generate_next_txid(wsid);
    reactor.transaction_manager.store_txid(wsid, txid, hidden_target);

    assert!(!reactor.update_layout_or_warn(false, true, None));
    assert!(
        apps.requests().is_empty(),
        "a stale pending target suppresses the hide write before topology invalidation"
    );

    reactor.handle_event(space_state_event_with(
        vec![screen],
        vec![Some(space)],
        |state| {
            state.display_set_changed = true;
            state.active_window_spaces.insert(wsid, space);
        },
    ));
    let requests = apps.requests();
    assert!(
        requests.iter().any(|req| {
            matches!(req,
                Request::SetWindowFrames(frames, _, crate::actor::app::FrameMode::Full, true, _)
                    if frames.iter().any(|(req_wid, frame)| *req_wid == wid && frame.same_as(hidden_target))
            )
        }),
        "topology invalidation must resend the hidden-window frame write instead of treating the stale target as still pending: {requests:?}"
    );
}

#[test]
fn refreshing_hidden_window_does_not_steal_focus_across_displays() {
    for mouse_focus in [true, false] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let left_space = SpaceId::new(1);
        let right_space = SpaceId::new(2);
        let left = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
        reactor.handle_event(space_state_event(vec![left, right], vec![
            Some(left_space),
            Some(right_space),
        ]));
        apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
        let mut right_windows = make_windows(1);
        right_windows[0].frame.origin = CGPoint::new(1100., 100.);
        apps.make_app_and_settle(&mut reactor, 2, right_windows);

        let hidden = WindowId::new(1, 2);
        let destination = WindowId::new(2, 1);
        let inactive_workspace = reactor.test_workspace(left_space, 1);
        assert!(reactor.assign_test_window_to_workspace(left_space, hidden, inactive_workspace));
        reactor.handle_event(Event::ApplicationGloballyActivated(1));
        reactor.handle_event(Event::WindowServerFocusChanged(WindowId::new(1, 1), left_space));
        reactor.config.settings.mouse_follows_focus = true;
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;

        if mouse_focus {
            reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(destination)));
        } else {
            reactor.handle_event(focus_display_command(DisplaySelector::Direction(
                Direction::Right,
            )));
        }
        let (_, event) =
            raise_rx.try_recv().expect("cross-display focus must request the destination");
        let request = match (event, mouse_focus) {
            (raise_manager::Event::MouseRaiseRequest(request, _), true)
            | (raise_manager::Event::RaiseRequest(request), false) => request,
            _ => panic!("expected focus request with the correct origin"),
        };
        assert_eq!(request.focus_window.map(|(wid, _)| wid), Some(destination));
        assert!(raise_rx.try_recv().is_err());
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(destination, right_space));

        // A complete native snapshot includes windows parked on inactive virtual
        // workspaces, and must not turn their membership refresh into a focus request.
        let mut snapshot = reactor.space_state.clone();
        snapshot.membership_complete = true;
        snapshot.active_window_spaces = [
            (reactor.test_window_server_id(WindowId::new(1, 1)), left_space),
            (reactor.test_window_server_id(hidden), left_space),
            (reactor.test_window_server_id(destination), right_space),
        ]
        .into_iter()
        .collect();
        reactor.handle_event(Event::SpaceStateChanged(snapshot));

        let requests: Vec<_> = std::iter::from_fn(|| raise_rx.try_recv().ok()).collect();
        assert!(
            requests.is_empty(),
            "refreshing an unfocused hidden window must not raise or warp back to its display: {requests:?}"
        );
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(destination)
        );

        // The same refresh must still repair focus when the hidden window itself
        // is native focus, rather than an unrelated inventory entry.
        reactor.handle_event(Event::ApplicationGloballyActivated(1));
        reactor.handle_event(Event::WindowServerFocusChanged(hidden, left_space));
        reactor.send_layout_event(LayoutEvent::WindowAdded(left_space, hidden));
        let (_, raise_manager::Event::RaiseRequest(request)) = raise_rx
            .try_recv()
            .expect("hidden native focus must select a visible replacement")
        else {
            panic!("expected focus request")
        };
        assert_eq!(
            request.focus_window.map(|(wid, _)| wid),
            Some(WindowId::new(1, 1))
        );
    }
}

#[test]
fn pending_removal_refocus_during_auto_switch_uses_workspace_selection() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000.0, 1000.0))],
        vec![Some(space)],
    ));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
    let window = WindowId::new(1, 1);
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, window));
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_tx;
    reactor.refocus_manager.refocus_state = RefocusState::Pending(space);
    reactor
        .workspace_switch_manager
        .start_workspace_switch(WorkspaceSwitchOrigin::Auto);

    reactor.handle_layout_response(layout::EventResponse::default(), None, None);

    let (_, request) = raise_rx.try_recv().expect("pending removal must refocus the survivor");
    let raise_manager::Event::RaiseRequest(request) = request else {
        panic!("expected focus request")
    };
    assert_eq!(request.focus_window.map(|(wid, _)| wid), Some(window));
    assert!(raise_rx.try_recv().is_err());

    // A queued fallback can finish after a subsequent workspace switch. Its
    // activation belongs to Wm and must not take the user back again.
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_event(Event::ApplicationGloballyActivated(window.pid));
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        window.pid,
        Some(window),
        Quiet::Yes,
    ));
    reactor.handle_event(Event::ApplicationActivated(window.pid, request.focus_quiet));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
}

#[test]
fn empty_layout_response_during_auto_switch_does_not_refocus_cursor() {
    let mut reactor = test_reactor();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000.0, 1000.0))],
        vec![Some(space)],
    ));
    let (input_tx, mut input_rx) = actor::channel();
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);
    reactor.communication_manager.raise_manager_tx = raise_tx;
    reactor.config.settings.mouse_follows_focus = true;
    reactor
        .workspace_switch_manager
        .start_workspace_switch(WorkspaceSwitchOrigin::Auto);

    reactor.handle_layout_response(layout::EventResponse::default(), None, None);

    assert!(
        input_rx.try_recv().is_err(),
        "an observational response must not warp the cursor"
    );
    assert!(
        raise_rx.try_recv().is_err(),
        "an observational response must not steal focus"
    );
    assert_eq!(
        reactor.workspace_switch_manager.workspace_switch_state,
        WorkspaceSwitchState::Active
    );
}

#[test]
fn auto_workspace_switch_follows_activated_window_when_same_app_is_visible_elsewhere() {
    let (mut apps, mut reactor) = test_context();
    let (raise_manager_tx, mut raise_manager_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_manager_tx;

    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let stale_focus = WindowId::new(1, 1);
    let activated = WindowId::new(2, 1);
    let same_app_visible = WindowId::new(2, 2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.handle_events(apps.make_app(1, make_windows(1)));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(2));

    reactor.send_layout_event(LayoutEvent::WindowFocused(space, stale_focus));
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: None,
    });
    apps.simulate_until_quiet(&mut reactor);

    reactor.send_layout_event(LayoutEvent::WindowFocused(space, activated));
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: None,
    });
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, stale_focus));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    while raise_manager_rx.try_recv().is_ok() {}

    assert!(
        reactor.layout_manager.layout_engine.workspaces().is_window_in_active_workspace(
            &reactor.state.windows,
            space,
            same_app_visible
        ),
        "another window from the activated app should remain visible on the current workspace"
    );
    // Native ordering is independent of AX minimization and workspace ownership.
    let wsid = reactor.test_window_server_id(activated);
    let assignment = reactor.state.windows.workspace_for_window(activated);
    for event in [
        Event::WindowServerUnhidden(wsid),
        Event::WindowServerHidden(wsid),
        Event::WindowServerHidden(wsid),
        Event::WindowServerUnhidden(wsid),
        Event::WindowServerHidden(wsid),
    ] {
        reactor.handle_event(event);
        assert!(!reactor.state.windows.is_temporarily_unavailable(activated));
        assert_eq!(reactor.state.windows.workspace_for_window(activated), assignment);
    }
    let outcome = topology_workflow::handle_window_server_destroyed(
        &mut reactor.state,
        &reactor.transaction_manager,
        &mut reactor.drag_manager,
        topology_workflow::WindowServerLifecyclePayload {
            window_server_id: wsid,
            space,
            kind: SpaceEventKind::User,
        },
        topology_workflow::WindowServerDestroyedObservations {
            resolved_space: Some(space),
            active_spaces: [space].into_iter().collect(),
            ordered_in: Some(false),
            suitable: Some(true),
        },
    )
    .unwrap();
    reactor.apply_event_outcome(outcome);
    assert!(!reactor.state.windows.is_temporarily_unavailable(activated));
    let retired = reactor.state.windows.reconcile_app_inventory(
        activated.pid,
        &[same_app_visible],
        &HashSet::default(),
        |_, info| crate::model::window_store::InventoryWindowObservation {
            info,
            suitable: Some(true),
            ordered_in: Some(false),
        },
    );
    assert!(retired.is_empty());
    assert!(!reactor.state.windows.is_temporarily_unavailable(activated));
    // Drain the coalesced inventory request before testing activation itself.
    apps.requests();
    reactor.handle_event(Event::ApplicationGloballyActivated(activated.pid));
    reactor.handle_event(Event::WindowServerFocusChanged(same_app_visible, space));
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        activated.pid,
        Some(activated),
        Quiet::No,
    ));
    assert_eq!(reactor.main_window(), Some(same_app_visible));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(0),
        "Carbon activation must wait for the app thread to resolve its AX focus"
    );
    let activation_requests = apps.requests();
    assert!(
        activation_requests
            .iter()
            .all(|request| !matches!(request, Request::RefreshWindowInventory(_))),
        "Carbon activation should not enumerate every AX window: {activation_requests:?}"
    );
    assert!(
        activation_requests.iter().any(
            |request| matches!(request, Request::ApplicationGloballyActivated(pid) if *pid == activated.pid)
        ),
        "Carbon activation should be reconciled on the app thread: {activation_requests:?}"
    );
    assert!(raise_manager_rx.try_recv().is_err());

    // This is the resolved event emitted by the app thread after it refreshes
    // the current main window and applies quiet-activation bookkeeping.
    reactor.handle_event(Event::ApplicationActivated(activated.pid, Quiet::No));

    let requests = apps.requests();
    assert!(
        requests.iter().any(|request| match request {
            Request::SetWindowFrames(frames, _, _, _, _) =>
                frames.iter().any(|(wid, _)| *wid == activated),
            _ => false,
        }),
        "auto workspace switch should arrange the activated window immediately: {requests:?}"
    );

    let msg = raise_manager_rx.try_recv().expect("Should have sent an event").1;
    match msg {
        raise_manager::Event::RaiseRequest(RaiseRequest { focus_window, focus_quiet, .. }) => {
            assert_eq!(focus_window.map(|(wid, _)| wid), Some(activated));
            assert_eq!(focus_quiet, Quiet::Yes);
        }
        _ => panic!("Unexpected event: {msg:?}"),
    }
}

#[test]
fn same_app_native_focus_follows_window_to_workspace() {
    for mode in [LayoutMode::Scrolling] {
        for ax_first in [false, true] {
            let (mut apps, mut reactor) = test_context_with_workspace_count(2);
            let space = SpaceId::new(1);
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
            let first = WindowId::new(2, 1);
            let second = WindowId::new(2, 2);
            apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 2, make_windows(2));

            reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(1),
                follow: true,
                window_id: Some(second.idx.get()),
            });
            apps.simulate_until_quiet(&mut reactor);
            reactor.handle_event(Event::ApplicationMainWindowChanged(2, Some(second), Quiet::No));
            reactor.handle_event(Event::ApplicationGloballyActivated(second.pid));
            reactor.handle_event(Event::WindowServerFocusChanged(second, space));
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
                Some(1)
            );

            // Cmd+` changes native focus and AX main window without activating
            // the already-frontmost application again. Either event can arrive first.
            for window in [first, second] {
                let ax_event = Event::ApplicationMainWindowChanged(2, Some(window), Quiet::No);
                if ax_first {
                    reactor.handle_event(ax_event);
                    reactor.handle_event(Event::WindowServerFocusChanged(window, space));
                } else {
                    reactor.handle_event(Event::WindowServerFocusChanged(window, space));
                    reactor.handle_event(ax_event);
                }
                apps.simulate_until_quiet(&mut reactor);
                assert_eq!(
                    reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
                    Some(if window == first { 0 } else { 1 }),
                    "native focus must reveal {window:?} ({mode:?}, ax_first={ax_first})"
                );
                assert_eq!(
                    reactor.layout_manager.layout_engine.focused_window(),
                    Some(window)
                );
                assert!(screen.contains_rect(apps.windows[&window].frame));

                let updates = reactor.layout_update_count;
                reactor.handle_event(Event::WindowServerFocusChanged(window, space));
                assert_eq!(
                    reactor.layout_update_count, updates,
                    "duplicate focus must not arrange"
                );
                assert!(apps.requests().is_empty());
            }
        }
    }
}

#[test]
fn same_app_native_focus_respects_auto_switch_guards() {
    for guard in [
        "blacklist",
        "wake",
        "manual",
        "auto",
        "pending",
        "unmanaged",
        "disabled",
        "duplicate",
    ] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let visible = WindowId::new(2, 1);
        let hidden = if guard == "duplicate" {
            visible
        } else {
            WindowId::new(2, 2)
        };
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 2, make_windows(2));
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(visible, space));
        apps.simulate_until_quiet(&mut reactor);
        if guard != "duplicate" {
            reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(1),
                follow: false,
                window_id: Some(hidden.idx.get()),
            });
            apps.simulate_until_quiet(&mut reactor);
        }
        match guard {
            "blacklist" => reactor.config.settings.auto_focus_blacklist.push("com.testapp2".into()),
            "wake" => reactor.handle_event(Event::SystemWoke),
            "manual" | "auto" => {
                reactor.workspace_switch_manager.start_workspace_switch(if guard == "manual" {
                    WorkspaceSwitchOrigin::Manual
                } else {
                    WorkspaceSwitchOrigin::Auto
                });
                if guard == "manual" {
                    // The manual guard also covers the interval after the
                    // native switch completes but before its focus settles.
                    reactor.workspace_switch_manager.active_workspace_switch = None;
                }
            }
            "pending" => {
                let wsid = WindowServerId::new(20_003);
                reactor.handle_event(Event::WindowServerAppeared(
                    wsid,
                    space,
                    SpaceEventKind::User,
                ));
                reactor.update_partial_window_server_info(vec![WindowServerInfo {
                    id: wsid,
                    pid: 2,
                    layer: 0,
                    frame: screen,
                    min_frame: CGSize::ZERO,
                    max_frame: CGSize::ZERO,
                }]);
                assert!(reactor.state.windows.has_pending_window_for_pid(2));
            }
            "unmanaged" => {
                let window = reactor.state.windows.window_mut(hidden).unwrap();
                window.is_manageable = false;
                window.manage_override = Some(false);
            }
            "disabled" => reactor.active_spaces.clear(),
            "duplicate" => {}
            _ => unreachable!(),
        }
        apps.requests();
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;

        reactor.handle_event(Event::WindowServerFocusChanged(hidden, space));

        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
            Some(0),
            "native focus must respect {guard}"
        );
        assert!(
            raise_rx.try_recv().is_err(),
            "{guard} must not raise a hidden window"
        );
        assert!(
            apps.requests().is_empty(),
            "{guard} must not arrange hidden windows"
        );
    }
}

#[test]
fn native_focus_race_waits_for_new_window_activation() {
    let (mut apps, mut reactor) = test_context();
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_tx;
    let space = SpaceId::new(1);
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let pid = 2;
    let old = WindowId::new(pid, 1);
    let new = WindowId::new(pid, 2);
    let new_wsid = WindowServerId::new(20_002);
    let new_info = WindowServerInfo {
        id: new_wsid,
        pid,
        layer: 0,
        frame,
        min_frame: CGSize::ZERO,
        max_frame: CGSize::ZERO,
    };

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, pid, make_windows(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    while raise_rx.try_recv().is_ok() {}

    reactor.handle_event(Event::WindowServerAppeared(
        new_wsid,
        space,
        SpaceEventKind::User,
    ));
    reactor.update_partial_window_server_info(vec![new_info]);
    assert!(reactor.state.windows.has_pending_window_for_pid(pid));
    // A native membership snapshot confirms presence, not AX registration.
    reactor.reconcile_authoritative_active_window_snapshot(
        vec![
            (reactor.test_window_server_id(old), Some(space)),
            (new_wsid, Some(space)),
        ],
        true,
        &[],
    );
    assert!(reactor.state.windows.has_pending_window_for_pid(pid));
    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    reactor.handle_event(Event::WindowServerFocusChanged(old, space));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
    assert_ne!(reactor.layout_manager.layout_engine.focused_window(), Some(old));
    assert!(raise_rx.try_recv().is_err());

    // AX has not registered the native window yet, so its old main window is ambiguous.
    reactor.handle_event(Event::ApplicationActivated(pid, Quiet::No));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
    assert_ne!(reactor.layout_manager.layout_engine.focused_window(), Some(old));
    assert!(raise_rx.try_recv().is_err());

    reactor.handle_event(Event::WindowCreated(
        new,
        make_window_info(frame, Some(new_wsid), "New window", None),
        Some(new_info),
        None,
    ));
    assert!(!reactor.state.windows.has_pending_window_for_pid(pid));
    reactor.handle_event(Event::ApplicationMainWindowChanged(pid, Some(new), Quiet::No));
    reactor.handle_event(Event::ApplicationActivated(pid, Quiet::No));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(new));
    assert!(raise_rx.try_recv().is_err());
}

fn pending_activation_context() -> (Apps, Reactor, SpaceId, WindowId, WindowServerInfo) {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let frame = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let main = WindowId::new(2, 1);
    reactor.handle_event(space_state_event(vec![frame], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, main.pid, make_windows(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::ApplicationGloballyActivated(main.pid));
    reactor.handle_event(Event::WindowServerFocusChanged(main, space));
    let info = WindowServerInfo {
        id: WindowServerId::new(20_002),
        pid: main.pid,
        layer: 0,
        frame,
        min_frame: CGSize::ZERO,
        max_frame: CGSize::ZERO,
    };
    (apps, reactor, space, main, info)
}

fn assert_repeated_activation_follows_main(
    apps: &mut Apps,
    reactor: &mut Reactor,
    space: SpaceId,
    main: WindowId,
) {
    for _ in 0..2 {
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
        apps.simulate_until_quiet(reactor);
        reactor.handle_event(Event::ApplicationMainWindowChanged(
            main.pid,
            Some(main),
            Quiet::No,
        ));
        reactor.handle_event(Event::ApplicationActivated(main.pid, Quiet::No));
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
            Some(0)
        );
        assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(main));
        apps.simulate_until_quiet(reactor);
    }
}

#[test]
fn late_activation_cannot_switch_after_another_app_became_frontmost() {
    let (_, mut reactor, space, main, _) = pending_activation_context();
    reactor.handle_event(Event::ApplicationGloballyActivated(99));
    reactor.handle_event(Event::ApplicationActivated(main.pid, Quiet::No));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
}

#[test]
fn activation_follows_ax_restored_window_on_inactive_workspace() {
    for stale_metadata in [false, true] {
        let (mut apps, mut reactor, space, main, _) = pending_activation_context();
        let info = reactor.state.windows.window(main).unwrap().info.clone();
        let owner = reactor.state.windows.workspace_for_window(main);
        // ApplicationHidden/ApplicationShown use these same AX lifecycle events.
        reactor.handle_event(Event::WindowMinimized(main));
        if stale_metadata {
            reactor.state.windows.window_mut(main).unwrap().info.is_standard = false;
        }
        reactor.handle_event(Event::WindowDeminiaturized(main));
        if stale_metadata {
            reactor.handle_event(Event::WindowServerHidden(reactor.test_window_server_id(main)));
            reactor.discover_test_windows(main.pid, vec![(main, info)], vec![main]);
        }
        assert_eq!(reactor.state.windows.workspace_for_window(main), owner);
        reactor.handle_event(Event::ApplicationActivated(main.pid, Quiet::Yes));
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
            Some(1),
            "restoration and quiet activation must not select the window's workspace"
        );
        assert_repeated_activation_follows_main(&mut apps, &mut reactor, space, main);
    }
}

#[test]
fn unmapped_native_disappearance_restores_repeated_activation() {
    for disappearance in 0..3 {
        let (mut apps, mut reactor, space, main, info) = pending_activation_context();
        reactor.handle_event(Event::WindowServerAppeared(info.id, space, SpaceEventKind::User));
        reactor.update_partial_window_server_info(vec![info]);
        assert!(reactor.state.windows.has_pending_window_for_pid(main.pid));

        reactor.handle_event(match disappearance {
            0 => Event::WindowServerDestroyed(info.id, space, SpaceEventKind::User),
            1 => Event::WindowServerHidden(info.id),
            _ => Event::WindowClosed(info.id),
        });
        assert!(!reactor.state.windows.is_window_server_observed(info.id));
        assert!(!reactor.state.windows.has_pending_window_for_pid(main.pid));
        assert_repeated_activation_follows_main(&mut apps, &mut reactor, space, main);
    }
}

#[test]
fn window_appearance_retries_after_window_server_metadata_is_unavailable() {
    let (_, mut reactor, space, _, info) = pending_activation_context();
    let mut appear = |metadata: Option<WindowServerInfo>| {
        let outcome = topology_workflow::handle_window_server_appeared(
            &mut reactor.state,
            topology_workflow::WindowServerLifecyclePayload {
                window_server_id: info.id,
                space,
                kind: SpaceEventKind::User,
            },
            topology_workflow::WindowServerAppearedObservations {
                resolved_space: Some(space),
                active_spaces: [space].into_iter().collect(),
                mission_control_active: false,
                last_known_user_space: Some(space),
                window_server_info: metadata,
                app_known: metadata.is_some(),
                running_app_info: None,
            },
        )
        .unwrap();
        let requests = outcome.window_inventory_requests.clone();
        reactor.apply_event_outcome(outcome);
        requests
    };

    assert!(appear(None).is_empty());
    assert_eq!(appear(Some(info)).as_slice(), &[info.pid]);
    assert!(appear(Some(info)).is_empty());
}

#[test]
fn ignored_native_window_does_not_block_repeated_activation() {
    for non_normal_layer in [true, false] {
        let (mut apps, mut reactor, space, main, mut info) = pending_activation_context();
        if non_normal_layer {
            info.layer = 1;
        } else {
            info.frame.size = CGSize::new(1., 1.);
        }
        let outcome = topology_workflow::handle_window_server_appeared(
            &mut reactor.state,
            topology_workflow::WindowServerLifecyclePayload {
                window_server_id: info.id,
                space,
                kind: SpaceEventKind::User,
            },
            topology_workflow::WindowServerAppearedObservations {
                resolved_space: Some(space),
                active_spaces: [space].into_iter().collect(),
                mission_control_active: false,
                last_known_user_space: Some(space),
                window_server_info: Some(info),
                app_known: true,
                running_app_info: None,
            },
        )
        .unwrap();
        reactor.apply_event_outcome(outcome);
        // Later metadata snapshots must not turn an ignored window into a barrier.
        reactor.update_partial_window_server_info(vec![info]);
        assert!(!reactor.state.windows.is_window_server_observed(info.id));
        assert!(!reactor.state.windows.has_pending_window_for_pid(main.pid));
        assert_repeated_activation_follows_main(&mut apps, &mut reactor, space, main);
    }
}

#[test]
fn wake_restored_activation_does_not_switch_workspace_before_user_input() {
    for woke in [true, false] {
        for input in [
            Event::MouseUp(crate::actor::drag::MouseButton::Left),
            Event::KeyboardInput,
        ] {
            let (mut apps, mut reactor) = test_context();
            let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
            let space = SpaceId::new(1);
            let activated = WindowId::new(2, 1);

            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
            apps.make_app_and_settle(&mut reactor, 2, make_windows(2));
            reactor.send_layout_event(LayoutEvent::WindowFocused(space, activated));
            reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(1),
                follow: false,
                window_id: None,
            });
            reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
            apps.simulate_until_quiet(&mut reactor);

            reactor.handle_event(if woke {
                Event::SystemWoke
            } else {
                Event::SessionDidBecomeActive
            });
            reactor.handle_event(Event::ApplicationGloballyActivated(activated.pid));
            reactor.handle_event(Event::ApplicationActivated(activated.pid, Quiet::No));

            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
                Some(0),
                "loginwindow's restored activation must not change virtual workspaces"
            );

            // A real input event ends lifecycle suppression, so normal click/Dock/keyboard
            // activation semantics continue to work after recovery.
            reactor.handle_event(input);
            reactor.handle_event(Event::ApplicationActivated(activated.pid, Quiet::No));
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
                Some(1),
                "auto workspace switching should resume after explicit user input"
            );
        }
    }
}

#[test]
fn dock_activation_does_not_reposition_visible_scrolling_window() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(600., 600.));
    let space = SpaceId::new(1);
    let pid = 2;
    let activated = WindowId::new(pid, 3);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, pid, make_windows(3));

    apps.simulate_until_quiet(&mut reactor);
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, WindowId::new(pid, 1)));
    apps.simulate_until_quiet(&mut reactor);
    let _ = apps.requests();

    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    let _ = apps.requests();
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        pid,
        Some(activated),
        Quiet::No,
    ));

    let outcome = reactor
        .dispatch_workflow(Event::ApplicationActivated(pid, Quiet::No))
        .expect("resolved Dock activation");
    assert!(outcome.arrange.passes == 0);
    assert!(outcome.layout_events.is_empty());
    assert_eq!(outcome.focused_window, Some(activated));

    reactor.apply_event_outcome(outcome);
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(activated)
    );
    assert!(
        apps.requests().is_empty(),
        "activating a visible scrolling window should not reposition the strip"
    );
}

#[test]
fn carbon_activation_is_replayed_when_it_arrives_before_app_registration() {
    let (mut apps, mut reactor) = test_context();
    let pid = 7;

    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    assert!(apps.requests().is_empty());

    reactor.handle_events(apps.make_app_with_opts(
        pid,
        make_windows(1),
        Some(WindowId::new(pid, 1)),
        true,
        true,
    ));

    let requests = apps.requests();
    assert!(
        requests.iter().any(
            |request| matches!(request, Request::ApplicationGloballyActivated(request_pid) if *request_pid == pid)
        ),
        "launching the current Carbon-frontmost app must replay activation on its app thread: {requests:?}"
    );
}

#[test]
fn duplicate_carbon_activation_is_forwarded_to_app_thread_once() {
    let (mut apps, mut reactor) = test_context();
    let pid = 7;

    reactor.handle_events(apps.make_app(pid, make_windows(1)));
    let _ = apps.requests();

    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    reactor.handle_event(Event::ApplicationGloballyActivated(pid));

    let activation_count = apps
        .requests()
        .iter()
        .filter(|request| matches!(request, Request::ApplicationGloballyActivated(request_pid) if *request_pid == pid))
        .count();
    assert_eq!(activation_count, 1);
}

#[test]
fn native_focus_refreshes_stale_window_admission() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(7, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, wid.pid, make_windows(1));
    let fresh = reactor.state.windows.window(wid).unwrap().info.clone();
    reactor.handle_event(Event::WindowMinimized(wid));
    let stale = reactor.state.windows.window_mut(wid).unwrap();
    stale.info.is_minimized = false;
    stale.is_manageable = false;
    let _ = apps.requests();
    assert!(reactor.query_window_info(wid).is_none());

    reactor.handle_event(Event::WindowServerFocusChanged(wid, space));
    let token = apps
        .requests()
        .into_iter()
        .find_map(|request| match request {
            Request::RefreshWindowInventory(token) => Some(token),
            _ => None,
        })
        .expect("native focus must refresh a known window with stale admission metadata");
    reactor.handle_event(Event::WindowsDiscovered {
        pid: wid.pid,
        token,
        successful: true,
        new: vec![(wid, fresh)],
        known_visible: vec![wid],
    });

    assert!(reactor.query_window_info(wid).is_some());
    assert!(has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn carbon_activation_refreshes_inventory_once_when_no_windows_are_admitted() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, SpaceId::new(1), 7, make_windows(1));
    reactor.state.windows.window_mut(WindowId::new(7, 1)).unwrap().is_manageable = false;
    let _ = apps.requests();
    reactor.handle_event(Event::ApplicationGloballyActivated(7));
    reactor.handle_event(Event::ApplicationGloballyActivated(7));
    assert_eq!(
        apps.requests()
            .into_iter()
            .filter(|request| matches!(request, Request::RefreshWindowInventory(_)))
            .count(),
        1,
        "activation must recover missed window creation/show notifications"
    );
}

#[test]
fn focus_and_activation_do_not_rescan_intentionally_excluded_windows() {
    for case in [
        "healthy",
        "unmanaged",
        "minimized",
        "nonstandard",
        "child",
        "role",
        "layer",
    ] {
        for native_focus in [false, true] {
            let (mut apps, mut reactor) = test_context();
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
            let space = SpaceId::new(1);
            let wid = WindowId::new(7, 1);
            apps.make_app_and_settle_on_screen(
                &mut reactor,
                screen,
                space,
                wid.pid,
                make_windows(1),
            );
            let window = reactor.state.windows.window_mut(wid).unwrap();
            if case != "healthy" {
                window.is_manageable = false;
            }
            match case {
                "unmanaged" => window.manage_override = Some(false),
                "minimized" => window.info.is_minimized = true,
                "nonstandard" => window.info.is_standard = false,
                "child" => window.info.is_root = false,
                "role" => window.info.ax_role = Some("AXTextField".into()),
                "layer" => {
                    let wsid = WindowServerId(u32::MAX - 7);
                    window.info.sys_id = Some(wsid);
                    reactor.track_test_window_server_info(wsid, wid.pid, screen);
                    let mut info = reactor.state.windows.get_window_server_info(wsid).unwrap();
                    info.layer = 1;
                    reactor.state.windows.track_window_server_info(info);
                }
                _ => {}
            }
            let _ = apps.requests();
            reactor.handle_event(if native_focus {
                Event::WindowServerFocusChanged(wid, space)
            } else {
                Event::ApplicationGloballyActivated(wid.pid)
            });
            assert!(
                !apps
                    .requests()
                    .iter()
                    .any(|request| matches!(request, Request::RefreshWindowInventory(_))),
                "must not rescan {case} windows on native_focus={native_focus}"
            );
        }
    }
}

#[test]
fn carbon_activation_refreshes_inventory_when_windows_are_missing() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, SpaceId::new(1), 7, make_windows(1));
    reactor.handle_event(Event::WindowDestroyed(WindowId::new(7, 1)));
    let _ = apps.requests();
    reactor.handle_event(Event::ApplicationGloballyActivated(7));
    assert!(
        apps.requests()
            .iter()
            .any(|request| matches!(request, Request::RefreshWindowInventory(_)))
    );
}

#[test]
fn carbon_activation_is_forwarded_during_refresh_quarantine() {
    let (mut apps, mut reactor) = test_context();
    let pid = 7;

    reactor.handle_events(apps.make_app(pid, make_windows(1)));
    let _ = apps.requests();
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));

    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    assert!(apps.requests().iter().any(
        |request| matches!(request, Request::ApplicationGloballyActivated(request_pid) if *request_pid == pid)
    ));
}

#[test]
fn focus_follows_mouse_emits_focus_without_explicit_arrange() {
    let reactor = test_reactor();
    let space = SpaceId::new(1);
    let window = WindowId::new(7, 1);

    let outcome = window_workflow::handle_mouse_moved_over_window(
        &reactor.app_manager,
        window_workflow::MouseMovedPayload {
            window: Some(window),
            should_sync: true,
            is_main: true,
            needs_layout_sync: true,
            active_space: Some(space),
        },
        &Default::default(),
    )
    .expect("mouse focus workflow");

    assert!(outcome.arrange.passes == 0);
    assert!(matches!(
        outcome.layout_events.as_slice(),
        [LayoutEvent::WindowFocused(event_space, event_window)]
            if *event_space == space && *event_window == window
    ));
}

#[test]
fn mouse_hit_missing_from_inventory_refreshes_its_owner_once() {
    let mut reactor = test_reactor();
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.))],
        vec![Some(SpaceId::new(1))],
    ));
    let pid = 91;
    let wsid = WindowServerId::new(910);
    let (app_tx, mut app_rx) = actor::channel();
    reactor.app_manager.apps.insert(pid, AppState {
        info: AppInfo {
            bundle_id: Some("com.test.mouse-discovery".into()),
            localized_name: Some("Mouse Discovery".into()),
        },
        handle: AppThreadHandle::new_for_test(app_tx),
    });
    reactor.state.windows.track_window_server_info(WindowServerInfo {
        id: wsid,
        pid,
        layer: 0,
        frame: CGRect::new(CGPoint::ZERO, CGSize::new(800.0, 600.0)),
        min_frame: CGSize::ZERO,
        max_frame: CGSize::ZERO,
    });
    reactor.handle_event(Event::MouseMoved(wsid));
    let (_, Request::RefreshWindowInventory(token)) = app_rx.try_recv().unwrap() else {
        panic!("expected inventory refresh");
    };
    reactor.handle_event(Event::MouseMoved(wsid));
    assert!(app_rx.try_recv().is_err());
    assert!(!reactor.window_inventory_manager.pending.contains(&pid));
    reactor.handle_event(Event::WindowsDiscovered {
        pid,
        token,
        successful: true,
        new: vec![],
        known_visible: vec![],
    });
    // A modal surface absent from AXWindows must not trigger a new scan on
    // every mouse event after the previous inventory request has completed.
    while app_rx.try_recv().is_ok() {}
    reactor.handle_event(Event::MouseMoved(wsid));
    assert!(app_rx.try_recv().is_err());
    reactor.handle_event(Event::MouseMoved(WindowServerId::new(911)));
    reactor.handle_event(Event::MouseMoved(wsid));
    assert!(matches!(
        app_rx.try_recv(),
        Ok((_, Request::RefreshWindowInventory(_)))
    ));
}

#[test]
fn mouse_over_current_focus_skips_space_queries_and_outcome_processing() {
    let (mut reactor, window, wsid, space, _, _) = reactor_with_window_on_space1();
    reactor.send_layout_event(LayoutEvent::WindowAdded(space, window));
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, window));
    let _ = reactor
        .main_window_tracker
        .handle_event(&Event::ApplicationGloballyActivated(window.pid));
    let _ = reactor
        .main_window_tracker
        .handle_event(&Event::WindowServerFocusChanged(window, space));
    assert_eq!(reactor.main_window(), Some(window));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(window)
    );
    reactor.event_outcome_phase_trace.clear();
    let before = window_server::window_space_query_count();
    for _ in 0..100 {
        reactor.handle_loop_event(Event::MouseMoved(wsid));
    }
    assert_eq!(window_server::window_space_query_count(), before);
    assert!(reactor.event_outcome_phase_trace.is_empty());

    // Actual focus can change without the pointer changing windows.
    let _ = reactor.main_window_tracker.handle_event(&Event::WindowServerFocusChanged(
        WindowId::new(window.pid, 999),
        space,
    ));
    window_server::set_window_spaces_override(wsid, Some(vec![space.get()]));
    reactor.handle_loop_event(Event::MouseMoved(wsid));
    window_server::set_window_spaces_override(wsid, None);
    assert_eq!(window_server::window_space_query_count(), before + 1);
    assert!(!reactor.event_outcome_phase_trace.is_empty());
}

#[test]
fn focus_follows_mouse_raise_is_quiet_so_stale_main_window_cannot_switch_workspace() {
    let reactor = test_reactor();
    let space = SpaceId::new(1);
    let window = WindowId::new(7, 1);

    let outcome = window_workflow::handle_mouse_moved_over_window(
        &reactor.app_manager,
        window_workflow::MouseMovedPayload {
            window: Some(window),
            should_sync: true,
            is_main: false,
            needs_layout_sync: true,
            active_space: Some(space),
        },
        &Default::default(),
    )
    .expect("mouse focus workflow");

    match outcome.raise_requests.as_slice() {
        [
            raise_manager::Event::MouseRaiseRequest(
                RaiseRequest { focus_window, focus_quiet, .. },
                _,
            ),
        ] => {
            assert_eq!(focus_window.map(|(wid, _)| wid), Some(window));
            assert_eq!(*focus_quiet, Quiet::Yes);
        }
        other => panic!("Unexpected raise requests: {other:?}"),
    }
    assert!(matches!(
        outcome.layout_events.as_slice(),
        [LayoutEvent::WindowFocused(event_space, event_window)]
            if *event_space == space && *event_window == window
    ));
}

#[test]
fn resolved_activation_without_main_window_follows_sole_admitted_window() {
    let (_, mut reactor, space, main, _) = pending_activation_context();
    reactor.handle_event(Event::ApplicationMainWindowChanged(main.pid, None, Quiet::No));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );

    reactor.handle_event(Event::ApplicationActivated(main.pid, Quiet::No));

    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(0)
    );
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(main));
}

#[test]
fn resolved_activation_without_main_window_does_not_choose_arbitrary_app_window() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid = 2;

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, pid, make_windows(2));
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, WindowId::new(pid, 1)));
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: None,
    });
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    reactor.handle_event(Event::ApplicationMainWindowChanged(pid, None, Quiet::No));
    reactor.handle_event(Event::ApplicationActivated(pid, Quiet::No));

    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(0)
    );
}

#[test]
fn windows_discovered_does_not_reintroduce_inactive_workspace_window() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));

    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(2),
    });
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);

    reactor.discover_test_windows(1, vec![], vec![WindowId::new(1, 1), WindowId::new(1, 2)]);

    assert_eq!(reactor.test_active_workspace_windows(space), vec![
        WindowId::new(1, 2)
    ]);
}

#[test]
fn workspace_query_uses_authoritative_assignment_after_move() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

    reactor.handle_test_layout_command(LayoutCommand::CreateWorkspace);
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(wid.idx.get()),
    });
    apps.simulate_until_quiet(&mut reactor);

    let workspaces = reactor.test_workspace_ids(space);
    let ws1 = workspaces[0];
    let ws2 = workspaces[1];

    assert_eq!(reactor.test_workspace_for_window(space, wid), Some(ws2));

    let queried = reactor.query_workspaces(Some(space));
    assert_eq!(queried[0].window_count, 0);
    assert_eq!(queried[1].window_count, 1);
    assert_eq!(queried[1].windows[0].id, wid);
    assert_eq!(
        reactor.test_workspace_windows(space, ws1),
        Vec::<WindowId>::new()
    );
    assert_eq!(reactor.test_workspace_windows(space, ws2), vec![wid]);
}

#[test]
fn workspace_query_exposes_scrolling_order_for_inactive_workspace() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let w1 = WindowId::new(1, 1);
    let w2 = WindowId::new(1, 2);
    let w3 = WindowId::new(1, 3);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));

    apps.simulate_until_quiet(&mut reactor);

    // The latest window is selected. Moving it left changes topology without changing
    // workspace membership/insertion order.
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Left));
    apps.simulate_until_quiet(&mut reactor);
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, w2));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);

    let queried = reactor.query_workspaces(Some(space));
    let inactive = &queried[0];
    assert!(!inactive.is_active);
    assert_eq!(
        inactive.focused_window,
        Some(w2),
        "inactive workspace lost remembered focus"
    );
    assert_eq!(
        inactive.windows.iter().map(|window| window.id).collect::<Vec<_>>(),
        vec![w1, w3, w2]
    );
    assert_eq!(
        inactive
            .windows
            .iter()
            .map(|window| window.layout_position.map(|position| (position.column, position.row)))
            .collect::<Vec<_>>(),
        vec![Some((0, 0)), Some((1, 0)), Some((2, 0))]
    );
    for window in &inactive.windows {
        assert_eq!(
            reactor.query_window_info(window.id).unwrap().layout_position,
            window.layout_position
        );
    }
}

#[test]
fn windows_query_exposes_scrolling_order() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let w1 = WindowId::new(1, 1);
    let w2 = WindowId::new(1, 2);
    let w3 = WindowId::new(1, 3);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));

    apps.simulate_until_quiet(&mut reactor);

    // Moving the selected window left changes scroll order without changing the
    // membership order the window store reports.
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Left));
    apps.simulate_until_quiet(&mut reactor);

    let queried = reactor.query_windows(Some(space));
    assert_eq!(queried.iter().map(|window| window.id).collect::<Vec<_>>(), vec![
        w1, w3, w2
    ]);
    assert_eq!(
        queried
            .iter()
            .map(|window| window.layout_position.map(|position| (position.column, position.row)))
            .collect::<Vec<_>>(),
        vec![Some((0, 0)), Some((1, 0)), Some((2, 0))]
    );
    for window in queried {
        assert_eq!(
            reactor.query_window_info(window.id).unwrap().layout_position,
            window.layout_position
        );
    }
}

#[test]
fn per_display_workspace_to_display_moves_contents_to_corresponding_ordinal() {
    let (mut apps, mut reactor, a, b) = two_displays(Default::default());
    let window = WindowId::new(1, 1);
    let source = reactor.test_workspace_ids(a)[0];
    let target = reactor.test_workspace_ids(b)[0];
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWorkspaceToDisplay {
            selector: DisplaySelector::Index(1),
            wrap_around: false,
        },
    )));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(b));
    assert_eq!(reactor.state.windows.workspace_for_window(window), Some(target));
    let ws = reactor.layout_manager.layout_engine.workspaces();
    assert_eq!(ws.active_workspace(a), Some(source));
    assert_eq!(ws.active_workspace(b), Some(target));
    assert!(!reactor.layout_manager.layout_engine.is_window_floating(window));
}

#[test]
fn moving_workspace_direction_wrap_is_opt_in() {
    let horizontal = [
        CGRect::new(CGPoint::new(2000., 0.), CGSize::new(1000., 1000.)),
        CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.)),
        CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.)),
    ];
    let vertical = [
        CGRect::new(CGPoint::new(-212., -1049.), CGSize::new(1920., 1049.)),
        CGRect::new(CGPoint::new(0., 34.), CGSize::new(1512., 948.)),
    ];
    for (frames, direction) in [
        (horizontal.as_slice(), Direction::Right),
        (vertical.as_slice(), Direction::Left),
        (vertical.as_slice(), Direction::Right),
    ] {
        let (mut apps, mut reactor) = test_context();
        let spaces: Vec<_> = (1..=frames.len()).map(|id| SpaceId::new(id as _)).collect();
        reactor.handle_event(space_state_event(
            frames.to_vec(),
            spaces.iter().copied().map(Some).collect(),
        ));

        let mut window = make_window(1);
        window.frame = CGRect::new(
            CGPoint::new(frames[0].origin.x + 100., frames[0].origin.y + 100.),
            CGSize::new(400., 400.),
        );
        apps.make_app_and_settle(&mut reactor, 1, vec![window]);
        let moved = WindowId::new(1, 1);

        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWorkspaceToDisplay {
                selector: DisplaySelector::Direction(direction),
                wrap_around: false,
            },
        )));
        assert_eq!(reactor.assigned_space_for_window_id(moved), Some(spaces[0]));

        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWorkspaceToDisplay {
                selector: DisplaySelector::Direction(direction),
                wrap_around: true,
            },
        )));
        assert_eq!(reactor.assigned_space_for_window_id(moved), Some(spaces[1]));
    }
}

#[test]
fn app_rule_tags_are_read_during_discovery_and_title_reapplication() {
    let window = WindowId::new(1, 1);
    let native = WindowServerId::new(10_001);
    for (tags, expected_index) in [(Some(130), 1), (Some(2), 0), (None, 0)] {
        let settings = crate::common::config::VirtualWorkspaceSettings {
            default_workspace_count: 2,
            reapply_app_rules_on_title_change: true,
            app_rules: vec![crate::common::config::AppWorkspaceRule {
                window_tags: Some(130),
                title_regex: Some("Window|matched".into()),
                workspace: Some(WorkspaceSelector::Index(1)),
                ..Default::default()
            }],
            ..Default::default()
        };
        let (mut apps, mut reactor) =
            (Apps::new(), test_reactor_with_workspace_settings(&settings));
        reactor.config.virtual_workspaces = settings;
        let space = SpaceId::new(1);
        reactor.handle_event(space_state_event(
            vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
            vec![Some(space)],
        ));
        crate::sys::window_server::set_window_tags_override(native, tags);
        make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(window));
        assert_eq!(
            reactor.test_workspace_for_window(space, window),
            Some(reactor.test_workspace(space, expected_index))
        );
        let first = reactor.test_workspace(space, 0);
        reactor.assign_test_window_to_workspace(space, window, first);
        reactor.handle_event(Event::WindowTitleChanged(window, "matched".into()));
        assert_eq!(
            reactor.test_workspace_for_window(space, window),
            Some(reactor.test_workspace(space, expected_index))
        );
        crate::sys::window_server::set_window_tags_override(native, None);
    }
}

#[test]
fn title_change_reapply_does_not_rebalance_unchanged_layout() {
    let (mut apps, mut reactor) = test_context();
    reactor.config.virtual_workspaces.reapply_app_rules_on_title_change = true;

    let space = SpaceId::new(1);
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(space)]));

    make_active_app_with_count(&mut apps, &mut reactor, 1, 3, Some(WindowId::new(1, 1)));

    assert!(reactor.layout_manager.layout_engine.selected_window(space).is_some());
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Up));
    apps.simulate_until_quiet(&mut reactor);

    let modified = test_layout(&mut reactor, space, full_screen);

    reactor.handle_event(Event::WindowTitleChanged(
        WindowId::new(1, 1),
        "Renamed window".to_string(),
    ));

    assert_eq!(test_layout(&mut reactor, space, full_screen), modified);
}

#[test]
fn title_change_rule_moves_window_to_matching_workspace() {
    let settings = crate::common::config::VirtualWorkspaceSettings {
        default_workspace_count: 2,
        reapply_app_rules_on_title_change: true,
        app_rules: vec![crate::common::config::AppWorkspaceRule {
            app_id: Some("com.testapp1".into()),
            workspace: Some(WorkspaceSelector::Index(1)),
            title_substring: Some("matched title".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (mut apps, mut reactor) = (Apps::new(), test_reactor_with_workspace_settings(&settings));
    reactor.config.virtual_workspaces = settings;
    let space = SpaceId::new(1);
    let window = WindowId::new(1, 1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
        vec![Some(space)],
    ));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(window));

    let initial = reactor.test_workspace_for_window(space, window).unwrap();
    reactor.handle_event(Event::WindowTitleChanged(window, "matched title".into()));

    assert_ne!(reactor.test_workspace_for_window(space, window), Some(initial));
    assert_eq!(
        reactor.test_workspace_for_window(space, window),
        Some(reactor.test_workspace(space, 1))
    );
}

#[test]
fn title_change_non_title_fallback_preserves_manually_moved_workspace() {
    let settings = crate::common::config::VirtualWorkspaceSettings {
        default_workspace_count: 3,
        reapply_app_rules_on_title_change: true,
        app_rules: vec![
            crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp1".into()),
                workspace: Some(WorkspaceSelector::Index(1)),
                ..Default::default()
            },
            crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp1".into()),
                workspace: Some(WorkspaceSelector::Index(1)),
                title_substring: Some("btop".into()),
                size: Some(crate::common::config::AppRuleSize { w: Some(80.0), h: None }),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let (mut apps, mut reactor) = (Apps::new(), test_reactor_with_workspace_settings(&settings));
    reactor.config.virtual_workspaces = settings;
    let space = SpaceId::new(1);
    let window = WindowId::new(1, 1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
        vec![Some(space)],
    ));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(window));

    let manually_selected = reactor.test_workspace(space, 2);
    assert!(
        reactor
            .layout_manager
            .layout_engine
            .workspaces_mut()
            .assign_window_to_workspace(
                &mut reactor.state.windows,
                space,
                window,
                manually_selected,
            )
    );

    reactor.handle_event(Event::WindowTitleChanged(window, "ordinary shell".into()));

    assert_eq!(
        reactor.test_workspace_for_window(space, window),
        Some(manually_selected)
    );
}

#[test]
fn rediscovering_an_unchanged_inventory_does_not_raise_or_refocus() {
    let settings = crate::common::config::VirtualWorkspaceSettings {
        app_rules: vec![crate::common::config::AppWorkspaceRule {
            app_id: Some("com.testapp1".into()),
            workspace: Some(WorkspaceSelector::Index(0)),
            focus: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    let (mut apps, mut reactor) = (Apps::new(), test_reactor_with_workspace_settings(&settings));
    reactor.config.virtual_workspaces = settings;
    let (raise_manager_tx, mut raise_manager_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_manager_tx;
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let focused = WindowId::new(1, 2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(focused));

    apps.simulate_until_quiet(&mut reactor);
    while raise_manager_rx.try_recv().is_ok() {}
    let _ = apps.requests();
    let focused_before = reactor.layout_manager.layout_engine.focused_window();
    let windows_before = reactor.test_active_workspace_windows(space);

    reactor.handle_event(Event::WindowInvalidated(
        WindowId::new(1, 99),
        super::WindowInvalidationSource::AxDestroyedNotification,
    ));
    let token = apps
        .requests()
        .into_iter()
        .find_map(|request| match request {
            Request::RefreshWindowInventory(token) => Some(token),
            _ => None,
        })
        .expect("an invalidated element requests an inventory refresh");

    reactor.handle_event(Event::WindowsDiscovered {
        pid: 1,
        token,
        successful: true,
        new: vec![
            (WindowId::new(1, 1), make_window(1)),
            (WindowId::new(1, 2), make_window(2)),
        ],
        known_visible: vec![WindowId::new(1, 1), WindowId::new(1, 2)],
    });
    apps.simulate_until_quiet(&mut reactor);

    let mut raises = vec![];
    while let Ok(event) = raise_manager_rx.try_recv() {
        raises.push(event);
    }
    assert!(
        raises.is_empty(),
        "an inventory that changed nothing must not raise or refocus: {raises:?}"
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        focused_before
    );
    assert_eq!(reactor.test_active_workspace_windows(space), windows_before);
}
#[test]
fn menu_open_state_is_cleared_when_owner_deactivates() {
    let mut reactor = test_reactor();
    let (input_tx, mut input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);

    reactor.handle_event(Event::MenuOpened(1));
    let disable = input_rx.try_recv().expect("menu-open should update event tap").1;
    assert!(matches!(
        disable,
        crate::actor::input::Request::SetFocusFollowsMouseEnabled(false)
    ));
    assert_eq!(reactor.menu_manager.menu_state, MenuState::Open {
        owner: 1,
        window: None
    });

    reactor.handle_event(Event::ApplicationDeactivated(1));
    let enable = input_rx
        .try_recv()
        .expect("app deactivation should re-enable focus-follows-mouse")
        .1;
    assert!(matches!(
        enable,
        crate::actor::input::Request::SetFocusFollowsMouseEnabled(true)
    ));
    assert_eq!(reactor.menu_manager.menu_state, MenuState::Closed);
}

#[test]
fn stale_menu_open_state_is_cleared_when_other_app_activates() {
    let mut reactor = test_reactor();
    let (input_tx, mut input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);

    reactor.handle_event(Event::MenuOpened(1));
    let _ = input_rx.try_recv().expect("menu-open should update event tap");
    assert_eq!(reactor.menu_manager.menu_state, MenuState::Open {
        owner: 1,
        window: None
    });

    reactor.handle_event(Event::ApplicationGloballyActivated(2));
    let enable = input_rx
        .try_recv()
        .expect("activation of another app should clear stale menu state")
        .1;
    assert!(matches!(
        enable,
        crate::actor::input::Request::SetFocusFollowsMouseEnabled(true)
    ));
    assert_eq!(reactor.menu_manager.menu_state, MenuState::Closed);
}

#[test]
fn hover_recovers_when_menu_window_dismisses_without_ax_close() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let pid = 1234;
    let first = WindowId::new(pid, 1);
    let guest = WindowId::new(pid, 2);
    let picker = WindowServerId::new(12_340_003);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1512., 982.));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    make_active_app(&mut apps, &mut reactor, pid, make_windows(2), Some(first));

    let (input_tx, mut input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);
    reactor.handle_event(Event::MenuWindowOpened(pid, picker));
    assert!(matches!(
        input_rx.try_recv(),
        Ok((
            _,
            crate::actor::input::Request::SetFocusFollowsMouseEnabled(false)
        ))
    ));
    assert!(
        reactor
            .notification_manager
            .last_sls_notification_ids
            .contains(&picker.as_u32()),
        "the menu must receive native lifetime events even before window discovery"
    );
    reactor.transient_focus.native(picker, pid, space, Some(Blocking));

    window_server::set_window_ordered_in_override(picker, Some(true));
    reactor.handle_event(Event::ApplicationMainWindowChanged(pid, Some(guest), Quiet::No));
    assert!(
        !std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| matches!(
            request,
            crate::actor::input::Request::SetFocusFollowsMouseEnabled(true)
        )),
        "a still-ordered-in menu must keep hover disabled"
    );

    window_server::set_window_ordered_in_override(picker, Some(false));
    reactor.handle_event(Event::ApplicationMainWindowChanged(pid, Some(first), Quiet::No));
    window_server::set_window_ordered_in_override(picker, None);
    assert!(
        std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| matches!(
            request,
            crate::actor::input::Request::SetFocusFollowsMouseEnabled(true)
        )),
        "the hidden menu must release hover without an AX menu-close event"
    );

    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_tx;
    reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(guest)));
    assert!(
        matches!(
            raise_rx.try_recv(),
            Ok((_, raise_manager::Event::MouseRaiseRequest(RaiseRequest { focus_window, .. }, _)))
                if focus_window.is_some_and(|(window, _)| window == guest)
        ),
        "moving the cursor into the other window must request focus again"
    );
}

#[test]
fn menu_replacement_ignores_late_dismissal_of_hidden_window() {
    let mut reactor = test_reactor();
    let (input_tx, mut input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);
    let first = WindowServerId::new(12_340_003);
    let second = WindowServerId::new(12_340_004);

    reactor.handle_event(Event::MenuWindowOpened(1, first));
    window_server::set_window_ordered_in_override(first, Some(false));
    reactor.handle_event(Event::MenuWindowOpened(1, second));
    window_server::set_window_ordered_in_override(first, None);
    while input_rx.try_recv().is_ok() {}

    reactor.handle_event(Event::WindowServerHidden(first));
    assert!(
        !std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| matches!(
            request,
            crate::actor::input::Request::SetFocusFollowsMouseEnabled(true)
        )),
        "the replacement menu must keep hover disabled"
    );
    reactor.handle_event(Event::WindowServerHidden(second));
    assert!(
        std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| matches!(
            request,
            crate::actor::input::Request::SetFocusFollowsMouseEnabled(true)
        )),
        "dismissing the replacement menu must restore hover"
    );
}

#[test]
fn menu_dismissal_matches_native_window_during_topology_change() {
    let picker = WindowServerId::new(12_340_003);
    for dismissal in [
        Event::WindowServerHidden(picker),
        Event::WindowClosed(picker),
    ] {
        let mut reactor = test_reactor();
        let (input_tx, mut input_rx) = actor::channel();
        reactor.communication_manager.input_tx = Some(input_tx);
        reactor.handle_event(Event::MenuWindowOpened(1, picker));
        reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
        assert!(reactor.refreshes_blocked());
        while input_rx.try_recv().is_ok() {}

        reactor.handle_loop_event(Event::WindowServerHidden(WindowServerId::new(12_340_004)));
        assert!(
            !std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| matches!(
                request,
                crate::actor::input::Request::SetFocusFollowsMouseEnabled(true)
            )),
            "an unrelated hidden window must leave hover suspended"
        );

        reactor.handle_loop_event(dismissal);
        assert!(
            std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| matches!(
                request,
                crate::actor::input::Request::SetFocusFollowsMouseEnabled(true)
            )),
            "the menu must release hover during native topology changes"
        );
    }
}

#[test]
fn same_app_focus_change_hides_mouse_and_window_server_confirmation_reasserts_it() {
    let (mut apps, mut reactor) = test_context();
    let (input_tx, mut input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);

    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let first = WindowId::new(1, 1);
    let second = WindowId::new(1, 2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, first));
    while input_rx.try_recv().is_ok() {}

    reactor.send_layout_event(LayoutEvent::WindowFocused(space, second));

    let request = input_rx.try_recv().expect("same-app focus change should hide mouse").1;
    assert!(matches!(request, crate::actor::input::Request::HideOnFocus));

    reactor.handle_event(Event::WindowServerFocusChanged(second, space));

    let request = input_rx
        .try_recv()
        .expect("WindowServer focus confirmation should reassert hidden mouse")
        .1;
    assert!(matches!(request, crate::actor::input::Request::EnforceHidden));
}

#[test]
fn it_retains_windows_without_server_ids_after_login_visibility_failure() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(space)]));

    let window = WindowInfo {
        has_native_tabs: false,
        is_standard: true,
        is_root: true,
        is_minimized: false,
        is_modal: None,
        is_resizable: true,
        min_size: None,
        max_size: None,
        title: "NoServerId".to_string(),
        frame: CGRect::new(CGPoint::new(50., 50.), CGSize::new(400., 400.)),
        sys_id: None,
        bundle_id: None,
        path: None,
        ax_role: None,
        ax_subrole: None,
    };

    reactor.handle_events(apps.make_app_with_opts(
        1,
        vec![window],
        Some(WindowId::new(1, 1)),
        true,
        false,
    ));
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_event(space_state_event(vec![full_screen], vec![None]));

    // Simulate a native fullscreen transition: space temporarily becomes a fullscreen
    // space id (reactor suppresses it to None), then returns to the original space.
    let fullscreen_space = SpaceId::new(0x400000000 + space.get());
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(
        fullscreen_space,
    )]));

    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(space)]));

    loop {
        let requests = apps.requests();
        if requests.is_empty() {
            break;
        }

        let mut other_requests = Vec::new();
        for request in requests {
            match request {
                Request::RefreshWindowInventory(_) => {
                    reactor.discover_test_windows(1, vec![], vec![]);
                }
                other => other_requests.push(other),
            }
        }

        if !other_requests.is_empty() {
            let events = apps.simulate_events_for_requests(other_requests);
            for event in events {
                reactor.handle_event(event);
            }
        }
    }
}

#[test]
fn changed_layout_retargets_window_already_at_new_position_during_animation() {
    let (mut apps, mut reactor) = test_context();
    reactor.config.settings.layout.scrolling.preserve_window_sizes = false;
    reactor.config.settings.layout.scrolling.column_width_ratio = 0.7;
    reactor.config.settings.layout.scrolling.animate = Some(true);
    reactor
        .layout_manager
        .layout_engine
        .set_layout_settings(&reactor.config.settings.layout);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    let right = WindowId::new(1, 2);
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(right));
    apps.simulate_until_quiet(&mut reactor);
    let (tx, rx) = super::animation::AnimationSender::channel();
    reactor.animation_tx = Some(tx);
    let mut manager = super::animation::AnimationManager::new();
    reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: 0.1 });
    for message in rx.commands.try_iter() {
        manager.handle_message(message);
    }
    manager.tick_at(Instant::now() + Duration::from_millis(20));
    apps.simulate_events();
    let outcome =
        reactor.dispatch_test_layout_command(LayoutCommand::ResizeWindowBy { amount: -0.2 });
    let engine = &reactor.layout_manager.layout_engine;
    let (workspace, layout) = engine.workspaces().active_layout_for_space(space).unwrap();
    let crate::layout_engine::LayoutSystemKind::Scrolling(system) =
        &engine.workspaces()[workspace].layout_system;
    let (presentation, frames) = system.presentation(layout).unwrap();
    let (_, frame, fixed) = frames.into_iter().find(|(wid, _, _)| *wid == right).unwrap();
    let expected = presentation.target_frame(frame, fixed, 1.0);
    let wsid = reactor.test_window_server_id(right);
    let txid = reactor.transaction_manager.get_last_sent_txid(wsid);
    reactor.handle_event(Event::WindowFrameChanged(
        right,
        expected,
        Some(txid),
        Requested(true),
        Some(MouseState::Up),
    ));
    assert!(reactor.state.windows.window(right).unwrap().frame_monotonic.same_as(expected));
    reactor.apply_event_outcome(outcome);
    for message in rx.commands.try_iter() {
        manager.handle_message(message);
    }
    let mut writes = apps.requests();
    manager.tick_at(Instant::now() + Duration::from_secs(2));
    writes.extend(apps.requests());
    let final_frame = writes
        .into_iter()
        .filter_map(|request| match request {
            Request::InteractiveFramesPending(queue) => {
                let mut target = None;
                queue.drain_with(|wid, frame, _, _, _, _, _| {
                    if wid == right {
                        target = Some(frame);
                    }
                });
                target
            }
            _ => None,
        })
        .last()
        .expect("retargeted column must publish its final frame");
    assert!(
        final_frame.same_as(expected),
        "stale animation left a gap: {final_frame:?}, expected {expected:?}"
    );
}

#[test]
fn animated_layout_handles_windows_without_server_ids() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
        vec![Some(space)],
    ));

    let mut window = make_window(1);
    window.sys_id = None;
    window.frame = CGRect::new(CGPoint::new(50., 50.), CGSize::new(400., 400.));

    reactor.handle_events(apps.make_app_with_opts(
        1,
        vec![window],
        Some(WindowId::new(1, 1)),
        true,
        false,
    ));
    apps.requests();

    let target = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    assert!(super::animation::AnimationManager::animate_layout(
        &mut reactor,
        space,
        &[(WindowId::new(1, 1), target)],
        true,
        None,
        true,
    ));

    let requests = apps.requests();
    assert!(
        requests.iter().any(|request| matches!(request, Request::SetWindowFrames(..))),
        "expected layout to still request a frame update without a server id: {requests:?}"
    );
}

#[test]
fn moving_a_window_right_chooses_the_display_beside_it() {
    let (_apps, mut reactor, source, right) = two_displays(Default::default());
    let above = SpaceId::new(3);
    reactor.handle_event(space_state_event(
        vec![
            shared_left(),
            shared_right(),
            CGRect::new(CGPoint::new(800., -900.), CGSize::new(1000., 900.)),
        ],
        vec![Some(source), Some(right), Some(above)],
    ));
    let moved = WindowId::new(1, 1);
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWindowToDisplay {
            selector: DisplaySelector::Direction(Direction::Right),
            window_id: None,
        },
    )));
    assert_eq!(reactor.assigned_space_for_window_id(moved), Some(right));
}

#[test]
fn display_index_selector_uses_physical_left_to_right_order() {
    let mut reactor = test_reactor();
    let right = CGRect::new(CGPoint::new(200000., 0.), CGSize::new(1000., 1000.));
    let left = CGRect::new(CGPoint::new(100000., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![right, left], vec![
        Some(SpaceId::new(1)),
        Some(SpaceId::new(2)),
    ]));

    let selected = reactor
        .screen_for_selector(&DisplaySelector::Index(0), None, false)
        .expect("expected display index 0 to resolve");

    assert_eq!(selected.frame, left);
}

#[test]
fn display_uuid_selector_accepts_mixed_case() {
    let mut reactor = test_reactor();
    let mut screens = make_screen_snapshots(vec![shared_left(), shared_right()], vec![
        Some(SpaceId::new(1)),
        Some(SpaceId::new(2)),
    ]);
    screens[1].display_uuid = "8AAE443C-A326-4EA4-A803-CF710B709E10".into();
    reactor.handle_event(space_state_event_from_screens(screens));
    let selector = DisplaySelector::Uuid("8aae443c-a326-4ea4-a803-cf710b709e10".into());
    assert_eq!(
        reactor
            .screen_for_selector(&selector, None, false)
            .and_then(|screen| screen.space),
        Some(SpaceId::new(2))
    );
}

#[test]
fn display_move_retries_the_same_hop_until_native_arrival() {
    let (mut apps, mut reactor, left, middle) = two_displays(Default::default());
    let right = SpaceId::new(3);
    let right_screen = CGRect::new(CGPoint::new(shared_right().max().x, 0.), shared_right().size);
    reactor.handle_event(space_state_event(
        vec![shared_left(), shared_right(), right_screen],
        vec![Some(left), Some(middle), Some(right)],
    ));
    let moved = WindowId::new(1, 1);
    let wsid = reactor.test_window_server_id(moved);
    reactor.reconcile_authoritative_active_window_snapshot(vec![(wsid, Some(left))], false, &[]);
    apps.requests();
    let mut move_window = |native: &[SpaceId], selector, expected: Option<CGRect>| {
        window_server::set_window_spaces_override(
            wsid,
            Some(native.iter().map(|space| space.get()).collect()),
        );
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWindowToDisplay { selector, window_id: None },
        )));
        window_server::set_window_spaces_override(wsid, None);
        let writes: Vec<_> = apps
            .requests()
            .into_iter()
            .filter_map(|request| match request {
                Request::SetWindowFrames(frames, ..) => Some(frames),
                _ => None,
            })
            .flatten()
            .filter_map(|(wid, frame)| (wid == moved).then_some(frame))
            .collect();
        if let Some(screen) = expected {
            assert!(
                !writes.is_empty() && writes.iter().all(|frame| screen.contains(frame.mid())),
                "expected placement on {screen:?}, got {writes:?}"
            );
        } else {
            assert!(writes.is_empty(), "unexpected placement: {writes:?}");
        }
    };
    let rightward = DisplaySelector::Direction(Direction::Right);
    move_window(&[left], rightward.clone(), Some(shared_right()));
    move_window(&[], rightward.clone(), Some(shared_right()));
    move_window(&[middle, left], rightward.clone(), Some(shared_right()));
    move_window(&[left, middle], rightward.clone(), Some(shared_right()));
    move_window(&[left], rightward.clone(), Some(shared_right()));
    move_window(&[left], DisplaySelector::Index(1), Some(shared_right()));
    move_window(
        &[SpaceId::new(99), middle],
        rightward.clone(),
        Some(right_screen),
    );
    move_window(&[], rightward.clone(), Some(right_screen));
    move_window(&[right], rightward.clone(), None);
    move_window(
        &[right],
        DisplaySelector::Direction(Direction::Left),
        Some(shared_right()),
    );
    move_window(&[right], rightward, Some(right_screen));
}

#[test]
fn display_move_retries_and_arrival_keep_a_resized_destination_tile() {
    for (explicit, arrived) in [(false, false), (true, false), (false, true)] {
        let (mut apps, mut reactor, left, right) = two_displays(Default::default());
        let window = WindowId::new(1, 1);
        let wsid = reactor.test_window_server_id(window);
        let move_right = || {
            Event::Command(Command::Reactor(ReactorCommand::MoveWindowToDisplay {
                selector: DisplaySelector::Direction(Direction::Right),
                window_id: Some(1),
            }))
        };
        window_server::set_window_spaces_override(wsid, Some(vec![left.get()]));
        reactor.handle_event(move_right());
        let frame =
            |reactor: &mut Reactor| laid_out_frame(reactor, right, shared_right(), window).unwrap();
        let before = frame(&mut reactor);
        window_server::set_cursor_location_override(Some(shared_right().mid()));
        reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: 0.2 });
        window_server::set_cursor_location_override(None);
        let resized = frame(&mut reactor);
        assert!(
            resized.size.width > before.size.width,
            "{before:?} -> {resized:?}"
        );
        apps.requests();
        if arrived {
            apps.windows.get_mut(&window).unwrap().frame = CGRect::new(resized.origin, before.size);
        }
        if explicit {
            reactor.handle_event(move_right());
        } else {
            reactor.handle_event(space_state_event_with(
                vec![shared_left(), shared_right()],
                vec![Some(left), Some(right)],
                |state| {
                    state.membership_complete = true;
                    state.active_window_spaces.insert(wsid, if arrived { right } else { left });
                },
            ));
        }
        window_server::set_window_spaces_override(wsid, None);
        if arrived {
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(apps.windows[&window].frame, resized);
            continue;
        }
        let writes: Vec<_> = apps
            .requests()
            .into_iter()
            .filter_map(|request| match request {
                Request::SetWindowFrames(frames, ..) => Some(frames),
                _ => None,
            })
            .flatten()
            .filter_map(|(wid, frame)| (wid == window).then_some(frame))
            .collect();
        assert!(
            !writes.is_empty() && writes.iter().all(|frame| *frame == resized),
            "explicit={explicit}, arrived={arrived}, expected {resized:?}, got {writes:?}"
        );
    }
}

#[test]
fn native_transfer_retries_leave_the_window_being_dragged_under_pointer_control() {
    use crate::actor::drag::MouseButton;

    let (mut apps, mut reactor, left, right) = two_displays(Default::default());
    let dragged = WindowId::new(1, 1);
    let other = WindowId::new(2, 1);
    make_active_app(&mut apps, &mut reactor, 2, make_windows(1), Some(other));
    let dragged_wsid = reactor.test_window_server_id(dragged);
    let other_wsid = reactor.test_window_server_id(other);
    let snapshot = |dragged_space| {
        space_state_event_with(
            vec![shared_left(), shared_right()],
            vec![Some(left), Some(right)],
            |state| {
                state.membership_complete = true;
                state
                    .active_window_spaces
                    .extend([(dragged_wsid, dragged_space), (other_wsid, left)]);
            },
        )
    };
    for window in [dragged, other] {
        let outcome = reactor.move_window_to_display(window, left, right);
        reactor.apply_event_outcome(outcome);
    }
    reactor.handle_event(Event::ModifierMouseDown {
        button: MouseButton::Left,
        point: shared_left().mid(),
        window: Some(dragged_wsid),
        action: crate::common::config::MouseAction::Move,
    });
    assert!(reactor.is_in_drag());
    apps.requests();
    reactor.handle_event(snapshot(left));
    let writes: Vec<_> = apps
        .requests()
        .into_iter()
        .filter_map(|request| match request {
            Request::SetWindowFrames(frames, ..) => Some(frames),
            _ => None,
        })
        .flatten()
        .map(|(wid, _)| wid)
        .collect();
    assert!(writes.contains(&other));
    assert!(!writes.contains(&dragged), "{writes:?}");
    reactor.handle_event(snapshot(right));
    assert!(reactor.state.windows.record(dragged).unwrap().pending_transfer().is_none());
}

#[test]
fn moving_tiled_window_to_display_writes_destination_tile_directly() {
    let (mut apps, mut reactor) = test_context();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., -800.), CGSize::new(1900., 800.));
    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(SpaceId::new(1)),
        Some(SpaceId::new(2)),
    ]));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));

    let moved = WindowId::new(1, 1);
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWindowToDisplay {
            selector: DisplaySelector::Index(1),
            window_id: Some(1),
        },
    )));

    let writes: Vec<CGRect> = apps
        .requests()
        .into_iter()
        .flat_map(|request| match request {
            Request::SetWindowFrames(frames, _, _, _, _) => frames
                .into_iter()
                .filter_map(|(wid, frame)| (wid == moved).then_some(frame))
                .collect(),
            _ => Vec::new(),
        })
        .collect();

    assert!(!writes.is_empty(), "the move must write a frame");
    let target = test_layout(&mut reactor, SpaceId::new(2), right)
        .into_iter()
        .find(|(wid, _)| *wid == moved)
        .unwrap()
        .1;
    assert!(
        writes.iter().all(|frame| frame.same_as(target)),
        "every transfer write must use the destination tile: {writes:?}"
    );
}

#[test]
fn authoritative_active_window_snapshot_reassigns_window_across_active_displays() {
    let (mut reactor, wid, wsid, space1, space2, _initial_frame, _screen2) =
        reactor_with_window_on_space1_two_displays();

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space1));

    reactor.reconcile_authoritative_active_window_snapshot(vec![(wsid, Some(space2))], false, &[]);

    assert_eq!(
        reactor.state.windows.window_server_space(wsid),
        Some(space2),
        "authoritative active-space membership should update the tracked native space"
    );
    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "authoritative active-space membership should reassign the window to the new display"
    );
}

#[test]
fn native_snapshot_omission_preserves_live_ax_window_layout() {
    let (mut apps, mut reactor) = test_context();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid: pid_t = 42;
    let moved = WindowId::new(pid, 1);
    let retained = WindowId::new(pid, 2);
    let moved_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 1);
    let retained_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 2);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, pid, make_windows(2));

    assert!(has_window_in_layout(&mut reactor, space, frame, moved));
    assert!(has_window_in_layout(&mut reactor, space, frame, retained));
    reactor.mark_test_window_visible_in_space(moved_wsid, space);
    reactor.mark_test_window_visible_in_space(retained_wsid, space);
    reactor.reconcile_authoritative_active_window_snapshot(
        vec![(retained_wsid, Some(space))],
        false,
        &[],
    );

    assert!(
        has_window_in_layout(&mut reactor, space, frame, moved),
        "native ordering absence alone must not remove a valid AX window from layout"
    );
    assert!(
        !reactor.state.windows.is_window_visible(moved_wsid),
        "authoritative snapshot reconcile should clear visible state for missing windows"
    );
    assert!(has_window_in_layout(&mut reactor, space, frame, retained));
}

#[test]
fn authoritative_active_window_snapshot_reassigns_missing_window_to_inactive_space() {
    let (mut apps, mut reactor) = test_context();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let active_space = SpaceId::new(1);
    let inactive_space = SpaceId::new(2);
    let pid: pid_t = 43;
    let moved = WindowId::new(pid, 1);
    let retained = WindowId::new(pid, 2);
    let moved_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 1);
    let retained_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 2);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(active_space)]));
    apps.make_app_and_settle(&mut reactor, pid, make_windows(2));

    reactor.mark_test_window_visible_in_space(moved_wsid, active_space);
    reactor.mark_test_window_visible_in_space(retained_wsid, active_space);
    crate::sys::window_server::set_window_spaces_override(
        moved_wsid,
        Some(vec![inactive_space.get()]),
    );

    reactor.reconcile_authoritative_active_window_snapshot(
        vec![(retained_wsid, Some(active_space))],
        false,
        &[],
    );

    crate::sys::window_server::set_window_spaces_override(moved_wsid, None);

    assert_eq!(
        reactor.assigned_space_for_window_id(moved),
        Some(inactive_space),
        "missing active-space windows should migrate to their actual inactive native space"
    );
    assert!(
        reactor.test_workspace_for_window(active_space, moved).is_none(),
        "window should no longer belong to the old active native space"
    );
    assert!(
        reactor.test_workspace_for_window(inactive_space, moved).is_some(),
        "window should now belong to the inactive native space that WindowServer reports"
    );
    assert!(
        !has_window_in_layout(&mut reactor, active_space, frame, moved),
        "window moved onto an inactive native space must be removed from the active layout"
    );
    assert!(has_window_in_layout(&mut reactor, active_space, frame, retained));
    assert_eq!(
        reactor.assigned_space_for_window_id(retained),
        Some(active_space),
        "other visible windows on the active space must remain untouched"
    );
}

#[test]
fn membership_change_is_not_ignored_by_command_space_only_short_circuit() {
    let (mut reactor, wid, wsid, space1, space2, _initial_frame, screen2) =
        reactor_with_window_on_space1_two_displays();
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));

    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![space2.get()]));
    crate::sys::window_server::set_space_window_list_for_space_override(space1.get(), Some(vec![]));
    crate::sys::window_server::set_space_window_list_for_space_override(
        space2.get(),
        Some(vec![wsid.as_u32()]),
    );

    reactor.handle_event(space_state_event_with(
        vec![screen1, screen2],
        vec![Some(space1), Some(space2)],
        |state| {
            state.active_window_spaces.insert(wsid, space2);
            state.membership_complete = true;
        },
    ));

    crate::sys::window_server::set_window_spaces_override(wsid, None);
    crate::sys::window_server::set_space_window_list_for_space_override(space1.get(), None);
    crate::sys::window_server::set_space_window_list_for_space_override(space2.get(), None);

    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "membership change should still be processed even when the forwarded screens snapshot is unchanged"
    );
    assert_eq!(reactor.state.windows.window_server_space(wsid), Some(space2));
}

#[test]
fn forwarded_space_state_does_not_clear_existing_fullscreen_tracks_when_snapshot_has_none() {
    let mut reactor = test_reactor();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let tracked_user_space = SpaceId::new(1);
    let current_space = SpaceId::new(2);
    let fullscreen_space = SpaceId::new(0x400000001);
    let window_id = WindowId::new(42, 1);

    let tracked_workspace = reactor.test_workspace(tracked_user_space, 0);
    assert!(reactor.assign_test_window_to_workspace(
        tracked_user_space,
        window_id,
        tracked_workspace
    ));
    let _ = reactor.state.windows.suspend_window_to_native_fullscreen(
        window_id,
        Some(WindowServerId::new(1)),
        Some(tracked_user_space),
        fullscreen_space,
        NativeFullscreenTransition::Suspended,
    );

    reactor.handle_event(space_state_event(vec![frame], vec![Some(current_space)]));

    assert!(
        reactor
            .state
            .windows
            .native_fullscreen_record_for_window(window_id)
            .is_some_and(|record| record.fullscreen_space == fullscreen_space),
        "empty forwarded fullscreen state must not clear existing fullscreen exit tracking"
    );
}

#[test]
fn non_active_workspace_windows_remain_hidden_even_if_frame_no_longer_matches_corner_geometry() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

    let wsid = reactor.test_window_server_id(wid);
    let workspaces = reactor.test_workspace_ids(space);
    let inactive_workspace = workspaces[0];
    let active_workspace = workspaces[1];

    assert!(reactor.set_test_active_workspace(space, active_workspace));
    assert!(reactor.assign_test_window_to_workspace(space, wid, inactive_workspace));

    if let Some(window) = reactor.state.windows.window_mut(wid) {
        window.frame_monotonic = CGRect::new(CGPoint::new(200.0, 200.0), CGSize::new(400.0, 400.0));
    }

    assert_eq!(
        reactor.hidden_assigned_space_for_window_id(wid),
        Some(space),
        "workspace-hidden status should follow Wm's workspace assignment, not stale corner geometry"
    );
    assert_eq!(
        reactor.geometry_space_for_window(
            &CGRect::new(CGPoint::new(200.0, 200.0), CGSize::new(400.0, 400.0)),
            Some(wsid),
        ),
        Some(space),
        "topology changes can leave hidden windows at stale coordinates; they must still resolve to their assigned space"
    );
}

#[test]
fn normal_macos_space_switch_does_not_arm_topology_relayout() {
    let mut reactor = test_reactor();

    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1280., 800.));
    let right = CGRect::new(CGPoint::new(1280., 0.), CGSize::new(1280., 800.));

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(SpaceId::new(11)),
        Some(SpaceId::new(22)),
    ]));
    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(SpaceId::new(111)),
        Some(SpaceId::new(222)),
    ]));
    assert_eq!(
        reactor.raw_spaces_for_current_screens(),
        vec![Some(SpaceId::new(111)), Some(SpaceId::new(222))],
        "Screen state should still advance to the newly active macOS spaces"
    );
    assert!(reactor.is_space_active(SpaceId::new(111)));
    assert!(reactor.is_space_active(SpaceId::new(222)));
}

#[test]
fn fullscreen_space_in_screen_params_does_not_trigger_topology_relayout() {
    let mut reactor = test_reactor();

    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1280., 800.));
    let user_space = SpaceId::new(11);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let display_uuid = "11111111-1111-1111-1111-111111111111".to_string();
    let screens_for = |space: SpaceId| -> Vec<ScreenInfo> {
        vec![ScreenInfo {
            is_builtin: false,
            backing_scale: 1.0,
            id: crate::sys::screen::ScreenId::new(0),
            frame,
            space: Some(space),
            display_uuid: display_uuid.clone(),
            name: None,
        }]
    };

    reactor.handle_event(space_state_event_from_screens(screens_for(user_space)));
    assert_eq!(
        reactor.layout_manager.layout_engine.last_space_for_display_uuid(&display_uuid),
        Some(user_space)
    );

    reactor.space_state.fullscreen_spaces.insert(fullscreen_space);
    reactor.handle_event(space_state_event_from_screens(
        screens_for(user_space)
            .into_iter()
            .map(|mut screen| {
                screen.space = None;
                screen
            })
            .collect(),
    ));
    assert_eq!(
        reactor.layout_manager.layout_engine.last_space_for_display_uuid(&display_uuid),
        Some(user_space),
        "fullscreen spaces should not replace display->user-space history"
    );

    reactor.handle_event(space_state_event_from_screens(screens_for(user_space)));
    assert_eq!(
        reactor.layout_manager.layout_engine.last_space_for_display_uuid(&display_uuid),
        Some(user_space)
    );
}

#[test]
fn fullscreen_transition_preserves_other_display_space() {
    let mut reactor = test_reactor();

    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let left_space_2 = SpaceId::new(12);
    let right_space_1 = SpaceId::new(21);
    let right_fullscreen = SpaceId::new(0x400000000 + right_space_1.get());

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space_2),
        Some(right_space_1),
    ]));
    reactor.space_state.fullscreen_spaces.insert(right_fullscreen);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space_2),
        None,
    ]));

    assert_eq!(
        reactor.raw_spaces_for_current_screens(),
        vec![Some(left_space_2), None],
        "fullscreen transitions on one display must not accept a transient user-space change on another display"
    );
}

#[test]
fn user_space_switch_is_allowed_while_other_display_already_fullscreen() {
    let mut reactor = test_reactor();

    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let left_space_2 = SpaceId::new(12);
    let left_space_1 = SpaceId::new(11);
    let right_space_1 = SpaceId::new(21);
    let right_fullscreen = SpaceId::new(0x400000000 + right_space_1.get());

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space_2),
        Some(right_space_1),
    ]));
    reactor.space_state.fullscreen_spaces.insert(right_fullscreen);
    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space_2),
        None,
    ]));

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space_1),
        None,
    ]));

    assert_eq!(
        reactor.raw_spaces_for_current_screens(),
        vec![Some(left_space_1), None],
        "Once another display is already fullscreen, user space switches on this display should still be accepted"
    );
}

#[test]
fn fullscreen_screen_params_preserves_window_layout() {
    // Regression test for #308: waking from sleep while a fullscreen video is
    // active should not wipe workspace assignments.
    let (mut apps, mut reactor) = test_context();

    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));

    // Set up a display with a user space and some windows.
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(user_space)]));
    make_active_app_with_count(&mut apps, &mut reactor, 1, 3, Some(WindowId::new(1, 1)));

    // Rearrange layout so we can detect if it gets reset.
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Up));
    apps.simulate_until_quiet(&mut reactor);
    let layout_before = test_layout(&mut reactor, user_space, full_screen);

    // Simulate sleep/wake while fullscreen: ScreenParametersChanged arrives
    // with the fullscreen space id.
    reactor.space_state.fullscreen_spaces.insert(fullscreen_space);
    reactor.handle_event(space_state_event_from_screens(vec![ScreenInfo {
        is_builtin: false,
        backing_scale: 1.0,
        id: crate::sys::screen::ScreenId::new(0),
        frame: full_screen,
        space: None,
        display_uuid: "test-display-0".to_string(),
        name: None,
    }]));
    apps.simulate_until_quiet(&mut reactor);

    // The fullscreen space must not become the active space for the screen.
    assert_eq!(
        reactor.space_state.screens[0].space, None,
        "fullscreen space should be nulled out, not stored as screen space"
    );

    // Return to user space (simulates exiting fullscreen).
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(user_space)]));
    apps.simulate_until_quiet(&mut reactor);

    let layout_after = test_layout(&mut reactor, user_space, full_screen);
    assert_eq!(
        layout_before, layout_after,
        "Window layout on user space must be preserved across fullscreen ScreenParametersChanged"
    );
}

fn fullscreen_startup_fixture(
    with_app_rule: bool,
    preserve_workspace: bool,
) -> (
    Reactor,
    WindowId,
    SpaceId,
    crate::model::virtual_workspace::VirtualWorkspaceId,
    crate::model::virtual_workspace::VirtualWorkspaceId,
) {
    let mut workspace_cfg = crate::common::config::VirtualWorkspaceSettings {
        default_workspace_count: 2,
        ..crate::common::config::VirtualWorkspaceSettings::default()
    };
    if with_app_rule {
        workspace_cfg.app_rules = vec![crate::common::config::AppWorkspaceRule {
            app_id: Some("com.testapp1".to_string()),
            workspace: Some(crate::common::config::WorkspaceSelector::Index(1)),
            manage: Some(true),
            ..Default::default()
        }];
    }

    let mut reactor = test_reactor_with_workspace_settings(&workspace_cfg);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let pid = 1;
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new(10_001);
    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());

    reactor.handle_event(fullscreen_startup_space_state(
        screen,
        "test-display-0".to_string(),
        user_space,
        fullscreen_space,
    ));
    reactor.add_test_app_with_info(pid, "com.testapp1", "TestApp1");

    let workspaces = reactor.test_workspace_ids(user_space);
    let default_workspace = workspaces[0];
    let secondary_workspace = workspaces[1];
    if preserve_workspace {
        assert!(reactor.assign_test_window_to_workspace(user_space, wid, secondary_workspace));
    }

    reactor.track_test_window_server_info(wsid, pid, screen);
    reactor.state.windows.set_window_server_space(wsid, Some(user_space));
    reactor.discover_test_windows(
        pid,
        vec![(
            wid,
            make_window_info(screen, Some(wsid), "Window", Some("com.testapp1")),
        )],
        vec![wid],
    );

    (reactor, wid, user_space, default_workspace, secondary_workspace)
}

fn rekey_window(reactor: &mut Reactor, old_wid: WindowId, new_wid: WindowId) {
    let old_info = reactor
        .state
        .windows
        .window(old_wid)
        .expect("old window should exist before rekey")
        .info
        .clone();
    reactor.discover_test_windows(
        old_wid.pid,
        vec![(new_wid, WindowInfo {
            sys_id: old_info.sys_id,
            ..old_info
        })],
        vec![new_wid],
    );
}

#[test]
fn fullscreen_startup_applies_app_rules_to_hidden_user_space_windows() {
    let (reactor, wid, user_space, _default_workspace, target_workspace) =
        fullscreen_startup_fixture(true, false);

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(user_space));
    assert_eq!(
        reactor.test_workspace_for_window(user_space, wid),
        Some(target_workspace),
        "fullscreen startup should still apply app rules to the hidden user-space window"
    );
}

#[test]
fn fullscreen_startup_discovery_preserves_existing_hidden_assignment_without_app_rules() {
    let (reactor, wid, user_space, default_workspace, secondary_workspace) =
        fullscreen_startup_fixture(false, true);

    assert_ne!(secondary_workspace, default_workspace);
    assert_eq!(
        reactor.test_workspace_for_window(user_space, wid),
        Some(secondary_workspace),
        "fullscreen startup discovery must preserve the existing hidden assignment instead of defaulting it"
    );
}

// Helper: check whether any window owned by `pid` appears in the layout tree for `space`.
fn has_window_in_layout(
    reactor: &mut Reactor,
    space: SpaceId,
    screen: CGRect,
    wid: WindowId,
) -> bool {
    let gaps = reactor.config.settings.layout.gaps.clone();
    reactor
        .layout_manager
        .layout_engine
        .calculate_layout(space, screen, &gaps, Default::default())
        .iter()
        .any(|(layout_wid, _)| *layout_wid == wid)
}

fn test_layout(reactor: &mut Reactor, space: SpaceId, screen: CGRect) -> Vec<(WindowId, CGRect)> {
    let gaps = reactor.config.settings.layout.gaps.clone();
    reactor
        .layout_manager
        .layout_engine
        .calculate_layout(space, screen, &gaps, Default::default())
}

fn make_active_app(
    apps: &mut Apps,
    reactor: &mut Reactor,
    pid: pid_t,
    windows: Vec<WindowInfo>,
    main_window: Option<WindowId>,
) {
    reactor.handle_events(apps.make_app_with_opts(pid, windows, main_window, true, true));
    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    apps.simulate_until_quiet(reactor);
}

fn make_active_app_with_count(
    apps: &mut Apps,
    reactor: &mut Reactor,
    pid: pid_t,
    window_count: usize,
    main_window: Option<WindowId>,
) {
    make_active_app(apps, reactor, pid, make_windows(window_count), main_window);
}

#[test]
fn discovery_minimize_transition_removes_window_from_layout() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

    assert!(has_window_in_layout(&mut reactor, space, screen, wid));

    reactor.discover_test_windows(
        1,
        vec![(wid, WindowInfo {
            is_minimized: true,
            ..make_window(1)
        })],
        vec![],
    );

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, wid),
        "minimized window must be removed from layout when discovery reports it minimized"
    );
    assert!(
        reactor.state.windows.window(wid).is_some_and(|window| window.info.is_minimized),
        "reactor state must keep the window marked minimized"
    );
}

#[test]
fn discovery_restore_transition_readds_window_to_layout() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    let mut windows = make_windows(1);
    windows[0].is_minimized = true;

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, windows);

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, wid),
        "startup-minimized window must not be inserted into layout"
    );

    reactor.discover_test_windows(1, vec![(wid, make_window(1))], vec![wid]);

    assert!(
        has_window_in_layout(&mut reactor, space, screen, wid),
        "restored window must return to layout when discovery reports it visible again"
    );
    assert!(
        reactor
            .state
            .windows
            .window(wid)
            .is_some_and(|window| !window.info.is_minimized),
        "reactor state must clear the minimized flag after restore"
    );
}

#[test]
fn discovery_manageability_loss_removes_window_from_layout() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

    assert!(has_window_in_layout(&mut reactor, space, screen, wid));

    reactor.discover_test_windows(
        1,
        vec![(wid, WindowInfo {
            is_root: false,
            ..make_window(1)
        })],
        vec![wid],
    );

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, wid),
        "window must be removed from layout when discovery marks it unmanageable"
    );
    assert!(
        reactor.state.windows.window(wid).is_some_and(|window| !window.is_manageable),
        "reactor state must keep the window marked unmanageable"
    );
}

#[test]
fn unfullscreen_restores_window_tracking() {
    let (mut apps, mut reactor) = test_context();

    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));

    // Set up a display with a user space and some windows.
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(user_space)]));
    make_active_app_with_count(&mut apps, &mut reactor, 1, 1, Some(WindowId::new(1, 1)));

    // Record the window as fullscreened.
    let window_id = WindowId::new(1, 1);
    let _ = reactor.state.windows.suspend_window_to_native_fullscreen(
        window_id,
        Some(WindowServerId::new(1)),
        Some(user_space),
        fullscreen_space,
        NativeFullscreenTransition::Suspended,
    );

    // Transition to fullscreen space.
    reactor.handle_event(space_state_event_with(vec![full_screen], vec![None], |state| {
        state.fullscreen_spaces.insert(fullscreen_space);
    }));
    apps.simulate_until_quiet(&mut reactor);
    assert!(reactor.state.windows.native_fullscreen_record_for_window(window_id).is_some());

    // Positive destruction, corroborated by an accepted snapshot. Bare omission
    // of an inactive fullscreen Space does not carry this authority.
    reactor.handle_event(space_state_event_with(
        vec![full_screen],
        vec![Some(user_space)],
        |state| {
            state.destroyed_spaces.insert(fullscreen_space);
        },
    ));

    // The reactor should trigger a window inventory request.
    let mut saw_get_visible_windows = false;
    for request in apps.requests() {
        if matches!(request, Request::RefreshWindowInventory(_)) {
            saw_get_visible_windows = true;
        }
    }
    assert!(
        saw_get_visible_windows,
        "Should send window inventory to app on unfullscreen"
    );

    // The fullscreen track should be removed.
    assert!(
        reactor.state.windows.native_fullscreen_record_for_window(window_id).is_none(),
        "Fullscreen track should be removed from space manager"
    );
}

#[test]
fn fullscreen_exit_space_restore_does_not_revive_stale_pre_rekey_window() {
    let (mut reactor, old_wid, wsid, user_space, _other_space, full_screen) =
        reactor_with_window_on_space1();
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let new_wid = WindowId::new(old_wid.pid, 99);

    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);
    reactor.handle_event(space_state_event(vec![full_screen], vec![None]));
    reactor.state.windows.set_window_server_space(wsid, Some(fullscreen_space));
    rekey_window(&mut reactor, old_wid, new_wid);
    assert!(
        reactor.state.windows.window(old_wid).is_none(),
        "rekey should retire the old AX id before the fullscreen exit snapshot arrives"
    );

    assert!(reactor.state.windows.native_fullscreen_record_for_window(new_wid).is_some());
    reactor.handle_event(space_state_event_with(
        vec![full_screen],
        vec![Some(user_space)],
        |snapshot| {
            snapshot.active_window_spaces.insert(wsid, user_space);
            snapshot.membership_complete = true;
        },
    ));
    assert!(has_window_in_layout(
        &mut reactor,
        user_space,
        full_screen,
        new_wid
    ));
    assert!(reactor.state.windows.native_fullscreen_record_for_window(new_wid).is_none());

    assert!(
        !has_window_in_layout(&mut reactor, user_space, full_screen, old_wid),
        "fullscreen exit must not recreate a stale layout-only ghost for the old AX window id"
    );
}

#[test]
fn unchanged_snapshot_preserves_manual_workspaces_and_does_not_write_frames() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let windows = [WindowId::new(1, 1), WindowId::new(1, 2)];
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(2),
    });
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    let assignments = windows.map(|wid| reactor.test_workspace_for_window(space, wid));
    assert_ne!(assignments[0], assignments[1]);
    assert_eq!(reactor.test_active_workspace_windows(space), vec![windows[1]]);
    let before = reactor.query_layout_state(Some(space.get()), None).unwrap().container_tree;
    assert!(apps.requests().is_empty());
    for _ in 0..2 {
        reactor.handle_loop_event(space_state_event(vec![screen], vec![Some(space)]));
        assert_eq!(
            windows.map(|wid| reactor.test_workspace_for_window(space, wid)),
            assignments
        );
        assert_eq!(reactor.test_active_workspace_windows(space), vec![windows[1]]);
        assert_eq!(
            reactor.query_layout_state(Some(space.get()), None).unwrap().container_tree,
            before
        );
        assert!(
            apps.requests().is_empty(),
            "unchanged snapshots must not rewrite frames or refresh inventory"
        );
    }
}

#[test]
fn recovery_waits_for_fresh_snapshot_and_flushes_inventory_once() {
    for resume in [Event::SystemWoke, Event::SessionDidBecomeActive] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let wid = WindowId::new(1, 1);

        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

        let workspaces = reactor.test_workspace_ids(space);
        let secondary_workspace = workspaces[1];

        assert!(reactor.assign_test_window_to_workspace(space, wid, secondary_workspace));
        assert!(reactor.set_test_active_workspace(space, secondary_workspace));

        assert!(apps.requests().is_empty());

        reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
        reactor.discover_test_windows(1, vec![], vec![]);
        reactor.handle_event(Event::ApplicationGloballyActivated(1));

        let requests = apps.requests();
        assert!(
            requests
                .iter()
                .all(|request| !matches!(request, Request::RefreshWindowInventory(_))),
            "unstable-topology discovery should defer visible-window enumeration: {requests:?}"
        );
        assert!(
            requests.iter().any(
                |request| matches!(request, Request::ApplicationGloballyActivated(pid) if *pid == 1)
            ),
            "Carbon activation should still be reconciled by the app thread: {requests:?}"
        );
        assert_eq!(
            reactor.test_workspace_for_window(space, wid),
            Some(secondary_workspace),
            "ignored lock-session discovery must not reassign the window back to the default workspace"
        );

        reactor.handle_event(resume);
        assert!(
            apps.requests().is_empty(),
            "recovery should stay quarantined until the spaces actor publishes a fresh recovery snapshot"
        );
        let stale_snapshot = space_state_event_with(vec![screen], vec![Some(space)], |state| {
            state.revision = reactor.space_state.revision - 1
        });
        reactor.handle_event(stale_snapshot);
        assert!(
            apps.requests().is_empty(),
            "an older queued WM snapshot must not release the recovery quarantine"
        );

        let fresh_snapshot = space_state_event_with(vec![screen], vec![Some(space)], |state| {
            state.membership_complete = false
        });
        reactor.handle_event(fresh_snapshot);

        let requests = apps.requests();
        assert_eq!(
            requests
                .into_iter()
                .filter(|request| matches!(request, Request::RefreshWindowInventory(_)))
                .count(),
            1,
            "the first fresh recovery snapshot should flush exactly one deferred visibility refresh"
        );
    }
}

#[test]
fn post_wake_snapshot_replaces_an_inventory_that_never_replied() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid = 91;
    let (app_tx, mut app_rx) = actor::channel();

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.app_manager.apps.insert(pid, AppState {
        info: AppInfo {
            bundle_id: Some("com.test.wake-inventory".into()),
            localized_name: Some("Wake Inventory".into()),
        },
        handle: AppThreadHandle::new_for_test(app_tx),
    });

    reactor.request_window_inventory(pid);
    let (_, Request::RefreshWindowInventory(stale_token)) =
        app_rx.try_recv().expect("the initial inventory should be requested")
    else {
        panic!("expected a window inventory request");
    };

    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::SystemWoke);
    let fresh_snapshot = space_state_event_with(vec![screen], vec![Some(space)], |state| {
        state.membership_complete = false;
        state.should_force_refresh_layout = true;
    });
    reactor.handle_event(fresh_snapshot);

    let (_, Request::RefreshWindowInventory(fresh_token)) = app_rx
        .try_recv()
        .expect("wake recovery must replace an inventory that never replied")
    else {
        panic!("expected a replacement window inventory request");
    };
    assert_ne!(fresh_token.request_id, stale_token.request_id);

    let stale_window = WindowId::new(pid, 1);
    reactor.handle_event(Event::WindowsDiscovered {
        pid,
        token: stale_token,
        successful: true,
        new: vec![(
            stale_window,
            make_window_info(screen, None, "Stale Window", None),
        )],
        known_visible: vec![stale_window],
    });
    assert!(
        !reactor.state.windows.contains_window(stale_window),
        "a late reply from the abandoned request must not mutate recovery state",
    );
    assert_eq!(
        reactor.window_inventory_manager.in_flight.get(&pid),
        Some(&fresh_token),
        "a late stale reply must not clear the replacement request",
    );
    assert!(
        app_rx.try_recv().is_err(),
        "discarding the abandoned reply must not enqueue a third inventory",
    );
}

#[test]
fn ordinary_snapshot_does_not_abandon_current_inventory() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid = 92;
    let (app_tx, mut app_rx) = actor::channel();

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.app_manager.apps.insert(pid, AppState {
        info: AppInfo {
            bundle_id: Some("com.test.ordinary-inventory".into()),
            localized_name: Some("Ordinary Inventory".into()),
        },
        handle: AppThreadHandle::new_for_test(app_tx),
    });

    reactor.request_window_inventory(pid);
    let (_, Request::RefreshWindowInventory(token)) =
        app_rx.try_recv().expect("the initial inventory should be requested")
    else {
        panic!("expected a window inventory request");
    };

    let snapshot = space_state_event_with(vec![screen], vec![Some(space)], |state| {
        // Spaces marks every coherent snapshot as a display-churn acknowledgement,
        // even when no churn is active.
        state.authoritative = true
    });
    reactor.handle_event(snapshot);

    assert_eq!(
        reactor.window_inventory_manager.in_flight.get(&pid),
        Some(&token)
    );
    assert!(
        app_rx.try_recv().is_err(),
        "an ordinary snapshot must not replace an unrelated current inventory",
    );
}

#[test]
fn partial_post_wake_snapshot_preserves_manual_workspace_assignment() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let kept = WindowId::new(1, 1);
    let omitted = WindowId::new(1, 2);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));

    let secondary_workspace = reactor.test_workspace(space, 1);
    assert!(reactor.assign_test_window_to_workspace(space, omitted, secondary_workspace));

    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::SystemWoke);

    let mut fresh_state =
        forwarded_space_state(make_screen_snapshots(vec![screen], vec![Some(space)]));
    fresh_state.membership_complete = false;
    fresh_state
        .active_window_spaces
        .insert(WindowServerId::new(kept.idx.get()), space);
    reactor.handle_event(Event::SpaceStateChanged(fresh_state));

    assert_eq!(
        reactor.test_workspace_for_window(space, omitted),
        Some(secondary_workspace),
        "a partial recovery snapshot must not erase a manual workspace assignment"
    );

    reactor.discover_test_windows(1, vec![], vec![kept, omitted]);

    assert_eq!(
        reactor.test_workspace_for_window(space, omitted),
        Some(secondary_workspace),
        "post-wake discovery without an app rule must retain the manual workspace"
    );
}

#[test]
fn dock_disconnect_between_two_sleeps_preserves_workspace_assignments() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(3);
    let external = CGRect::new(CGPoint::new(0., 0.), CGSize::new(3008., 1692.));
    let internal = CGRect::new(CGPoint::new(3008., 32.), CGSize::new(1728., 1085.));
    let undocked = CGRect::new(CGPoint::new(0., 38.), CGSize::new(2056., 1291.));
    let space = SpaceId::new(1);
    let windows = make_windows(3);
    let ids: Vec<_> = (1..=3).map(|idx| WindowId::new(1, idx)).collect();
    let rediscovered = ids.iter().copied().zip(windows.iter().cloned()).collect::<Vec<_>>();
    reactor.handle_event(space_state_event(vec![external, internal], vec![
        Some(space),
        Some(SpaceId::new(6)),
    ]));
    apps.make_app_and_settle(&mut reactor, 1, windows);
    let workspaces = reactor.test_workspace_ids(space);
    for (&wid, &workspace) in ids.iter().zip(&workspaces) {
        assert!(reactor.assign_test_window_to_workspace(space, wid, workspace));
    }
    assert!(reactor.set_test_active_workspace(space, workspaces[1]));
    apps.requests();

    // The capture wakes briefly after undocking, then sleeps again before unlock.
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::SystemWoke);
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    let mut screens = make_screen_snapshots(vec![undocked], vec![Some(space)]);
    screens[0].display_uuid = "internal-display".into();
    let mut recovered = forwarded_space_state(screens);
    recovered.display_set_changed = true;
    recovered.should_force_refresh_layout = true;
    recovered.membership_complete = false;
    recovered.authoritative = true;
    recovered.resized_spaces.push((space, undocked.size));
    for &wid in &ids {
        recovered.active_window_spaces.insert(reactor.test_window_server_id(wid), space);
    }
    recovered.revision = reactor.space_state.revision - 1;
    reactor.handle_event(Event::SpaceStateChanged(recovered.clone()));
    assert!(
        reactor.refreshes_blocked(),
        "wake must not release the locked-session gate"
    );
    for &wid in &ids {
        reactor.handle_event(Event::WindowInvalidated(
            wid,
            super::WindowInvalidationSource::InvalidUiElement,
        ));
    }
    reactor.discover_test_windows(1, vec![], vec![]);
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::SystemWoke);
    recovered.revision = reactor.space_state.revision - 1;
    reactor.handle_event(Event::SpaceStateChanged(recovered.clone()));
    assert!(reactor.refreshes_blocked());
    reactor.handle_event(Event::SessionDidBecomeActive);
    recovered.display_set_changed = false;
    recovered.resized_spaces.clear();
    recovered.revision = next_test_topology_revision();
    reactor.handle_event(Event::SpaceStateChanged(recovered.clone()));
    assert!(
        reactor.refreshes_blocked(),
        "an inconclusive membership sample keeps the old ownership and revokes writes"
    );
    // The spaces actor keeps resampling until membership is conclusive.
    recovered.membership_complete = true;
    recovered.revision = next_test_topology_revision();
    reactor.handle_event(Event::SpaceStateChanged(recovered));
    assert!(!reactor.refreshes_blocked());
    reactor.discover_test_windows(1, rediscovered, ids.clone());

    for (&wid, &workspace) in ids.iter().zip(&workspaces) {
        assert_eq!(reactor.test_workspace_for_window(space, wid), Some(workspace));
        assert_eq!(reactor.test_workspace_windows(space, workspace), vec![wid]);
    }
    assert_eq!(reactor.test_active_workspace_windows(space), vec![ids[1]]);
}

#[test]
fn ax_invalidation_before_lifecycle_signal_preserves_workspace_assignment() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let secondary_workspace = reactor.test_workspace(space, 1);
    assert!(reactor.assign_test_window_to_workspace(space, wid, secondary_workspace));

    // The issue #456 recordings show this event arriving before loginwindow or
    // any power/session notification, so no lifecycle quarantine is active yet.
    reactor.handle_event(Event::WindowInvalidated(
        wid,
        super::WindowInvalidationSource::InvalidUiElement,
    ));

    assert!(reactor.state.windows.contains_window(wid));
    assert_eq!(
        reactor.test_workspace_for_window(space, wid),
        Some(secondary_workspace),
        "AX invalidation alone must not erase the logical workspace assignment"
    );

    let info = reactor.state.windows.window(wid).unwrap().info.clone();
    reactor.discover_test_windows(1, vec![(wid, info)], vec![wid]);

    assert_eq!(
        reactor.test_workspace_for_window(space, wid),
        Some(secondary_workspace),
        "rediscovering the same WindowServer identity must update it in place"
    );
}

#[test]
fn ax_destroyed_window_stops_consuming_space_until_positive_ax_return() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    let window = WindowId::new(1, 2);
    let wsid = reactor.test_window_server_id(window);
    let original = test_layout(&mut reactor, space, screen);
    let owner = reactor.state.windows.workspace_for_window(window);
    let windows = (1..=3)
        .map(|idx| {
            let wid = WindowId::new(1, idx);
            (wid, reactor.state.windows.window(wid).unwrap().info.clone())
        })
        .collect();

    reactor.handle_event(Event::WindowInvalidated(
        window,
        super::WindowInvalidationSource::AxDestroyedNotification,
    ));
    assert!(!has_window_in_layout(&mut reactor, space, screen, window));
    assert_eq!(reactor.state.windows.workspace_for_window(window), owner);

    apps.requests();
    // Neither selecting the owning workspace nor a cached native admission may
    // turn an invalid AX identity back into a participating window.
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    assert!(reactor.state.windows.is_temporarily_unavailable(window));
    assert!(!has_window_in_layout(&mut reactor, space, screen, window));
    assert!(
        apps.requests().iter().all(|request| match request {
            Request::SetWindowFrames(frames, ..) => frames.iter().all(|(wid, _)| *wid != window),
            _ => true,
        }),
        "workspace switches must not write frames to an invalid AX identity"
    );
    window_server_appeared(&mut reactor, wsid, space, SpaceEventKind::User);
    assert!(!has_window_in_layout(&mut reactor, space, screen, window));

    // Capso's AX inventory is empty before WindowHidden arrives: cached native
    // visibility must not re-admit the invalidated AX identity during discovery.
    let outcome = window_discovery::emit_layout_events(
        &mut reactor.state,
        &mut reactor.layout_manager,
        window_discovery::EmitLayoutPayload {
            pid: window.pid,
            known_visible: &[],
            app_info: &None,
            window_spaces: [(window, (Some(space), Some(space)))].into_iter().collect(),
            active_spaces: vec![space],
            focused_window: None,
        },
    );
    reactor.apply_event_outcome(outcome);
    assert!(!has_window_in_layout(&mut reactor, space, screen, window));
    reactor.handle_event(Event::WindowServerHidden(wsid));
    reactor.handle_event(Event::WindowServerUnhidden(wsid));
    assert!(!has_window_in_layout(&mut reactor, space, screen, window));

    // AX replacement is still allowed to restore the retained middle slot.
    reactor.discover_test_windows(window.pid, windows, vec![]);
    assert_eq!(test_layout(&mut reactor, space, screen), original);
    // Yab omits its closed settings window from AXWindows while WindowServer
    // still reports a suitable, ordered-out native window. No WindowClosed follows.
    reactor.handle_event(Event::WindowServerHidden(wsid));
    reactor.handle_event(Event::WindowInvalidated(
        window,
        super::WindowInvalidationSource::StaleAxElement,
    ));
    let retired = reactor.state.windows.reconcile_app_inventory(
        window.pid,
        &[WindowId::new(1, 1), WindowId::new(1, 3)],
        &HashSet::default(),
        |_, info| crate::model::window_store::InventoryWindowObservation {
            info,
            suitable: Some(true),
            ordered_in: Some(false),
        },
    );
    for retired in retired {
        let outcome = window_workflow::apply_window_retirement(
            &reactor.transaction_manager,
            &mut reactor.drag_manager,
            retired,
        );
        reactor.apply_event_outcome(outcome);
    }
    assert!(reactor.state.windows.record(window).is_none());
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    assert_eq!(test_layout(&mut reactor, space, screen).len(), 2);
}

#[test]
fn window_server_destroy_after_ax_invalidation_removes_logical_window() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let workspace = reactor.test_workspace(space, 1);
    assert!(reactor.assign_test_window_to_workspace(space, wid, workspace));
    let wsid = reactor.test_window_server_id(wid);

    reactor.handle_event(Event::WindowInvalidated(
        wid,
        super::WindowInvalidationSource::InvalidUiElement,
    ));
    assert!(reactor.state.windows.contains_window(wid));

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.handle_event(Event::WindowServerDestroyed(wsid, space, SpaceEventKind::User));
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(!reactor.state.windows.contains_window(wid));
    assert_eq!(reactor.test_workspace_for_window(space, wid), None);
}

#[test]
fn closing_ax_invalidated_scrolling_window_reveals_previous_column() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    let previous = WindowId::new(2, 1);
    let closing = WindowId::new(3, 1);
    let layout = &mut reactor.config.settings.layout;
    layout.gaps = Default::default();
    layout.scrolling.column_width_ratio = 1.0;
    layout.scrolling.max_column_width_ratio = 1.0;
    layout.scrolling.preserve_window_sizes = false;
    reactor.layout_manager.layout_engine.set_layout_settings(layout);
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    for pid in 1..=3 {
        let window = WindowId::new(pid, 1);
        make_active_app(&mut apps, &mut reactor, pid, make_windows(1), Some(window));
        reactor.send_layout_event(LayoutEvent::WindowFocused(space, window));
        reactor.update_layout_or_warn(false, false, Some(space));
        apps.simulate_until_quiet(&mut reactor);
    }
    let visible_frame = apps.windows[&closing].frame;
    assert!(screen.contains(visible_frame.mid()));
    assert!(apps.windows[&previous].frame.mid().x < screen.origin.x);

    let (sender, receiver) = super::animation::AnimationSender::channel();
    reactor.animation_tx = Some(sender);
    reactor.update_layout_or_warn(false, false, Some(space));
    let wsid = reactor.test_window_server_id(closing);
    let mut presenter = super::animation::AnimationManager::new();
    for event in [
        Event::WindowInvalidated(closing, super::WindowInvalidationSource::InvalidUiElement),
        Event::WindowClosed(wsid),
    ] {
        reactor.handle_event(event);
        for message in receiver.commands.try_iter() {
            presenter.handle_message(message);
        }
        presenter.tick_at(Instant::now() + Duration::from_secs(2));
        apps.simulate_events();
        assert_eq!(apps.windows[&previous].frame, visible_frame);
    }
    assert!(reactor.state.windows.record(closing).is_none());
    assert_eq!(
        reactor.layout_manager.layout_engine.selected_window(space),
        Some(previous)
    );
}

#[test]
fn window_closed_removes_logical_window_without_inventory_refresh() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);

    reactor.handle_event(Event::WindowClosed(wsid));

    assert!(reactor.state.windows.record(wid).is_none());
    assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn app_termination_after_ax_invalidation_removes_logical_windows() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid = 1;
    let wid = WindowId::new(pid, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, pid, make_windows(1));
    let workspace = reactor.test_workspace(space, 1);
    assert!(reactor.assign_test_window_to_workspace(space, wid, workspace));

    reactor.handle_event(Event::WindowInvalidated(
        wid,
        super::WindowInvalidationSource::AxDestroyedNotification,
    ));
    assert!(reactor.state.windows.contains_window(wid));

    reactor.handle_event(Event::ApplicationThreadTerminated(pid));

    assert!(!reactor.state.windows.contains_window(wid));
    assert_eq!(reactor.test_workspace_for_window(space, wid), None);
}

#[test]
fn current_ax_destruction_after_quarantine_release_removes_window() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    assert!(!reactor.refreshes_blocked());
    assert!(has_window_in_layout(&mut reactor, space, screen, wid));
    let wsid = reactor.test_window_server_id(wid);

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.handle_event(Event::WindowDestroyed(wid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.state.windows.record(wid).is_none());
    assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn ax_destruction_removes_window_on_known_inactive_space_outside_churn() {
    let (mut reactor, wid, wsid, active_space, inactive_space, _frame) =
        reactor_with_window_on_space1();
    let inactive_workspace = reactor.test_workspace(inactive_space, 0);
    assert!(reactor.assign_test_window_to_workspace(inactive_space, wid, inactive_workspace));
    reactor.state.windows.set_window_server_space(wsid, Some(inactive_space));
    reactor.state.windows.mark_window_hidden(wsid);
    assert!(
        reactor
            .authoritative_space_for_window_id(wid)
            .is_some_and(|space| !reactor.is_space_active(space))
    );

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.handle_event(Event::WindowDestroyed(wid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.state.windows.record(wid).is_none());
    assert_eq!(reactor.test_workspace_for_window(inactive_space, wid), None);
    assert_eq!(reactor.test_workspace_for_window(active_space, wid), None);
}

#[test]
fn ax_destruction_removes_already_minimized_window_outside_churn() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    reactor.handle_event(Event::WindowMinimized(wid));
    assert!(reactor.state.windows.window(wid).unwrap().info.is_minimized);

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.handle_event(Event::WindowDestroyed(wid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.state.windows.record(wid).is_none());
    assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn repeated_ordered_out_ax_replacement_does_not_accumulate_layout_ghosts() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid = 1;
    let middle = WindowId::new(pid, 2);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, pid, make_windows(3));
    let middle_info = reactor.state.windows.window(middle).unwrap().info.clone();
    let wsid = reactor.test_window_server_id(middle);
    assert_eq!(test_layout(&mut reactor, space, screen).len(), 3);

    for _ in 0..2 {
        crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
        reactor.handle_event(Event::WindowDestroyed(middle));
        crate::sys::window_server::set_window_ordered_in_override(wsid, None);

        assert!(reactor.state.windows.record(middle).is_none());
        assert_eq!(
            test_layout(&mut reactor, space, screen).len(),
            2,
            "ordered-out AX destruction must remove its slot completely",
        );

        reactor.track_test_window_server_info(wsid, pid, middle_info.frame);
        reactor.mark_test_window_visible_in_space(wsid, space);
        reactor.discover_test_windows(pid, vec![(middle, middle_info.clone())], vec![
            WindowId::new(pid, 1),
            middle,
            WindowId::new(pid, 3),
        ]);
        assert_eq!(
            test_layout(&mut reactor, space, screen).len(),
            3,
            "rediscovery must restore exactly one slot",
        );
    }
}

#[test]
fn ax_destruction_removes_ordered_in_window_outside_churn() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    assert!(!reactor.refreshes_blocked());
    assert!(has_window_in_layout(&mut reactor, space, screen, wid));

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(true));
    reactor.handle_event(Event::WindowDestroyed(wid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.state.windows.record(wid).is_none());
    assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
    assert!(
        apps.requests()
            .iter()
            .all(|request| !matches!(request, Request::RefreshWindowInventory(_))),
        "AX destruction outside churn should not trigger replacement-element polling",
    );
}

#[test]
fn stale_cleanup_preserves_returned_server_identity_before_ax_rekey() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let old_wid = WindowId::new(1, 1);
    let new_wid = WindowId::new(1, 99);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let workspace = reactor.test_workspace_ids(space)[1];
    assert!(reactor.assign_test_window_to_workspace(space, old_wid, workspace));
    assert!(reactor.set_test_active_workspace(space, workspace));
    let wsid = reactor.test_window_server_id(old_wid);

    // Even an explicit negative native observation must not retire an identity
    // returned by this inventory under a replacement AX id.
    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    rekey_window(&mut reactor, old_wid, new_wid);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.state.windows.window(old_wid).is_none());
    assert!(reactor.state.windows.window(new_wid).is_some());
    assert_eq!(reactor.state.windows.tracked_window_id(wsid), Some(new_wid));
    assert_eq!(
        reactor.test_workspace_for_window(space, new_wid),
        Some(workspace)
    );
}

#[test]
fn empty_inventory_retires_last_ordered_out_window_without_cached_visibility() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    reactor.state.windows.mark_window_hidden(wsid);
    assert!(!reactor.state.windows.is_window_visible(wsid));

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.discover_test_windows(wid.pid, vec![], vec![]);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.state.windows.record(wid).is_none());
    assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn empty_inventory_keeps_window_parked_on_inactive_workspace() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    let workspaces = reactor.test_workspace_ids(space);
    let secondary = workspaces[1];
    assert!(reactor.assign_test_window_to_workspace(space, wid, secondary));

    // A parked window is hidden and can be reported ordered out. During
    // lock/unlock the app inventory can transiently come back empty. An empty
    // inventory must not retire it.
    reactor.state.windows.mark_window_hidden(wsid);
    assert!(!reactor.state.windows.is_window_visible(wsid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.discover_test_windows(wid.pid, vec![], vec![]);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert_eq!(
        reactor.test_workspace_for_window(space, wid),
        Some(secondary),
        "an empty app inventory must not retire a window on a non-active workspace"
    );
    assert!(
        reactor.test_workspace_windows(space, secondary).contains(&wid),
        "the window must stay in its workspace layout"
    );

    reactor.handle_event(Event::WindowInvalidated(
        wid,
        super::WindowInvalidationSource::InvalidUiElement,
    ));
    assert!(reactor.state.windows.is_temporarily_unavailable(wid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.discover_test_windows(wid.pid, vec![], vec![]);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert_eq!(
        reactor.test_workspace_for_window(space, wid),
        Some(secondary),
        "AX invalidation must not make an empty inventory retire the parked window"
    );
    assert!(reactor.test_workspace_windows(space, secondary).contains(&wid));
}

#[test]
fn raising_a_visible_window_skips_redundant_inventories() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let wid = WindowId::new(7, 1);
    apps.make_app_and_settle_on_screen(
        &mut reactor,
        screen,
        SpaceId::new(1),
        wid.pid,
        make_windows(1),
    );
    let wsid = reactor.test_window_server_id(wid);
    let refresh_count = |apps: &mut Apps| {
        apps.requests()
            .iter()
            .filter(|r| matches!(r, Request::RefreshWindowInventory(_)))
            .count()
    };
    assert!(reactor.state.windows.is_visible_admitted(wid));
    reactor.handle_event(Event::WindowServerUnhidden(wsid));
    assert_eq!(refresh_count(&mut apps), 0);

    reactor.handle_event(Event::WindowServerHidden(wsid));
    assert_eq!(refresh_count(&mut apps), 1);
    reactor.handle_event(Event::WindowServerUnhidden(wsid));
    reactor.discover_test_windows(wid.pid, vec![], vec![wid]);
    assert_eq!(
        refresh_count(&mut apps),
        1,
        "the real return needs a fresh inventory"
    );
    for _ in 0..2 {
        reactor.handle_event(Event::WindowServerUnhidden(wsid));
    }
    reactor.discover_test_windows(wid.pid, vec![], vec![wid]);
    assert_eq!(
        refresh_count(&mut apps),
        0,
        "repeated raises during a scan need no follow-up"
    );

    reactor.state.windows.invalidate_ax_identity(wid);
    reactor.handle_event(Event::WindowServerUnhidden(wsid));
    assert_eq!(
        refresh_count(&mut apps),
        1,
        "AX identity recovery still needs discovery"
    );
}

#[test]
fn window_hidden_requests_inventory_and_defers_during_display_churn() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    let _ = apps.requests();

    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::WindowServerHidden(wsid));
    assert!(reactor.state.windows.contains_window(wid));
    assert!(apps.requests().is_empty());
    assert!(reactor.window_inventory_manager.pending.contains(&wid.pid));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    assert!(
        apps.requests()
            .iter()
            .any(|request| matches!(request, Request::RefreshWindowInventory(_)))
    );
}

#[test]
fn clamshell_sleep_preserves_nested_layout_across_display_replacement() {
    fn without_frames(mut node: wm_protocol::ContainerTreeNode) -> wm_protocol::ContainerTreeNode {
        node.frame = Default::default();
        node.children = node.children.into_iter().map(without_frames).collect();
        node
    }

    fn without_frames_or_node_ids(
        mut node: wm_protocol::ContainerTreeNode,
    ) -> wm_protocol::ContainerTreeNode {
        node.frame = Default::default();
        node.node_id = 0;
        node.children = node.children.into_iter().map(without_frames_or_node_ids).collect();
        node
    }

    let (mut apps, mut reactor) = test_context();
    let external_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(3440., 1409.));
    let internal_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1728., 1083.));
    let space = SpaceId::new(1);
    let windows = make_windows(4);
    let window_ids: Vec<_> = (1..=4).map(|idx| WindowId::new(1, idx)).collect();
    let rediscovered = window_ids.iter().copied().zip(windows.iter().cloned()).collect::<Vec<_>>();

    apps.make_app_and_settle_on_screen(&mut reactor, external_screen, space, 1, windows);
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, window_ids[1]));
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Up));

    let topology_before = reactor
        .query_layout_state(Some(space.get()), None)
        .expect("external-display layout state")
        .container_tree;
    assert!(
        topology_before.children.iter().any(|child| !child.children.is_empty()),
        "test setup must reproduce the nested split/stack topology from the clamshell capture",
    );

    reactor.handle_loop_event(Event::TopologyInvalidated(next_test_topology_revision()));
    for &wid in &window_ids {
        reactor.handle_loop_event(Event::WindowDestroyed(wid));
    }
    reactor.handle_loop_event(Event::SystemWoke);
    reactor.handle_loop_event(Event::SessionDidBecomeActive);
    reactor.handle_loop_event(space_state_event(vec![external_screen], vec![Some(space)]));
    reactor.discover_test_windows(1, rediscovered.clone(), window_ids.clone());
    assert_eq!(
        reactor.query_layout_state(Some(space.get()), None).unwrap().container_tree,
        topology_before,
        "same-display recovery must retain the modified tree and its node identities",
    );

    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    for wid in &window_ids {
        reactor.handle_event(Event::WindowDestroyed(*wid));
    }

    assert_eq!(
        without_frames(
            reactor
                .query_layout_state(Some(space.get()), None)
                .expect("quarantined layout state")
                .container_tree,
        ),
        without_frames(topology_before.clone()),
        "sleep-time AX destruction must not flatten the nested layout",
    );

    reactor.handle_event(Event::SystemWoke);
    reactor.handle_event(Event::SessionDidBecomeActive);
    let mut screens = make_screen_snapshots(vec![internal_screen], vec![Some(space)]);
    screens[0].display_uuid = "internal-display".to_string();
    let mut recovered = forwarded_space_state(screens);
    recovered.display_set_changed = true;
    recovered.should_force_refresh_layout = true;
    recovered.membership_complete = false;
    recovered.authoritative = true;
    recovered.resized_spaces.push((space, internal_screen.size));
    for wid in &window_ids {
        recovered.active_window_spaces.insert(WindowServerId::new(wid.idx.get()), space);
    }
    reactor.handle_event(Event::SpaceStateChanged(recovered));
    reactor.discover_test_windows(1, rediscovered, window_ids.clone());

    assert_eq!(
        without_frames_or_node_ids(
            reactor
                .query_layout_state(Some(space.get()), None)
                .expect("internal-display layout state")
                .container_tree,
        ),
        without_frames_or_node_ids(topology_before.clone()),
        "clamshell recovery must preserve container nesting, order, selection, and weights",
    );
    assert_eq!(
        test_layout(&mut reactor, space, internal_screen).len(),
        window_ids.len(),
        "every rediscovered window must occupy exactly one layout slot",
    );

    let mut screens = make_screen_snapshots(vec![external_screen], vec![Some(space)]);
    screens[0].display_uuid = "external-display".to_string();
    let mut reconnected = forwarded_space_state(screens);
    reconnected.display_set_changed = true;
    reconnected.should_force_refresh_layout = true;
    reconnected.authoritative = true;
    reconnected.resized_spaces.push((space, external_screen.size));
    for wid in &window_ids {
        reconnected
            .active_window_spaces
            .insert(WindowServerId::new(wid.idx.get()), space);
    }
    reactor.handle_event(Event::SpaceStateChanged(reconnected));

    assert_eq!(
        without_frames(
            reactor
                .query_layout_state(Some(space.get()), None)
                .expect("reconnected external-display layout state")
                .container_tree,
        ),
        without_frames(topology_before),
        "reconnecting a known display size must reactivate the exact saved layout tree",
    );
}

fn native_tab_layout_fixture() -> (Apps, Reactor, CGRect, SpaceId, WindowId, WindowId) {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1200., 900.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(2));

    apps.simulate_until_quiet(&mut reactor);
    let old = WindowId::new(2, 1);
    let separate = WindowId::new(2, 2);
    reactor.handle_event(Event::ApplicationGloballyActivated(2));
    reactor.handle_event(Event::WindowServerFocusChanged(old, space));
    reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: 0.1 });
    apps.simulate_until_quiet(&mut reactor);
    reactor.state.windows.window_mut(separate).unwrap().info.has_native_tabs = true;
    (apps, reactor, screen, space, old, separate)
}

#[test]
fn native_tab_creation_and_close_preserve_layout_slot_and_other_windows() {
    let modes = [LayoutMode::Scrolling];
    for (_mode, departure_first, old_ordered_in) in modes.into_iter().flat_map(|mode| {
        [(false, true), (false, false), (true, false)]
            .map(|(departure, ordered)| (mode, departure, ordered))
    }) {
        let (mut apps, mut reactor, screen, space, old, separate) = native_tab_layout_fixture();

        apps.simulate_until_quiet(&mut reactor);
        reactor.send_layout_event(LayoutEvent::WindowFocused(space, old));
        let before = test_layout(&mut reactor, space, screen);
        let old_info = reactor.state.windows.window(old).unwrap().info.clone();
        let frame = reactor.state.windows.window(old).unwrap().frame_monotonic;
        let old_wsid = old_info.sys_id.unwrap();
        let new = WindowId::new(2, 3);
        let new_wsid = WindowServerId::new(20_003);
        let mut new_info = old_info.clone();
        new_info.frame = frame;
        new_info.sys_id = Some(new_wsid);
        new_info.has_native_tabs = true;
        window_server::set_window_ordered_in_override(old_wsid, Some(old_ordered_in));
        if departure_first {
            reactor.native_tab_successor = Some((WindowId::new(2, 20_003), frame));
            reactor.handle_event(Event::WindowServerHidden(old_wsid));
            reactor.handle_event(Event::WindowServerDestroyed(
                old_wsid,
                space,
                SpaceEventKind::User,
            ));
            assert_eq!(
                test_layout(&mut reactor, space, screen),
                before,
                "retain the slot while the incoming tab is being discovered"
            );
            reactor.discover_test_windows(2, vec![(new, new_info)], vec![new, separate]);
        } else {
            reactor.handle_event(Event::WindowCreated(
                new,
                new_info,
                Some(WindowServerInfo {
                    id: new_wsid,
                    pid: 2,
                    layer: 0,
                    frame,
                    min_frame: CGSize::ZERO,
                    max_frame: CGSize::ZERO,
                }),
                None,
            ));
            window_server::set_window_ordered_in_override(old_wsid, Some(false));
            reactor.handle_event(Event::WindowServerDestroyed(
                old_wsid,
                space,
                SpaceEventKind::User,
            ));
        }
        window_server::set_window_ordered_in_override(old_wsid, None);
        let expected: Vec<_> = before
            .iter()
            .map(|(wid, frame)| (if *wid == old { new } else { *wid }, *frame))
            .collect();
        assert_eq!(
            test_layout(&mut reactor, space, screen),
            expected,
            "creating a tab must preserve order, widths, selection, and camera position"
        );

        // Closing the new tab returns to the original, now a single-tab window.
        let mut restored = old_info;
        restored.frame = frame;
        restored.has_native_tabs = false;
        reactor.native_tab_successor = Some((WindowId::new(2, old_wsid.as_u32()), frame));
        window_server::set_window_ordered_in_override(new_wsid, Some(false));
        reactor.handle_event(Event::WindowClosed(new_wsid));
        reactor.discover_test_windows(2, vec![(old, restored)], vec![old, separate]);
        window_server::set_window_ordered_in_override(new_wsid, None);
        assert_eq!(
            test_layout(&mut reactor, space, screen),
            before,
            "closing a tab must restore the original identity in the same slot"
        );
        assert!(!reactor.state.windows.contains_window(new));
    }
}

#[test]
fn native_tab_switches_in_two_groups_preserve_each_groups_slot() {
    let (_apps, mut reactor, screen, space, first, second) = native_tab_layout_fixture();
    // Switch both groups, then return to their original tabs. Neither group
    // may inherit the other's slot, width, or identity.
    for (old, incoming) in [
        (first, WindowId::new(2, 3)),
        (second, WindowId::new(2, 4)),
        (WindowId::new(2, 3), first),
        (WindowId::new(2, 4), second),
    ] {
        reactor.send_layout_event(LayoutEvent::WindowFocused(space, old));
        let mut expected = test_layout(&mut reactor, space, screen);
        let mut info = reactor.state.windows.window(old).unwrap().info.clone();
        let old_wsid = info.sys_id.unwrap();
        info.frame = reactor.state.windows.window(old).unwrap().frame_monotonic;
        info.sys_id = Some(WindowServerId::new(20_000 + incoming.idx.get()));
        info.has_native_tabs = true;
        window_server::set_window_ordered_in_override(old_wsid, Some(false));
        reactor.handle_event(Event::WindowCreated(incoming, info, None, None));
        reactor.handle_event(Event::WindowClosed(old_wsid));
        window_server::set_window_ordered_in_override(old_wsid, None);
        for (wid, _) in &mut expected {
            if *wid == old {
                *wid = incoming;
            }
        }
        reactor.send_layout_event(LayoutEvent::WindowFocused(space, incoming));
        assert_eq!(test_layout(&mut reactor, space, screen), expected);
        assert!(!reactor.state.windows.contains_window(old));
    }
}

#[test]
fn native_tab_matching_does_not_merge_independent_windows() {
    for (tabbed, outgoing_hidden, same_frame) in [
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let (_apps, mut reactor, screen, space, old, separate) = native_tab_layout_fixture();
        reactor.send_layout_event(LayoutEvent::WindowFocused(space, separate));
        let before = test_layout(&mut reactor, space, screen);
        let new = WindowId::new(2, 3);
        let mut info = reactor.state.windows.window(old).unwrap().info.clone();
        let wsid = info.sys_id.unwrap();
        info.sys_id = Some(WindowServerId::new(20_003));
        info.frame = reactor.state.windows.window(old).unwrap().frame_monotonic;
        info.has_native_tabs = tabbed;
        if !same_frame {
            info.frame.origin.x += 40.0;
        }
        window_server::set_window_ordered_in_override(wsid, Some(!outgoing_hidden));
        reactor.replace_native_tab(new, &mut info);
        window_server::set_window_ordered_in_override(wsid, None);
        assert_eq!(test_layout(&mut reactor, space, screen), before);
        assert!(reactor.state.windows.contains_window(old));
        assert!(!reactor.state.windows.contains_window(new));
    }
}

#[test]
fn native_tab_departure_preserves_focus_before_notifications_and_discovery() {
    for (ax_first, server_first, discovered, invalidated) in [
        (false, false, true, false),
        (true, false, true, false),
        (true, true, true, false),
        (false, false, false, false),
        (false, false, true, true),
        (false, false, false, true),
    ] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let old_tab = WindowId::new(2, 1);
        let new_tab = WindowId::new(2, 2);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
        apps.make_app_and_settle(&mut reactor, 2, make_windows(if discovered { 2 } else { 1 }));
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(old_tab, space));
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;

        // Native focus has moved, but its notifications and AX discovery can lag
        // behind the outgoing tab's Space departure in either order.
        if ax_first {
            reactor.handle_event(Event::ApplicationMainWindowChanged(2, Some(new_tab), Quiet::No));
        }
        if server_first {
            reactor.handle_event(Event::WindowServerFocusChanged(new_tab, space));
        }
        if invalidated {
            reactor.handle_event(Event::WindowInvalidated(
                old_tab,
                super::WindowInvalidationSource::AxDestroyedNotification,
            ));
        }
        let native_new = WindowId::new(2, 20_002);
        reactor.native_focus_for_removal = Some(native_new);
        let wsid = reactor.test_window_server_id(old_tab);
        reactor.handle_event(Event::WindowServerHidden(wsid));
        window_server::set_window_ordered_in_override(wsid, Some(false));
        reactor.handle_event(Event::WindowServerDestroyed(wsid, space, SpaceEventKind::User));
        window_server::set_window_ordered_in_override(wsid, None);
        reactor.native_focus_for_removal = None;

        let raises: Vec<_> = std::iter::from_fn(|| raise_rx.try_recv().ok()).collect();
        assert!(
            raises.is_empty(),
            "a native tab switch must not request fallback focus: {raises:?}"
        );
        assert!(!reactor.state.windows.contains_window(old_tab));
        if discovered {
            reactor.handle_event(Event::WindowServerFocusChanged(new_tab, space));
            assert_eq!(
                reactor.layout_manager.layout_engine.focused_window(),
                Some(new_tab)
            );
            assert!(reactor.create_window_data(new_tab).unwrap().is_focused);
        } else {
            assert!(
                reactor.window_inventory_manager.in_flight.contains_key(&2),
                "an unknown native successor must request AX discovery"
            );
        }
    }
}

#[test]
fn native_tab_departure_keeps_recovery_without_a_native_successor() {
    for successor_state in ["missing", "unchanged", "other-app", "inactive"] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let old_tab = WindowId::new(2, 1);
        let new_tab = WindowId::new(2, 2);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
        apps.make_app_and_settle(&mut reactor, 2, make_windows(2));
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(old_tab, space));
        // Even a fresh AX hint must not suppress recovery without native evidence.
        reactor.handle_event(Event::ApplicationMainWindowChanged(2, Some(new_tab), Quiet::No));
        let native = match successor_state {
            "unchanged" => Some(old_tab),
            "other-app" => Some(WindowId::new(1, 10_001)),
            "inactive" => {
                let inactive = reactor.test_workspace(space, 1);
                assert!(reactor.assign_test_window_to_workspace(space, new_tab, inactive));
                Some(WindowId::new(2, 20_002))
            }
            _ => None,
        };
        reactor.native_focus_for_removal = native;
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        let wsid = reactor.test_window_server_id(old_tab);
        reactor.handle_event(Event::WindowServerHidden(wsid));
        window_server::set_window_ordered_in_override(wsid, Some(false));
        reactor.handle_event(Event::WindowServerDestroyed(wsid, space, SpaceEventKind::User));
        window_server::set_window_ordered_in_override(wsid, None);
        reactor.native_focus_for_removal = None;

        let raises: Vec<_> = std::iter::from_fn(|| raise_rx.try_recv().ok())
            .map(|(_, request)| request)
            .collect();
        assert!(
            raises.iter().any(|request| matches!(request,
                raise_manager::Event::RaiseRequest(RaiseRequest { focus_window: Some((wid, _)), .. })
                    if *wid != old_tab
            )),
            "{successor_state} native focus must not suppress recovery: {raises:?}"
        );
    }
}

#[test]
fn closing_focused_window_refocuses_survivor() {
    for ax_first in [false, true] {
        for (closed_idx, survivor_idx) in [(2, 3), (3, 2)] {
            let (mut apps, mut reactor) = test_context_with_workspace_count(2);
            let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
            let space = SpaceId::new(1);
            let survivor = WindowId::new(1, survivor_idx);
            let closed = WindowId::new(1, closed_idx);
            let other_workspace_window = WindowId::new(1, 4);

            apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(4));
            let active_workspace = reactor
                .layout_manager
                .layout_engine
                .workspaces()
                .active_workspace(space)
                .unwrap();
            let other_workspace = reactor
                .test_workspace_ids(space)
                .into_iter()
                .find(|workspace| *workspace != active_workspace)
                .unwrap();
            assert!(reactor.assign_test_window_to_workspace(
                space,
                other_workspace_window,
                other_workspace
            ));
            assert!(reactor.assign_test_window_to_workspace(
                space,
                WindowId::new(1, 1),
                other_workspace
            ));
            apps.simulate_until_quiet(&mut reactor);
            let (raise_manager_tx, mut raise_manager_rx) = actor::channel();
            reactor.communication_manager.raise_manager_tx = raise_manager_tx;
            reactor.handle_event(Event::ApplicationGloballyActivated(1));
            reactor.send_layout_event(LayoutEvent::WindowFocused(space, closed));
            assert_eq!(
                reactor.layout_manager.layout_engine.focused_window(),
                Some(closed)
            );
            while raise_manager_rx.try_recv().is_ok() {}

            let wsid = reactor.test_window_server_id(closed);
            if ax_first {
                reactor.handle_event(Event::WindowInvalidated(
                    closed,
                    super::WindowInvalidationSource::AxDestroyedNotification,
                ));
                reactor.handle_event(Event::WindowServerHidden(wsid));
                window_server::set_window_ordered_in_override(wsid, Some(false));
                reactor.handle_event(Event::WindowServerDestroyed(
                    wsid,
                    space,
                    SpaceEventKind::User,
                ));
                window_server::set_window_ordered_in_override(wsid, None);
            } else {
                reactor.handle_event(Event::WindowClosed(wsid));
            }

            let requests: Vec<_> = std::iter::from_fn(|| raise_manager_rx.try_recv().ok())
                .map(|(_, event)| event)
                .collect();
            assert!(
                requests.iter().any(|event| matches!(
                    event,
                    raise_manager::Event::RaiseRequest(RaiseRequest { focus_window: Some((wid, _)), app_handles, .. })
                        if *wid == survivor && app_handles.contains_key(&survivor.pid)
                )),
                "ax_first={ax_first}: closing the focused window must request deliverable focus for the survivor: {requests:?}"
            );
            reactor.handle_event(Event::WindowServerFocusChanged(survivor, space));
            assert!(reactor.create_window_data(survivor).unwrap().is_focused);
        }
    }
}

#[test]
fn closing_focused_app_refocuses_surviving_app() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let closed = WindowId::new(1, 1);
    let survivor = WindowId::new(2, 1);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
    let (raise_manager_tx, mut raise_manager_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_manager_tx;
    reactor.send_layout_event(LayoutEvent::WindowFocused(space, closed));
    while raise_manager_rx.try_recv().is_ok() {}

    // A stale native snapshot must not suppress recovery after the whole app exits.
    reactor.native_focus_for_removal = Some(WindowId::new(1, 99));
    reactor.handle_event(Event::ApplicationThreadTerminated(1));

    let requests: Vec<_> = std::iter::from_fn(|| raise_manager_rx.try_recv().ok())
        .map(|(_, event)| event)
        .collect();
    assert!(
        requests.iter().any(|event| matches!(
            event,
            raise_manager::Event::RaiseRequest(RaiseRequest { focus_window: Some((wid, _)), .. })
                if *wid == survivor
        )),
        "closing the focused app must request focus for the survivor: {requests:?}"
    );
    assert_ne!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(closed)
    );
}

#[test]
fn recovery_retires_genuinely_closed_windows_with_or_without_survivors() {
    for survivors in [0, 1] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let survivor = WindowId::new(1, 1);
        let closed = WindowId::new(1, survivors + 1);

        apps.make_app_and_settle_on_screen(
            &mut reactor,
            screen,
            space,
            1,
            make_windows((survivors + 1) as usize),
        );
        let closed_wsid = reactor.test_window_server_id(closed);

        reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
        reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
        reactor.handle_event(Event::WindowDestroyed(closed));
        assert!(
            has_window_in_layout(&mut reactor, space, screen, closed),
            "the ambiguous AX edge must be preserved while sleep quarantine is active",
        );

        reactor.handle_event(Event::SystemWoke);
        reactor.handle_event(Event::SessionDidBecomeActive);
        let mut recovered =
            forwarded_space_state(make_screen_snapshots(vec![screen], vec![Some(space)]));
        recovered.membership_complete = true;
        if survivors == 1 {
            recovered
                .active_window_spaces
                .insert(reactor.test_window_server_id(survivor), space);
        }

        crate::sys::window_server::set_window_ordered_in_override(closed_wsid, Some(false));
        reactor.handle_event(Event::SpaceStateChanged(recovered));
        reactor.discover_test_windows(
            1,
            vec![],
            if survivors == 1 {
                vec![survivor]
            } else {
                vec![]
            },
        );
        crate::sys::window_server::set_window_ordered_in_override(closed_wsid, None);

        assert!(reactor.state.windows.record(closed).is_none());
        assert!(!has_window_in_layout(&mut reactor, space, screen, closed));
        if survivors == 1 {
            assert!(reactor.state.windows.contains_window(survivor));
            assert!(has_window_in_layout(&mut reactor, space, screen, survivor));
        }
        assert_eq!(
            test_layout(&mut reactor, space, screen).len(),
            survivors as usize,
            "post-sleep discovery must not retain a stale layout slot for the closed window",
        );
    }
}

#[test]
fn authoritative_destruction_removes_window_server_backed_state() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);

    let outcome = window_workflow::handle_window_destroyed(
        &mut reactor.state,
        &reactor.transaction_manager,
        &mut reactor.drag_manager,
        window_workflow::WindowDestroyedPayload { window: wid },
    );
    reactor.apply_event_outcome(outcome);

    assert!(reactor.state.windows.record(wid).is_none());
    assert_eq!(reactor.state.windows.tracked_window_id(wsid), None);
    assert_eq!(reactor.state.windows.workspace_for_window(wid), None);
}

#[test]
fn authoritative_active_space_membership_comes_from_space_window_ids_directly() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wsid_a = WindowServerId::new(41);
    let wsid_b = WindowServerId::new(42);

    crate::sys::window_server::set_space_window_list_for_connection_override(Some(vec![
        wsid_a.as_u32(),
        wsid_b.as_u32(),
    ]));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    let before = crate::sys::window_server::window_order_query_count();
    let snapshot = reactor.authoritative_active_space_windows();
    assert_eq!(crate::sys::window_server::window_order_query_count(), before);

    crate::sys::window_server::set_space_window_list_for_connection_override(None);

    let ids: Vec<_> = snapshot.into_iter().map(|(wsid, _)| wsid).collect();
    assert_eq!(
        ids,
        vec![wsid_a, wsid_b],
        "active-space membership should be built from the space's own WS ids rather than the lagging global visible-window list"
    );
}

#[test]
fn authoritative_active_space_membership_queries_each_active_space_independently() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wsid_left = WindowServerId::new(41);
    let wsid_right = WindowServerId::new(42);

    crate::sys::window_server::set_space_window_list_for_space_override(
        space1.get(),
        Some(vec![wsid_left.as_u32()]),
    );
    crate::sys::window_server::set_space_window_list_for_space_override(
        space2.get(),
        Some(vec![wsid_right.as_u32()]),
    );
    crate::sys::window_server::set_window_spaces_override(wsid_left, Some(vec![space1.get()]));
    crate::sys::window_server::set_window_spaces_override(wsid_right, Some(vec![space2.get()]));

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));
    let mut snapshot = reactor.authoritative_active_space_windows();

    crate::sys::window_server::set_space_window_list_for_space_override(space1.get(), None);
    crate::sys::window_server::set_space_window_list_for_space_override(space2.get(), None);
    crate::sys::window_server::set_window_spaces_override(wsid_left, None);
    crate::sys::window_server::set_window_spaces_override(wsid_right, None);

    snapshot.sort_unstable_by_key(|(wsid, _)| wsid.as_u32());
    assert_eq!(
        snapshot,
        vec![(wsid_left, Some(space1)), (wsid_right, Some(space2))],
        "multi-display active-space membership should be collected per active space so stale union snapshots do not keep windows visible after topology changes"
    );
}

#[test]
fn empty_active_space_membership_during_wake_race_does_not_blank_known_active_windows() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    let wsid = WindowServerId::new(10001);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

    reactor.mark_test_window_visible_in_space(wsid, space);

    crate::sys::window_server::set_space_window_list_for_connection_override(Some(vec![]));
    reactor.space_state.membership_complete = false;
    let active_windows = reactor.authoritative_active_space_windows();
    reactor.reconcile_authoritative_active_window_snapshot(active_windows, true, &[]);
    crate::sys::window_server::set_space_window_list_for_connection_override(None);

    assert!(
        reactor.state.windows.is_window_visible(wsid),
        "a transient empty active-space WS-id result after wake must not blank windows we already know belong to the active space"
    );
    assert!(
        has_window_in_layout(&mut reactor, space, screen, wid),
        "preserving the visibility basis must also preserve the active workspace layout until discovery catches up"
    );
    let mut snapshot =
        forwarded_space_state(make_screen_snapshots(vec![screen], vec![Some(space)]));
    snapshot.membership_complete = true;
    snapshot.active_window_spaces.clear();
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    assert!(!reactor.state.windows.is_window_visible(wsid));
    assert!(reactor.test_workspace_for_window(space, wid).is_some());
    assert!(has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn wsid_rekey_preserves_non_default_workspace_without_app_rules() {
    for created_event in [false, true] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let old_wid = WindowId::new(1, 1);
        let new_wid = WindowId::new(1, 99);

        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

        let workspaces = reactor.test_workspace_ids(space);
        let secondary_workspace = workspaces[1];

        assert!(reactor.assign_test_window_to_workspace(space, old_wid, secondary_workspace));
        assert!(reactor.set_test_active_workspace(space, secondary_workspace));

        let wsid = reactor.test_window_server_id(old_wid);
        if created_event {
            let mut info = make_window(99);
            info.sys_id = Some(wsid);
            reactor.handle_event(Event::WindowCreated(new_wid, info, None, None));
        } else {
            rekey_window(&mut reactor, old_wid, new_wid);
        }
        assert_eq!(reactor.state.windows.tracked_window_count(), 1);
        assert_eq!(reactor.state.windows.tracked_window_id(wsid), Some(new_wid));
        assert!(!reactor.state.windows.contains_window(old_wid));
        reactor.state.windows.debug_assert_invariants();

        assert_eq!(
            reactor.test_workspace_for_window(space, new_wid),
            Some(secondary_workspace),
            "AX id churn for the same WindowServer window must preserve its workspace assignment"
        );
        assert_eq!(
            reactor.state.windows.workspace_for_window(old_wid),
            None,
            "old AX window id should relinquish its assignment after rekey"
        );
    }
}

#[test]
fn native_space_resolution_queries_only_when_needed() {
    use crate::sys::window_server::{set_window_spaces_override, window_space_query_count};

    // Exercise all live outcomes, including unavailable and a third space.
    for pending_move in [false, true] {
        for live_id in [None, Some(1), Some(2), Some(3)] {
            let (reactor, _wid, wsid, origin, target, _) = if pending_move {
                reactor_with_window_moved_to_space2()
            } else {
                reactor_with_window_on_space1()
            };
            let live = live_id.map(SpaceId::new);
            set_window_spaces_override(wsid, Some(live_id.into_iter().collect()));
            for observation in [Some(origin), Some(target), None] {
                let before = window_space_query_count();
                let resolved = reactor.resolve_native_space(wsid, observation);
                let queries = window_space_query_count() - before;
                let needs_live =
                    observation.is_none() || (pending_move && observation != Some(target));
                let expected = match observation {
                    Some(observed) if pending_move && observed != target => {
                        Some(if live == Some(observed) {
                            observed
                        } else {
                            target
                        })
                    }
                    Some(observed) => Some(observed),
                    None => {
                        live.or(if pending_move { Some(target) } else { None }).or(Some(origin))
                    }
                };
                assert_eq!(
                    resolved, expected,
                    "pending={pending_move}, observation={observation:?}, live={live:?}"
                );
                assert_eq!(
                    queries,
                    usize::from(needs_live),
                    "pending={pending_move}, observation={observation:?}, live={live:?}"
                );
            }
            set_window_spaces_override(wsid, None);
        }
    }
    // Geometry is used only when no native or prior WindowServer state exists.
    {
        let mut reactor = test_reactor();
        let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
        let space2 = SpaceId::new(2);
        reactor.handle_event(space_state_event(vec![left, right], vec![
            Some(SpaceId::new(1)),
            Some(space2),
        ]));
        let frame = CGRect::new(CGPoint::new(1200., 100.), CGSize::new(400., 400.));
        let wsid = WindowServerId::new(9999);
        set_window_spaces_override(wsid, Some(vec![]));
        assert_eq!(reactor.resolve_native_space(wsid, None), None);
        assert_eq!(reactor.best_space_for_window(&frame, Some(wsid)), Some(space2));
        set_window_spaces_override(wsid, None);
    }
}

fn laid_out_frame(
    reactor: &mut Reactor,
    space: SpaceId,
    screen: CGRect,
    wid: WindowId,
) -> Option<CGRect> {
    let gaps = reactor.config.settings.layout.gaps.clone();
    reactor
        .layout_manager
        .layout_engine
        .calculate_layout_with_virtual_workspaces(
            &reactor.state.windows,
            space,
            screen,
            &gaps,
            Default::default(),
            |q| reactor.state.windows.window(q).map(|w| w.frame_monotonic),
            &[screen],
        )
        .into_iter()
        .find(|(w, _)| *w == wid)
        .map(|(_, f)| f)
}

fn menu_fullscreen_flags(
    reactor: &mut Reactor,
    rx: &mut crate::actor::Receiver<menu_bar::Event>,
) -> Vec<bool> {
    reactor.maybe_send_menu_update();
    let mut latest = None;
    while let Ok((_, event)) = rx.try_recv() {
        if let menu_bar::Event::Update(update) = event {
            latest = Some(update);
        }
    }
    let update = latest.expect("expected menu update");
    update.displays[0].workspaces.iter().map(|ws| ws.has_fullscreen).collect()
}

#[test]
fn menu_bar_reports_tiled_fullscreen_per_workspace() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let (tx, mut rx) = crate::actor::channel();
    reactor.menu_manager.menu_tx = Some(tx);

    assert!(!menu_fullscreen_flags(&mut reactor, &mut rx)[0]);

    for command in [
        LayoutCommand::ToggleFullscreen,
        LayoutCommand::ToggleFullscreenWithinGaps,
    ] {
        reactor.handle_test_layout_command(command.clone());
        assert!(menu_fullscreen_flags(&mut reactor, &mut rx)[0], "{command:?}");

        // Inactive workspaces keep reporting their fullscreen window.
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(1));
        let flags = menu_fullscreen_flags(&mut reactor, &mut rx);
        assert!(flags[0] && !flags[1], "{command:?}: {flags:?}");
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(0));

        reactor.handle_test_layout_command(command.clone());
        assert!(!menu_fullscreen_flags(&mut reactor, &mut rx)[0], "{command:?}");
    }
}

#[test]
fn menu_bar_ignores_fullscreen_toggle_on_empty_workspace() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let (tx, mut rx) = crate::actor::channel();
    reactor.menu_manager.menu_tx = Some(tx);

    reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    let flags = menu_fullscreen_flags(&mut reactor, &mut rx);
    assert!(!flags[0] && !flags[1], "{flags:?}");
}

#[test]
fn binding_mode_changes_update_query_state_before_broadcast() {
    let mut reactor = test_reactor();
    let (tx, mut rx) = crate::actor::channel();
    reactor.communication_manager.event_broadcaster = tx;
    let (menu_tx, mut menu_rx) = crate::actor::channel();
    reactor.menu_manager.menu_tx = Some(menu_tx);
    assert_eq!(reactor.binding_mode, "default");
    reactor.handle_loop_event(Event::BindingModeChanged { mode: "resize".into() });
    assert_eq!(reactor.binding_mode, "resize");
    assert_eq!(rx.try_recv().unwrap().1, BroadcastEvent::BindingModeChanged {
        previous_mode: "default".into(),
        mode: "resize".into(),
    });
    assert!(matches!(
        menu_rx.try_recv().unwrap().1,
        menu_bar::Event::BindingModeChanged(mode) if mode == "resize"
    ));
    reactor.handle_loop_event(Event::BindingModeChanged { mode: "resize".into() });
    assert!(rx.try_recv().is_err());
    assert!(menu_rx.try_recv().is_err());
    reactor.handle_loop_event(Event::BindingModeChanged { mode: "default".into() });
    assert!(matches!(
        menu_rx.try_recv().unwrap().1,
        menu_bar::Event::BindingModeChanged(mode) if mode == "default"
    ));
}

#[test]
fn overview_drop_rejects_missing_window_workspace_and_display_before_mutation() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 800.))],
        vec![Some(space)],
    ));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
    let window = WindowId::new(1, 1);
    let workspaces = reactor.query_workspaces(Some(space));
    let source = reactor
        .layout_manager
        .layout_engine
        .workspaces()
        .workspace_for_window(&reactor.state.windows, space, window)
        .unwrap();
    let destination = workspaces.iter().find(|ws| ws.workspace_id != source).unwrap();
    let intent = OverviewDrop {
        window,
        workspace: destination.workspace_id,
        target: None,
        frame: None,
    };
    for (index, mut invalid) in
        [intent.clone(), intent.clone(), intent.clone()].into_iter().enumerate()
    {
        match index {
            0 => invalid.window = WindowId::new(1, 99),
            1 => invalid.workspace = crate::model::VirtualWorkspaceId::default(),
            _ => {
                invalid.target = Some((
                    WindowId::new(1, 99),
                    crate::layout_engine::WindowDropAction::Stack,
                ))
            }
        }
        let (reply, rx) = std::sync::mpsc::sync_channel(1);
        let outcome = reactor
            .dispatch_workflow(Event::OverviewDrop { intent: invalid, reply })
            .unwrap();
        assert!(!rx.recv().unwrap());
        assert_eq!(outcome.arrange.passes, 0);
        assert!(outcome.pre_layout_window_frame_writes.is_empty());
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().workspace_for_window(
                &reactor.state.windows,
                space,
                window
            ),
            Some(source)
        );
    }
    let screens = std::mem::take(&mut reactor.space_state.screens);
    let removed = intent.clone();
    let (reply, rx) = std::sync::mpsc::sync_channel(1);
    let outcome = reactor
        .dispatch_workflow(Event::OverviewDrop { intent: removed, reply })
        .unwrap();
    assert!(!rx.recv().unwrap());
    assert_eq!(outcome.arrange.passes, 0);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().workspace_for_window(
            &reactor.state.windows,
            space,
            window
        ),
        Some(source)
    );
    let (reply, rx) = std::sync::mpsc::sync_channel(1);
    reactor.space_state.screens = screens;
    reactor.handle_event(Event::OverviewDrop { intent, reply });
    assert!(rx.recv().unwrap());
    assert_ne!(
        reactor.layout_manager.layout_engine.workspaces().workspace_for_window(
            &reactor.state.windows,
            space,
            window
        ),
        Some(source)
    );
}

#[test]
fn overview_cross_display_drop_arranges_only_source_and_destination_spaces() {
    let (mut apps, mut reactor) = test_context();
    let source = SpaceId::new(1);
    let destination = SpaceId::new(2);
    reactor.handle_event(space_state_event(
        vec![
            CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 800.)),
            CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1200., 900.)),
            CGRect::new(CGPoint::new(2200., 0.), CGSize::new(1000., 800.)),
        ],
        vec![Some(source), Some(destination), Some(SpaceId::new(3))],
    ));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
    let window = WindowId::new(1, 1);
    let target = reactor.query_workspaces(Some(destination))[1].workspace_id;
    let intent = OverviewDrop {
        window,
        workspace: target.clone(),
        target: None,
        frame: None,
    };
    let (reply, rx) = std::sync::mpsc::sync_channel(1);
    let outcome = reactor.dispatch_workflow(Event::OverviewDrop { intent, reply }).unwrap();
    assert!(rx.recv().unwrap());
    assert_eq!(outcome.arrange.passes, 1);
    assert_eq!(outcome.arrange.space_scope, Some(destination));
    assert_eq!(outcome.arrange.secondary_space_scope, Some(source));
    assert_eq!(outcome.pre_layout_window_frame_writes.len(), 1);
    assert!(outcome.pre_layout_window_frame_writes[0].frame.origin.x >= 1000.0);
    assert_eq!(
        reactor
            .layout_manager
            .layout_engine
            .workspaces()
            .workspace_for_window(&reactor.state.windows, destination, window)
            .unwrap(),
        target
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().workspace_for_window(
            &reactor.state.windows,
            source,
            window
        ),
        None
    );
    apps.requests();
    let before = reactor.layout_update_count;
    reactor.apply_event_outcome(outcome);
    assert_eq!(reactor.layout_update_count - before, 2);
    apps.simulate_until_quiet(&mut reactor);
    for (wid, space) in [(window, destination), (WindowId::new(1, 2), source)] {
        let screen = reactor.space_state.screen_by_space(space).unwrap().frame;
        let expected = laid_out_frame(&mut reactor, space, screen, wid).unwrap();
        assert!(apps.windows[&wid].frame.same_as(expected));
    }
}

#[test]
fn overview_selects_exact_display_workspace_without_back_and_forth() {
    let mut settings = crate::common::config::VirtualWorkspaceSettings::default();
    settings.workspace_auto_back_and_forth = true;
    let mut reactor = test_reactor_with_workspace_settings(&settings);
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);
    reactor.handle_event(space_state_event(
        vec![
            CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.)),
            CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.)),
        ],
        vec![Some(left_space), Some(right_space)],
    ));
    let right = reactor.query_workspaces(Some(right_space));
    let left_active =
        reactor.layout_manager.layout_engine.workspaces().active_workspace(left_space);
    let target = right[1].workspace_id;
    reactor
        .dispatch_workflow(Event::OverviewSelectWorkspace {
            display: "test-display-1".into(),
            workspace: target.clone(),
            window: None,
            transition: None,
        })
        .unwrap();
    let selected = reactor.layout_manager.layout_engine.workspaces().active_workspace(right_space);
    assert_ne!(selected, Some(right[0].workspace_id));
    assert_eq!(selected, Some(target));
    let repeated = reactor
        .dispatch_workflow(Event::OverviewSelectWorkspace {
            display: "test-display-1".into(),
            workspace: target,
            window: None,
            transition: None,
        })
        .unwrap();
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(right_space),
        selected
    );
    assert_eq!(repeated.arrange.passes, 0);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(left_space),
        left_active
    );
    reactor
        .dispatch_workflow(Event::OverviewSelectWorkspace {
            display: "test-display-1".into(),
            workspace: crate::model::VirtualWorkspaceId::default(),
            window: None,
            transition: None,
        })
        .unwrap();
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(right_space),
        selected
    );
}

#[test]
fn mission_control_keeps_display_remaps_when_a_newer_membership_sample_arrives() {
    for transition in 0..3 {
        let (mut reactor, wid, wsid, origin, _, frame) = reactor_with_window_on_space1();
        let workspace = reactor.test_workspace_for_window(origin, wid).unwrap();
        let target = SpaceId::new(39);
        reactor.handle_event(Event::MissionControlNativeEntered);
        let mut remapped =
            forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
        remapped.space_remaps.push((origin, target));
        remapped.should_force_refresh_layout = true;
        remapped.active_window_spaces.insert(wsid, target);
        reactor.handle_event(Event::SpaceStateChanged(remapped.clone()));
        if transition == 2 {
            reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
            reactor.handle_event(Event::MissionControlNativeExited);
            assert!(reactor.refreshes_blocked());
        }
        let mut latest =
            forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
        if transition == 0 {
            latest.revision = remapped.revision;
        }
        latest.active_window_spaces.insert(wsid, target);
        if transition == 2 {
            assert_eq!(
                reactor
                    .pending_space_change_manager
                    .pending_space_change
                    .as_ref()
                    .map(|pending| pending.space_remaps.clone()),
                Some(vec![(origin, target)]),
                "a sample superseded by an invalidation must keep its remap for the next one"
            );
        }
        reactor.handle_event(Event::SpaceStateChanged(latest.clone()));
        // A redelivered older sample must neither replace the newer one nor duplicate remaps.
        reactor.handle_event(Event::SpaceStateChanged(remapped));
        let held = reactor
            .pending_space_change_manager
            .pending_space_change
            .as_ref()
            .map(|pending| (pending.revision, pending.space_remaps.clone()));
        if transition == 2 {
            assert_eq!(
                held, None,
                "the newer sample commits once Mission Control has exited"
            );
            assert_eq!(reactor.space_state.revision, latest.revision);
        } else {
            assert_eq!(held, Some((latest.revision, vec![(origin, target)])));
        }
        crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![target.get()]));
        reactor.handle_event(Event::MissionControlNativeExited);
        crate::sys::window_server::set_window_spaces_override(wsid, None);
        assert_eq!(reactor.test_workspace_for_window(target, wid), Some(workspace));
        assert_eq!(reactor.workspace_command_space(), Some(target));
        reactor.pending_space_change_manager.pending_space_change = Some(latest);
        reactor.space_state.revision += 1;
        reactor.try_apply_pending_space_change();
        assert!(reactor.pending_space_change_manager.pending_space_change.is_none());
    }
}

#[test]
fn sample_superseded_before_it_is_handled_keeps_its_remap_for_the_next_sample() {
    let (mut reactor, wid, wsid, origin, _, frame) = reactor_with_window_on_space1();
    let workspace = reactor.test_workspace_for_window(origin, wid).unwrap();
    let target = SpaceId::new(39);
    // The producer already advanced its Space history when it sampled the replug, then
    // invalidated again before the reactor dequeued the sample. Later samples cannot
    // repeat the remap.
    let mut remapped =
        forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
    remapped.space_remaps.push((origin, target));
    remapped.should_force_refresh_layout = true;
    remapped.active_window_spaces.insert(wsid, target);
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::SpaceStateChanged(remapped));
    assert!(reactor.refreshes_blocked());
    assert_eq!(
        reactor.test_workspace_for_window(origin, wid),
        Some(workspace),
        "a superseded sample must not be committed"
    );

    let mut latest = forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
    latest.active_window_spaces.insert(wsid, target);
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![target.get()]));
    reactor.handle_event(Event::SpaceStateChanged(latest));
    crate::sys::window_server::set_window_spaces_override(wsid, None);
    assert!(!reactor.refreshes_blocked());
    assert!(reactor.pending_space_change_manager.pending_space_change.is_none());
    assert_eq!(reactor.test_workspace_for_window(target, wid), Some(workspace));
    assert_eq!(reactor.workspace_command_space(), Some(target));
}

#[test]
fn inconclusive_membership_never_becomes_authoritative_by_retry_exhaustion() {
    use crate::actor::spaces::REFRESH_MAX_RETRIES;
    let (mut reactor, wid, wsid, origin, _, frame) = reactor_with_window_on_space1();
    let workspace = reactor.test_workspace_for_window(origin, wid).unwrap();
    let target = SpaceId::new(39);
    for _ in 0..REFRESH_MAX_RETRIES * 2 {
        let mut sample =
            forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
        sample.display_set_changed = true;
        sample.should_force_refresh_layout = true;
        reactor.handle_event(Event::SpaceStateChanged(sample));
        assert!(reactor.refreshes_blocked());
        assert_eq!(reactor.test_workspace_for_window(origin, wid), Some(workspace));
    }
    let mut complete =
        forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
    complete.membership_complete = true;
    complete.active_window_spaces.insert(wsid, target);
    reactor.handle_event(Event::SpaceStateChanged(complete));
    assert!(!reactor.refreshes_blocked());
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(target));
}

#[test]
fn duplicate_minimize_suspends_geometry_and_preserves_inactive_assignment() {
    for tiled in [false, true] {
        let (mut reactor, wid, _wsid, space, inactive, screen) = reactor_with_window_on_space1();
        if tiled {
            reactor.send_layout_event(LayoutEvent::WindowAdded(space, wid));
        } else {
            let workspace = reactor.test_workspace(inactive, 0);
            assert!(reactor.assign_test_window_to_workspace(inactive, wid, workspace));
        }
        reactor.state.windows.window_mut(wid).unwrap().info.is_minimized = true;

        assert_eq!(has_window_in_layout(&mut reactor, space, screen, wid), tiled);

        let before = reactor.layout_update_count;
        let outcome = reactor.dispatch_workflow(Event::WindowMinimized(wid)).unwrap();
        assert_eq!(outcome.arrange.passes, 0); // Geometry changes come from projection removal.
        reactor.apply_event_outcome(outcome);
        assert_eq!(reactor.layout_update_count - before, usize::from(tiled));
        reactor.handle_event(Event::WindowMinimized(wid));
        assert_eq!(reactor.layout_update_count - before, usize::from(tiled));

        assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
        assert!(reactor.state.windows.workspace_for_window(wid).is_some());
        reactor.state.windows.debug_assert_invariants();
    }
}
#[test]
fn authoritative_snapshot_repairs_hidden_window_stale_in_active_layout() {
    let (mut reactor, moved, moved_wsid, active_space, inactive_space, frame) =
        reactor_with_window_on_space1();
    let retained = WindowId::new(moved.pid, 2);
    let retained_wsid = WindowServerId::new(102);
    let active_workspace = reactor.test_workspace(active_space, 0);
    reactor.send_layout_event(LayoutEvent::WindowAdded(active_space, moved));
    reactor.add_test_window(retained, retained_wsid, Some(active_space), frame);
    assert!(reactor.assign_test_window_to_workspace(active_space, retained, active_workspace,));
    reactor.send_layout_event(LayoutEvent::WindowAdded(active_space, retained));

    reactor.state.windows.mark_window_visible(WindowServerId::new(99999));
    let queries = crate::sys::window_server::window_space_query_count();
    reactor.reconcile_authoritative_active_window_snapshot(
        vec![
            (moved_wsid, Some(active_space)),
            (retained_wsid, Some(active_space)),
        ],
        false,
        &[],
    );
    assert_eq!(crate::sys::window_server::window_space_query_count(), queries);
    reactor.state.windows.mark_window_hidden(moved_wsid);
    reactor.mark_test_window_visible_in_space(retained_wsid, active_space);
    crate::sys::window_server::set_window_spaces_override(
        moved_wsid,
        Some(vec![inactive_space.get()]),
    );

    reactor.reconcile_authoritative_active_window_snapshot(
        vec![(retained_wsid, Some(active_space))],
        false,
        &[],
    );

    assert_eq!(
        crate::sys::window_server::window_space_query_count(),
        queries + 1
    );
    crate::sys::window_server::set_window_spaces_override(moved_wsid, None);

    assert_eq!(reactor.assigned_space_for_window_id(moved), Some(inactive_space));
    assert!(reactor.test_workspace_for_window(active_space, moved).is_none());
    assert!(reactor.test_workspace_for_window(inactive_space, moved).is_some());
    assert!(!has_window_in_layout(&mut reactor, active_space, frame, moved));
    assert!(has_window_in_layout(&mut reactor, active_space, frame, retained));
}

#[test]
fn close_and_native_hide_inventory_retile_survivors_without_duplicate_arrange() {
    for native_hide in [false, true] {
        let (mut apps, mut reactor) = test_context();
        reactor.config.settings.layout.base.window_insertion_point =
            Some(crate::common::config::WindowInsertionPoint::EndOfTree);
        reactor
            .layout_manager
            .layout_engine
            .set_layout_settings(&reactor.config.settings.layout);
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let closed = WindowId::new(1, 2);
        let survivors = [WindowId::new(1, 1), WindowId::new(1, 3)];

        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
        let closed_wsid = reactor.test_window_server_id(closed);
        let before = apps.windows[&survivors[1]].frame;

        if native_hide {
            // Some apps order a closed window out without emitting WindowClosed or an AX
            // destruction notification. An inventory following the native hide is then
            // the only opportunity to retire its stale layout slot.
            let queries = crate::sys::window_server::window_space_query_count();
            let arrangements = reactor.layout_update_count;
            for event in [
                Event::WindowServerHidden(closed_wsid),
                Event::WindowServerHidden(closed_wsid),
                Event::WindowServerUnhidden(closed_wsid),
            ] {
                reactor.handle_event(event);
            }
            assert_eq!(
                apps.requests()
                    .iter()
                    .filter(|request| matches!(request, Request::RefreshWindowInventory(_)))
                    .count(),
                1
            );
            assert_eq!(crate::sys::window_server::window_space_query_count(), queries);
            assert_eq!(reactor.layout_update_count, arrangements);
            assert!(reactor.state.windows.contains_window(closed));
            crate::sys::window_server::set_window_ordered_in_override(closed_wsid, Some(false));
            reactor.discover_test_windows(1, vec![], survivors.to_vec());
            crate::sys::window_server::set_window_ordered_in_override(closed_wsid, None);
        } else {
            let arrangements = reactor.layout_update_count;
            reactor.handle_event(Event::WindowClosed(closed_wsid));
            assert_eq!(reactor.layout_update_count - arrangements, 1);
            reactor.handle_event(Event::WindowClosed(closed_wsid));
            assert_eq!(reactor.layout_update_count - arrangements, 1);
        }
        assert!(reactor.state.windows.record(closed).is_none());
        apps.simulate_until_quiet(&mut reactor);

        let layout = test_layout(&mut reactor, space, screen);
        assert_eq!(layout.len(), 2);
        for wid in survivors {
            let expected = layout.iter().find(|(candidate, _)| *candidate == wid).unwrap().1;
            assert!(
                apps.windows[&wid].frame.same_as(expected),
                "surviving window {wid:?} kept a stale frame after close"
            );
        }
        assert!(!before.same_as(apps.windows[&survivors[1]].frame));
        let before = reactor.layout_update_count;
        reactor.handle_event(Event::ApplicationThreadTerminated(1));
        assert_eq!(reactor.layout_update_count - before, 1);
        reactor.handle_event(Event::ApplicationThreadTerminated(1));
        assert_eq!(reactor.layout_update_count - before, 1);
        reactor.state.windows.debug_assert_invariants();
    }
}

#[test]
fn inventory_negatives_require_native_authority_even_when_hidden() {
    use crate::model::window_store::InventoryWindowObservation;
    for (invalidated, inactive) in [(false, false), (true, false), (true, true)] {
        for visible in [true, false] {
            for (suitable, ordered_in, retired) in [
                (Some(true), Some(false), invalidated && !inactive),
                (Some(true), Some(true), false),
                (Some(true), None, false),
                (None, Some(true), false),
                (None, None, false),
                (Some(false), None, !inactive),
                (None, Some(false), !inactive),
            ] {
                let (mut reactor, wid, wsid, _, _, _) = reactor_with_window_on_space1();
                if invalidated {
                    reactor.handle_event(Event::WindowInvalidated(
                        wid,
                        super::WindowInvalidationSource::StaleAxElement,
                    ));
                }
                reactor.state.windows.observe_native_visibility(wsid, visible);
                let result = reactor.state.windows.reconcile_app_inventory(
                    wid.pid,
                    &[],
                    &if inactive {
                        [wid].into_iter().collect()
                    } else {
                        HashSet::default()
                    },
                    |_, _| InventoryWindowObservation {
                        info: None,
                        suitable,
                        ordered_in,
                    },
                );
                assert_eq!(
                    result,
                    if retired {
                        vec![(wid, Some(wsid))]
                    } else {
                        vec![]
                    }
                );
                assert_eq!(reactor.state.windows.contains_window(wid), !retired);
                reactor.state.windows.debug_assert_invariants();
            }
        }
    }
}

#[test]
fn inventory_observes_only_eligible_omitted_windows() {
    use crate::model::window_store::InventoryWindowObservation;
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(5));
    let windows: Vec<_> = (1..=5).map(|index| WindowId::new(1, index)).collect();
    reactor.state.windows.window_mut(windows[2]).unwrap().info.is_minimized = true;
    reactor.state.windows.suspend_window_to_native_fullscreen(
        windows[4],
        None,
        Some(space),
        SpaceId::new(99),
        NativeFullscreenTransition::Suspended,
    );
    let omitted_wsid = reactor.test_window_server_id(windows[1]);
    let mut observed = Vec::new();
    let retired = reactor.state.windows.reconcile_app_inventory(
        1,
        &windows[..1],
        &[windows[3]].into_iter().collect(),
        |wsid, _| {
            observed.push(wsid);
            InventoryWindowObservation {
                info: None,
                suitable: None,
                ordered_in: Some(false),
            }
        },
    );
    assert_eq!(observed, vec![omitted_wsid]);
    assert_eq!(retired, vec![(windows[1], Some(omitted_wsid))]);
    reactor.state.windows.debug_assert_invariants();
}

#[test]
fn topology_snapshot_preserves_workspace_placement_with_incomplete_delta() {
    // Reused ID, removed display, and stable ownership during unrelated churn.
    for (scenario, early_move) in (0..5).flat_map(|scenario| [(scenario, false), (scenario, true)])
    {
        let (mut apps, mut reactor) = test_context_with_workspace_count(4);
        let old = SpaceId::new(1);
        let destination = SpaceId::new(327);
        let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let mut before =
            make_screen_snapshots(vec![frame, frame], vec![Some(old), Some(destination)]);
        before[0].display_uuid = "external".into();
        before[1].display_uuid = "builtin".into();
        before[1].frame.origin.x = 1000.;
        if scenario == 0 {
            before.pop();
        }
        reactor.handle_event(space_state_event_from_screens(before.clone()));
        reactor.config.virtual_workspaces.app_rules =
            vec![crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp44".into()),
                workspace: Some(WorkspaceSelector::Index(0)),
                ..Default::default()
            }];
        apps.make_app_and_settle(&mut reactor, 44, make_windows(2));
        let windows = [WindowId::new(44, 1), WindowId::new(44, 2)];
        for (index, wid) in windows.into_iter().enumerate() {
            let workspace = reactor.test_workspace(old, index + 1);
            assert!(reactor.assign_test_window_to_workspace(old, wid, workspace));
        }
        let original_old_workspace = reactor.test_workspace(old, 3);
        let active = reactor.test_workspace(destination, 3);
        assert!(reactor.set_test_active_workspace(destination, active));
        let after = match scenario {
            0 => {
                let mut screens = before.clone();
                screens[0].space = Some(destination);
                let mut builtin = screens[0].clone();
                builtin.display_uuid = "builtin".into();
                builtin.id = crate::sys::screen::ScreenId::new(2);
                builtin.space = Some(old);
                screens.push(builtin);
                screens
            }
            1 => vec![before[1].clone()],
            4 => {
                let mut screens = before;
                screens[0].space = Some(SpaceId::new(5));
                screens[1].frame.origin.x += 50.;
                screens
            }
            _ => before,
        };
        let mut snapshot = forwarded_space_state(after);
        snapshot.display_set_changed = scenario != 3;
        snapshot.should_force_refresh_layout = scenario != 3;
        snapshot.membership_complete = true;
        if scenario == 4 {
            snapshot.display_space_ids.insert("external".into(), vec![old, SpaceId::new(5)]);
        }
        snapshot.space_remaps.clear();
        snapshot.active_window_spaces.clear();
        for wid in windows {
            crate::sys::window_server::set_window_spaces_override(
                reactor.test_window_server_id(wid),
                Some(vec![destination.get()]),
            );
            snapshot
                .active_window_spaces
                .insert(reactor.test_window_server_id(wid), destination);
        }
        if early_move {
            for wid in windows {
                reactor.handle_event(Event::WindowServerAppeared(
                    reactor.test_window_server_id(wid),
                    destination,
                    SpaceEventKind::User,
                ));
                assert_eq!(reactor.assigned_space_for_window_id(wid), Some(old));
            }
            for wid in windows {
                for x in [1100., 1200.] {
                    reactor.handle_event(Event::WindowFrameChanged(
                        wid,
                        CGRect::new(CGPoint::new(x, 100.), CGSize::new(800., 600.)),
                        None,
                        Requested(false),
                        Some(MouseState::Up),
                    ));
                }
            }
            reactor.discover_test_windows(44, vec![], windows.to_vec());
            for wid in windows {
                assert_eq!(reactor.assigned_space_for_window_id(wid), Some(old));
            }
            if scenario == 1 {
                let manual = reactor.test_workspace(destination, 0);
                assert!(reactor.assign_test_window_to_workspace(destination, windows[1], manual));
            }
            reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
            snapshot.revision = next_test_topology_revision();
        }
        if early_move && scenario == 0 {
            let mut incomplete = snapshot.clone();
            incomplete.membership_complete = false;
            incomplete.active_window_spaces.clear();
            reactor.handle_event(Event::SpaceStateChanged(incomplete));
            assert!(
                reactor.refreshes_blocked(),
                "deferred geometry cannot authorize writes"
            );
            apps.simulate_until_quiet(&mut reactor);
            for wid in windows {
                assert_eq!(reactor.assigned_space_for_window_id(wid), Some(old));
            }
            snapshot.revision = next_test_topology_revision();
            snapshot.display_set_changed = false;
            snapshot.should_force_refresh_layout = false;
        }
        reactor.handle_event(Event::SpaceStateChanged(snapshot));
        for (index, wid) in windows.into_iter().enumerate() {
            crate::sys::window_server::set_window_spaces_override(
                reactor.test_window_server_id(wid),
                None,
            );
            assert_eq!(reactor.assigned_space_for_window_id(wid), Some(destination));
            let ordinal = if early_move && scenario == 1 && index == 1 {
                0 // A manual placement after the early native event wins.
            } else if scenario >= 2 {
                3
            } else {
                index + 1
            };
            let expected = reactor.test_workspace(destination, ordinal);
            assert_eq!(
                reactor.test_workspace_for_window(destination, wid),
                Some(expected),
                "scenario {scenario}, early move {early_move}"
            );
            if scenario < 2 {
                assert_ne!(reactor.test_workspace_for_window(destination, wid), Some(active));
            }
        }
        if scenario == 0 {
            assert_eq!(reactor.test_workspace(old, 3), original_old_workspace);
        }
        if scenario == 3 && early_move {
            let mut later = forwarded_space_state(vec![reactor.space_state.screens[1].clone()]);
            later.display_set_changed = true;
            later.should_force_refresh_layout = true;
            later.membership_complete = true;
            for wid in windows {
                later
                    .active_window_spaces
                    .insert(reactor.test_window_server_id(wid), destination);
            }
            reactor.handle_event(Event::SpaceStateChanged(later));
            for wid in windows {
                assert_eq!(reactor.test_workspace_for_window(destination, wid), Some(active));
            }
        }
    }
}

#[test]
fn topology_revocation_protects_windows_before_queued_invalidation_is_delivered() {
    let (mut reactor, wid, wsid, space, _, frame) = reactor_with_window_on_space1();
    // Use the real authority's shared record, but intentionally delay its queued
    // invalidation behind stale AX, WindowServer and controller observations.
    let (events, mut invalidations) = actor::channel();
    let (wm, _) = actor::channel();
    let (spaces, sender) = crate::actor::spaces::SpacesActor::new_for_tests(events, wm);
    let (controller, _) = actor::channel();
    reactor.handle_event(Event::RegisterSenders {
        wm: controller,
        spaces: sender.clone(),
        topology_guard: spaces.topology_guard(),
    });
    reactor.space_state.revision = 0;
    sender.send(crate::actor::spaces::Event::SystemWillSleep);
    let mut running = std::pin::pin!(spaces.run());
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(running.as_mut(), &mut context).is_pending());
    let invalidation = invalidations.try_recv().unwrap().1;
    let before = reactor.layout_manager.layout_engine.serialize_to_string(&reactor.state.windows);
    for event in [
        Event::WindowServerAppeared(wsid, space, SpaceEventKind::User),
        Event::WindowServerDestroyed(wsid, space, SpaceEventKind::User),
        Event::WindowInvalidated(wid, super::WindowInvalidationSource::InvalidUiElement),
        Event::WindowDestroyed(wid),
        Event::WindowClosed(wsid),
        Event::WindowServerHidden(wsid),
        Event::WindowFrameChanged(
            wid,
            CGRect::new(CGPoint::new(4000., 4000.), frame.size),
            None,
            Requested(false),
            None,
        ),
        Event::Command(Command::Layout(LayoutCommand::ResizeWindowBy { amount: 0.1 })),
    ] {
        reactor.handle_loop_event(event);
        assert!(reactor.state.windows.contains_window(wid));
        assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space));
        assert_eq!(
            reactor.layout_manager.layout_engine.serialize_to_string(&reactor.state.windows),
            before
        );
    }
    let mut stale = reactor.space_state.clone();
    stale.screens.clear();
    reactor.handle_loop_event(Event::SpaceStateChanged(stale));
    assert!(
        !reactor.space_state.screens.is_empty(),
        "an older snapshot cannot release the quarantine"
    );
    assert!(reactor.refreshes_blocked());
    assert!(!reactor.update_layout_or_warn(false, false, None));
    reactor.handle_loop_event(invalidation);
    assert!(reactor.refreshes_blocked());
    // Even a fresh native revision cannot authorize old geometry while its membership
    // is incomplete. A newly registered app must inherit the same revoked authority.
    let mut recovered = reactor.space_state.clone();
    let target = SpaceId::new(99);
    recovered.authoritative = true;
    recovered.screens[0].space = Some(target);
    recovered.display_space_ids.clear();
    recovered
        .display_space_ids
        .insert(recovered.screens[0].display_uuid.clone(), vec![target]);
    recovered.active_spaces = [target].into_iter().collect();
    recovered.display_set_changed = true;
    recovered.should_force_refresh_layout = true;
    recovered.membership_complete = false;
    recovered.active_window_spaces.clear();
    reactor.handle_loop_event(Event::SpaceStateChanged(recovered.clone()));
    assert!(reactor.refreshes_blocked());
    let mut apps = Apps::new();
    reactor.handle_events(apps.make_app(999, vec![]));
    assert!(!reactor.app_manager.apps[&999].handle.can_write_frames());
    // A complete same-revision sample replaces pending observations and releases the hold.
    recovered.membership_complete = true;
    recovered.active_window_spaces.insert(wsid, target);
    reactor.handle_loop_event(Event::SpaceStateChanged(recovered));
    assert!(!reactor.refreshes_blocked());
    assert!(reactor.app_manager.apps[&999].handle.can_write_frames());
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(target));
    assert!(reactor.state.windows.contains_window(wid));
}

/// Two displays on one Space each: D1 holds A and B in workspace 0 and E in workspace 1; D2
/// holds C and D in workspace 0 and F in workspace 2. D2 is unplugged (macOS merges every window
/// onto D1's Space) and plugged back in under a new Space id.
fn unplug_and_replug_second_display(
    between: impl FnOnce(&mut Reactor, &[WindowId; 6], SpaceId),
) -> (Reactor, [WindowId; 6], SpaceId, SpaceId) {
    let mut reactor = test_reactor_with_workspace_count(3);
    let (a, b, returned) = (SpaceId::new(901), SpaceId::new(902), SpaceId::new(903));
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 800.));
    let right = CGRect::new(CGPoint::new(1000., 0.), left.size);
    reactor.handle_loop_event(space_state_event_with(
        vec![left, right],
        vec![Some(a), Some(b)],
        |s| {
            s.display_set_changed = true;
            s.membership_complete = true;
        },
    ));
    let display = reactor.space_state.screens[1].display_uuid.clone();
    reactor.add_test_app(91);
    let place = |reactor: &mut Reactor, idx, space, frame, workspace| {
        let wid = WindowId::new(91, idx);
        reactor.add_test_window(wid, WindowServerId::new(910_000 + idx), Some(space), frame);
        reactor.send_layout_event(LayoutEvent::WindowAdded(space, wid));
        if workspace != 0 {
            reactor.handle_test_workspace_command(space, &LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(workspace),
                follow: false,
                window_id: Some(wid.idx.get()),
            });
        }
        wid
    };
    let windows = [
        place(&mut reactor, 1, a, left, 0),
        place(&mut reactor, 2, a, left, 0),
        place(&mut reactor, 3, a, left, 1),
        place(&mut reactor, 4, b, right, 0),
        place(&mut reactor, 5, b, right, 0),
        place(&mut reactor, 6, b, right, 2),
    ];
    let native = |reactor: &Reactor, space: Option<SpaceId>| {
        for wid in &windows {
            let wsid = reactor.test_window_server_id(*wid);
            window_server::set_window_spaces_override(wsid, space.map(|s| vec![s.get()]));
            window_server::set_window_ordered_in_override(wsid, space.map(|_| true));
        }
    };

    native(&reactor, Some(a));
    reactor.handle_loop_event(space_state_event_with(vec![left], vec![Some(a)], |s| {
        s.display_set_changed = true;
        s.membership_complete = true;
        for wid in &windows {
            s.active_window_spaces.insert(WindowServerId::new(910_000 + wid.idx.get()), a);
        }
    }));
    native(&reactor, None);
    between(&mut reactor, &windows, a);

    let back = &windows[3..];
    for wid in back {
        let wsid = reactor.test_window_server_id(*wid);
        window_server::set_window_spaces_override(wsid, Some(vec![returned.get()]));
        window_server::set_window_ordered_in_override(wsid, Some(true));
    }
    let mut screens = make_screen_snapshots(vec![left, right], vec![Some(a), Some(returned)]);
    screens[1].id = crate::sys::screen::ScreenId::new(99);
    screens[1].display_uuid = display;
    let mut snapshot = forwarded_space_state(screens);
    snapshot.display_set_changed = true;
    snapshot.membership_complete = true;
    snapshot.space_remaps.push((b, returned));
    for (index, wid) in windows.iter().enumerate() {
        let space = if index >= 3 { returned } else { a };
        snapshot
            .active_window_spaces
            .insert(WindowServerId::new(910_000 + wid.idx.get()), space);
    }
    reactor.handle_loop_event(Event::SpaceStateChanged(snapshot));
    native(&reactor, None);
    (reactor, windows, a, returned)
}

fn workspace_position(reactor: &mut Reactor, wid: WindowId) -> Option<(SpaceId, usize)> {
    let space = reactor.assigned_space_for_window_id(wid)?;
    let workspace = reactor.test_workspace_for_window(space, wid)?;
    let position = reactor.test_workspace_ids(space).iter().position(|id| *id == workspace)?;
    Some((space, position))
}

#[test]
fn unplugged_display_windows_land_on_matching_workspaces_and_return_to_them() {
    let mut on_unplug = Vec::new();
    let (mut reactor, windows, survivor, returned) =
        unplug_and_replug_second_display(|reactor, windows, _| {
            on_unplug = windows.iter().map(|wid| workspace_position(reactor, *wid)).collect();
        });
    // The unplug kept each window's workspace position on the surviving display.
    assert_eq!(on_unplug, vec![
        Some((survivor, 0)),
        Some((survivor, 0)),
        Some((survivor, 1)),
        Some((survivor, 0)),
        Some((survivor, 0)),
        Some((survivor, 2)),
    ]);
    // The return restored the replugged display's windows, including the hidden workspace.
    let positions: Vec<_> =
        windows.iter().map(|wid| workspace_position(&mut reactor, *wid)).collect();
    assert_eq!(positions, vec![
        Some((survivor, 0)),
        Some((survivor, 0)),
        Some((survivor, 1)),
        Some((returned, 0)),
        Some((returned, 0)),
        Some((returned, 2)),
    ]);
}

#[test]
fn a_placement_made_while_the_display_was_away_beats_the_remembered_position() {
    let (mut reactor, windows, survivor, returned) =
        unplug_and_replug_second_display(|reactor, windows, survivor| {
            // The user moves F, remembered at workspace 2, to workspace 1 while D2 is away.
            reactor.handle_test_workspace_command(
                survivor,
                &LayoutCommand::MoveWindowToWorkspace {
                    workspace: WorkspaceSelector::Index(1),
                    follow: false,
                    window_id: Some(windows[5].idx.get()),
                },
            );
            assert_eq!(workspace_position(reactor, windows[5]), Some((survivor, 1)));
        });
    let (space, position) = workspace_position(&mut reactor, windows[5]).unwrap();
    assert_eq!(space, returned);
    assert_ne!(
        position, 2,
        "the user's placement must not be undone by the remembered one"
    );
    assert_eq!(workspace_position(&mut reactor, windows[2]), Some((survivor, 1)));
}

#[test]
fn disconnect_does_not_erase_display_layout_memory() {
    let mut reactor = test_reactor_with_workspace_count(2);
    let (a, b, returned) = (SpaceId::new(901), SpaceId::new(902), SpaceId::new(903));
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 800.));
    let right = CGRect::new(CGPoint::new(1000., 0.), left.size);
    reactor.handle_loop_event(space_state_event_with(
        vec![left, right],
        vec![Some(a), Some(b)],
        |s| {
            s.display_set_changed = true;
            s.membership_complete = true;
        },
    ));
    let display = reactor.space_state.screens[1].display_uuid.clone();
    let wid = WindowId::new(91, 1);
    let wsid = WindowServerId::new(910_001);
    reactor.add_test_app(wid.pid);
    reactor.add_test_window(wid, wsid, Some(b), right);
    reactor.send_layout_event(LayoutEvent::WindowAdded(b, wid));
    let workspaces = reactor.test_workspace_ids(b);
    reactor.handle_test_workspace_command(b, &LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: true,
        window_id: Some(wid.idx.get()),
    });
    assert_eq!(reactor.test_workspace_for_window(b, wid), Some(workspaces[1]));
    assert_eq!(reactor.test_active_workspace_windows(b), vec![wid]);
    assert!(has_window_in_layout(&mut reactor, b, right, wid));
    let before = reactor.query_layout_state(Some(b.get()), None).unwrap().container_tree;
    assert!(
        before
            .children
            .iter()
            .flat_map(|column| &column.children)
            .any(|child| child.window_id.is_some())
    );
    window_server::set_window_spaces_override(wsid, Some(vec![b.get()]));
    window_server::set_window_ordered_in_override(wsid, Some(true));
    reactor.handle_loop_event(space_state_event_with(vec![left], vec![Some(a)], |s| {
        s.display_set_changed = true;
        s.membership_complete = true;
    }));
    assert_eq!(reactor.space_state.screens.len(), 1);
    assert_eq!(
        reactor.layout_manager.layout_engine.last_space_for_display_uuid(&display),
        Some(b)
    );
    assert_eq!(reactor.test_workspace_ids(b), workspaces);
    assert_eq!(reactor.test_workspace_for_window(b, wid), Some(workspaces[1]));
    let saved = reactor.layout_manager.layout_engine.serialize_to_string(&reactor.state.windows);
    let loaded = LayoutEngine::deserialize_from_str(&saved).unwrap();
    assert_eq!(loaded.last_space_for_display_uuid(&display), Some(b));

    let mut screens = make_screen_snapshots(vec![left, right], vec![Some(a), Some(returned)]);
    screens[1].id = crate::sys::screen::ScreenId::new(99);
    screens[1].display_uuid = display.clone();
    let mut snapshot = forwarded_space_state(screens);
    snapshot.display_set_changed = true;
    snapshot.membership_complete = true;
    snapshot.space_remaps.push((b, returned));
    snapshot.active_window_spaces.insert(wsid, returned);
    window_server::set_window_spaces_override(wsid, Some(vec![returned.get()]));
    reactor.handle_loop_event(Event::SpaceStateChanged(snapshot));
    window_server::set_window_spaces_override(wsid, None);
    window_server::set_window_ordered_in_override(wsid, None);
    assert_eq!(reactor.test_workspace_ids(returned), workspaces);
    assert_eq!(
        reactor.test_workspace_for_window(returned, wid),
        Some(workspaces[1])
    );
    assert_eq!(reactor.test_active_workspace_windows(returned), vec![wid]);
    assert_eq!(
        reactor.query_layout_state(Some(returned.get()), None).unwrap().container_tree,
        before
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.last_space_for_display_uuid(&display),
        Some(returned)
    );
}

// Ported from rift-plus's display-attach stack regression: accepted native
// membership really moves all four windows away and then returns them.
#[test]
fn authoritative_display_membership_round_trip_preserves_ordered_column() {
    fn columns(node: &wm_protocol::ContainerTreeNode) -> Vec<(wm_protocol::LayoutKind, Vec<u32>)> {
        let mut result = Vec::new();
        if let Some(kind) = node.layout_kind
            && node.role.as_deref() == Some("column")
        {
            let windows: Vec<_> = node
                .children
                .iter()
                .filter_map(|child| child.window_id)
                .map(|wid| wid.idx)
                .collect();
            if !windows.is_empty() {
                result.push((kind, windows));
            }
        }
        for child in &node.children {
            result.extend(columns(child));
        }
        result
    }
    for case in [
        "native fullscreen",
        "all",
        "partial",
        "closed",
        "new member",
        "resized",
        "native resize",
        "focus navigation",
        "survivor focus",
        "workspace navigation",
    ] {
        let (mut apps, mut reactor) = test_context();
        let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
        let right = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(2560., 1440.));
        let (origin, destination) = (SpaceId::new(1), SpaceId::new(2));
        apps.make_app_and_settle_on_screen(&mut reactor, left, origin, 91, make_windows(4));

        apps.simulate_until_quiet(&mut reactor);
        let engine = &mut reactor.layout_manager.layout_engine;
        let (workspace, layout) = engine.workspaces().active_layout_for_space(origin).unwrap();
        for idx in 2..=4 {
            assert!(
                engine.workspaces_mut()[workspace].layout_system.apply_target_drop(
                    layout,
                    WindowId::new(91, idx),
                    WindowId::new(91, 1),
                    crate::layout_engine::WindowDropAction::Stack,
                )
            );
        }
        reactor.update_layout_or_warn(false, false, Some(origin));
        apps.simulate_until_quiet(&mut reactor);
        let before_tree =
            reactor.query_layout_state(Some(origin.get()), None).unwrap().container_tree;
        let before = columns(&before_tree);
        assert_eq!(before.len(), 1);
        assert_eq!(
            before[0].1.len(),
            4,
            "fixture must contain all four ordered column members"
        );
        if case == "native fullscreen" {
            let wid = WindowId::new(91, 1);
            let wsid = reactor.test_window_server_id(wid);
            let fullscreen = SpaceId::new(0x400000001);
            window_server_appeared(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
            assert!(!has_window_in_layout(&mut reactor, origin, left, wid));
            window_server_appeared(&mut reactor, wsid, origin, SpaceEventKind::User);
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(
                reactor.query_layout_state(Some(origin.get()), None).unwrap().container_tree,
                before_tree,
                "native fullscreen must restore its original slot"
            );
            continue;
        }
        let mut windows: Vec<_> = (1..=4).map(|idx| WindowId::new(91, idx)).collect();
        let departing: Vec<_> = windows
            .iter()
            .copied()
            .filter(|wid| match case {
                "partial" | "native resize" => wid.idx.get() != 1,
                "survivor focus" => wid.idx.get() > 2,
                _ => true,
            })
            .collect();
        let mut survivor_focus = None;
        for returning in [false, true] {
            if returning && case == "focus navigation" {
                reactor.handle_test_layout_command(LayoutCommand::NextWindow);
            }
            if returning && case == "workspace navigation" {
                reactor.handle_test_workspace_command(
                    destination,
                    &LayoutCommand::SwitchToWorkspace(0),
                );
            }
            if returning && case == "native resize" {
                let wid = windows[0];
                let old = reactor.state.windows.window(wid).unwrap().frame_monotonic;
                let new = CGRect::new(
                    old.origin,
                    CGSize::new(old.size.width - 100., old.size.height - 50.),
                );
                reactor.handle_loop_event(Event::WindowFrameChanged(
                    wid,
                    new,
                    None,
                    Requested(false),
                    Some(MouseState::Up),
                ));
                assert!(!reactor.is_in_drag());
            }
            if returning && case == "closed" {
                let closed = windows.pop().unwrap();
                reactor
                    .handle_loop_event(Event::WindowClosed(reactor.test_window_server_id(closed)));
                assert!(reactor.state.windows.window(closed).is_none());
                apps.windows.remove(&closed);
            }
            if returning && case == "new member" {
                let wid = WindowId::new(91, 5);
                let wsid = WindowServerId::new(910_005);
                reactor.add_test_window(wid, wsid, Some(origin), left);
                apps.windows.insert(wid, TestWindowState {
                    frame: left,
                    ..Default::default()
                });
                reactor.send_layout_event(LayoutEvent::WindowAdded(origin, wid));
                windows.push(wid);
            }
            let mut frame = left;
            if returning && case == "resized" {
                frame.size = CGSize::new(1200., 800.);
            }
            let mut snapshot =
                forwarded_space_state(make_screen_snapshots(vec![frame, right], vec![
                    Some(origin),
                    Some(destination),
                ]));
            snapshot.display_set_changed = !returning;
            snapshot.should_force_refresh_layout = true;
            snapshot.membership_complete = true;
            for &wid in &windows {
                let shown = if returning || !departing.contains(&wid) {
                    origin
                } else {
                    destination
                };
                let wsid = reactor.test_window_server_id(wid);
                window_server::set_window_spaces_override(wsid, Some(vec![shown.get()]));
                snapshot.active_window_spaces.insert(wsid, shown);
            }
            let repeated = (case == "survivor focus" && !returning).then(|| snapshot.clone());
            reactor.handle_loop_event(Event::SpaceStateChanged(snapshot));
            apps.simulate_until_quiet(&mut reactor);
            for &wid in &windows {
                window_server::set_window_spaces_override(reactor.test_window_server_id(wid), None);
                let shown = if returning || !departing.contains(&wid) {
                    origin
                } else {
                    destination
                };
                assert_eq!(reactor.assigned_space_for_window_id(wid), Some(shown), "{case}");
            }
            if let Some(mut repeated) = repeated {
                reactor.handle_event(Event::ActiveDisplayChanged {
                    menu_bar_space: Some(origin),
                    command_space: Some(origin),
                });
                reactor.handle_event(Event::WindowServerFocusChanged(windows[0], origin));
                reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Down));
                apps.simulate_until_quiet(&mut reactor);
                survivor_focus = reactor.layout_manager.layout_engine.selected_window(origin);
                assert_eq!(
                    survivor_focus,
                    Some(windows[1]),
                    "navigation must actually select the other surviving member"
                );
                let navigated =
                    reactor.query_layout_state(Some(origin.get()), None).unwrap().container_tree;
                for (&wsid, &space) in &repeated.active_window_spaces {
                    window_server::set_window_spaces_override(wsid, Some(vec![space.get()]));
                }
                repeated.display_set_changed = false;
                reactor.handle_loop_event(Event::SpaceStateChanged(repeated));
                apps.simulate_until_quiet(&mut reactor);
                for &wid in &windows {
                    window_server::set_window_spaces_override(
                        reactor.test_window_server_id(wid),
                        None,
                    );
                }
                assert_eq!(
                    reactor.query_layout_state(Some(origin.get()), None).unwrap().container_tree,
                    navigated,
                    "unchanged forced inventory must preserve the surviving members' selected tree"
                );
            }
            if !returning && !matches!(case, "partial" | "native resize" | "survivor focus") {
                assert!(
                    columns(
                        &reactor
                            .query_layout_state(Some(origin.get()), None)
                            .unwrap()
                            .container_tree
                    )
                    .is_empty(),
                    "all windows must actually leave the original column"
                );
            }
        }
        let tree = reactor.query_layout_state(Some(origin.get()), None).unwrap().container_tree;
        if case == "survivor focus" {
            assert_eq!(
                reactor.layout_manager.layout_engine.selected_window(origin),
                survivor_focus,
                "real returns must preserve the user's surviving selection"
            );
        }
        if matches!(
            case,
            "all" | "partial" | "native resize" | "focus navigation" | "workspace navigation"
        ) {
            assert_eq!(
                tree, before_tree,
                "tree, weights, selection and node identities: {case}"
            );
        }
        {
            let after = columns(&tree);
            assert_eq!(after.len(), if case == "new member" { 2 } else { 1 }, "{case}");
            assert_eq!(after[0].0, before[0].0, "{case}");
            let expected: Vec<_> = before[0]
                .1
                .iter()
                .copied()
                .filter(|idx| case != "closed" || *idx != 4)
                .collect();
            assert_eq!(
                after[0]
                    .1
                    .iter()
                    .copied()
                    .filter(|idx| case != "new member" || *idx != 5)
                    .collect::<Vec<_>>(),
                expected,
                "{case}"
            );
            assert_eq!(
                after.iter().map(|column| column.1.len()).sum::<usize>(),
                windows.len(),
                "no missing or ghost members: {case}"
            );
            assert_eq!(
                reactor.test_active_workspace_windows(origin).len(),
                windows.len(),
                "{case}"
            );
            if case == "resized" {
                assert_eq!(tree.frame.size, wm_protocol::Size { width: 1200., height: 800. });
            }
        }
    }
}

#[test]
fn simultaneous_display_membership_swap_preserves_both_original_layouts() {
    fn has_four_member_column(node: &wm_protocol::ContainerTreeNode) -> bool {
        node.role.as_deref() == Some("column")
            && node.children.iter().filter(|child| child.window_id.is_some()).count() == 4
            || node.children.iter().any(has_four_member_column)
    }
    let (mut apps, mut reactor) = test_context();
    let frames = [
        CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.)),
        CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1920., 1080.)),
    ];
    let spaces = [SpaceId::new(1), SpaceId::new(2)];
    reactor.handle_event(space_state_event(frames.to_vec(), spaces.map(Some).to_vec()));
    let groups = [
        (1..=4).map(|idx| WindowId::new(92, idx)).collect::<Vec<_>>(),
        (1..=4).map(|idx| WindowId::new(93, idx)).collect::<Vec<_>>(),
    ];
    for (side, windows) in groups.iter().enumerate() {
        for &wid in windows {
            let wsid = WindowServerId::new(wid.pid as u32 * 10_000 + wid.idx.get());
            window_server::set_window_spaces_override(wsid, Some(vec![spaces[side].get()]));
        }
        let mut infos = make_windows(windows.len());
        for info in &mut infos {
            info.frame.origin = frames[side].origin;
        }
        reactor.handle_events(apps.make_app_with_opts(
            windows[0].pid,
            infos,
            Some(windows[0]),
            false,
            true,
        ));
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_event(Event::ActiveDisplayChanged {
            menu_bar_space: Some(spaces[side]),
            command_space: Some(spaces[side]),
        });
        reactor.handle_event(Event::WindowServerFocusChanged(windows[0], spaces[side]));

        if side == 1 {
            reactor.handle_test_layout_command(LayoutCommand::NextWindow);
            reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: 0.1 });
        }
        let engine = &mut reactor.layout_manager.layout_engine;
        let (workspace, layout) =
            engine.workspaces().active_layout_for_space(spaces[side]).unwrap();
        for &wid in windows.iter().skip(1) {
            assert!(
                engine.workspaces_mut()[workspace].layout_system.apply_target_drop(
                    layout,
                    wid,
                    windows[0],
                    crate::layout_engine::WindowDropAction::Stack,
                )
            );
        }
        reactor.update_layout_or_warn(false, false, Some(spaces[side]));
        apps.simulate_until_quiet(&mut reactor);
        for &wid in windows {
            assert_eq!(reactor.assigned_space_for_window_id(wid), Some(spaces[side]));
        }
    }
    let before = spaces
        .map(|space| reactor.query_layout_state(Some(space.get()), None).unwrap().container_tree);
    assert!(
        before.iter().all(has_four_member_column),
        "both original layouts must contain a four-window column"
    );
    for returning in [false, true] {
        let mut snapshot = forwarded_space_state(make_screen_snapshots(
            frames.to_vec(),
            spaces.map(Some).to_vec(),
        ));
        snapshot.display_set_changed = !returning;
        snapshot.should_force_refresh_layout = true;
        snapshot.membership_complete = true;
        for (side, windows) in groups.iter().enumerate() {
            let target = spaces[if returning { side } else { 1 - side }];
            for &wid in windows {
                let wsid = reactor.test_window_server_id(wid);
                window_server::set_window_spaces_override(wsid, Some(vec![target.get()]));
                snapshot.active_window_spaces.insert(wsid, target);
            }
        }
        reactor.handle_loop_event(Event::SpaceStateChanged(snapshot));
        apps.simulate_until_quiet(&mut reactor);
        for (side, windows) in groups.iter().enumerate() {
            let target = spaces[if returning { side } else { 1 - side }];
            for &wid in windows {
                assert_eq!(reactor.assigned_space_for_window_id(wid), Some(target));
            }
            assert_eq!(reactor.test_active_workspace_windows(target).len(), 4);
        }
    }
    for (side, windows) in groups.iter().enumerate() {
        for &wid in windows {
            window_server::set_window_spaces_override(reactor.test_window_server_id(wid), None);
        }
        assert_eq!(
            reactor
                .query_layout_state(Some(spaces[side].get()), None)
                .unwrap()
                .container_tree,
            before[side],
            "both workspace trees, ordering, selection and weights must survive the full swap"
        );
    }
}

#[test]
fn rejected_config_preserves_live_graph_and_mode_migration_preserves_dormant_members() {
    let (_, mut reactor, a, b) = two_displays(Default::default());
    reactor.handle_event(space_state_event(vec![shared_left(), shared_right()], vec![
        Some(a),
        Some(SpaceId::new(3)),
    ]));
    let original = reactor.layout_manager.layout_engine.serialize_to_string(&reactor.state.windows);
    let mut invalid = reactor.config.clone();
    invalid.virtual_workspaces.default_workspace_count = 0;
    assert!(
        command_workflow::handle_config_updated(
            &mut reactor.config,
            &mut reactor.layout_manager,
            &mut reactor.drag_manager,
            invalid,
        )
        .is_err()
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.serialize_to_string(&reactor.state.windows),
        original
    );
    let mut invalid = reactor.config.clone();
    invalid.virtual_workspaces.workspace_names = vec!["Main".into(); 3];
    assert!(reactor.dispatch_workflow(Event::ConfigUpdated(invalid)).is_err());
    assert_eq!(
        reactor.layout_manager.layout_engine.serialize_to_string(&reactor.state.windows),
        original
    );
    let dormant = reactor.test_workspace_ids(b);
    let assignments: Vec<_> = reactor.state.windows.iter_workspace_assignments().collect();
    for mode in [
        crate::common::config::WorkspaceMode::Global,
        crate::common::config::WorkspaceMode::PerDisplay,
    ] {
        let mut config = reactor.config.clone();
        config.virtual_workspaces.mode = mode;
        reactor.handle_event(Event::ConfigUpdated(config));
        assert_eq!(reactor.test_workspace_ids(b), dormant);
        let workspaces = reactor.layout_manager.layout_engine.workspaces();
        if mode == crate::common::config::WorkspaceMode::Global {
            let names: HashSet<_> = workspaces.catalog().map(|id| &workspaces[id].name).collect();
            assert_eq!(names.len(), workspaces.catalog().count());
        }
        assert_eq!(
            reactor.state.windows.iter_workspace_assignments().collect::<Vec<_>>(),
            assignments
        );
    }
}

#[test]
fn shared_display_departure_restores_only_the_recorded_native_context() {
    let (_, mut reactor, a, b) = two_displays(shared_settings());
    let id = reactor.test_workspace_ids(b)[0];
    let other = SpaceId::new(3);
    let screens =
        |right| space_state_event(vec![shared_left(), shared_right()], vec![Some(a), Some(right)]);
    reactor.handle_event(screens(other));
    let dormant = reactor.test_workspace_ids(other);
    reactor.handle_event(screens(b));
    reactor.handle_event(space_state_event(vec![shared_left()], vec![Some(a)]));
    assert_eq!(reactor.layout_manager.layout_engine.workspaces()[id].space, a);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().workspace_ids(other),
        dormant
    );
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(other)],
        |s| {
            s.display_space_ids.insert("test-display-1".into(), vec![b, other]);
        },
    ));
    assert_eq!(reactor.layout_manager.layout_engine.workspaces()[id].space, a);
    reactor.handle_event(screens(b));
    assert_eq!(reactor.layout_manager.layout_engine.workspaces()[id].space, b);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(b),
        Some(id)
    );
}

#[test]
fn shared_window_transfer_keeps_logical_target_through_stale_native_membership() {
    let (_, mut reactor, a, b) = two_displays(shared_settings());
    let window = WindowId::new(1, 1);
    let wsid = reactor.test_window_server_id(window);
    let target = reactor.test_workspace_ids(b)[0];
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(2),
        follow: false,
        window_id: Some(1),
    });
    // Incomplete evidence at the target and complete evidence at the old Space
    // must both preserve the logical move and its unconfirmed native intent.
    for (complete, observed) in [(false, b), (true, a), (true, b)] {
        reactor.handle_event(space_state_event_with(
            vec![shared_left(), shared_right()],
            vec![Some(a), Some(b)],
            |s| {
                s.membership_complete = complete;
                s.active_window_spaces.insert(wsid, observed);
            },
        ));
        assert_eq!(reactor.state.windows.workspace_for_window(window), Some(target));
        assert_eq!(
            reactor.state.windows.record(window).unwrap().pending_transfer().is_none(),
            complete && observed == b
        );
    }
}

/// Shared fixture: four workspaces, workspace 0 (two windows) moved to the right display.
fn shared_two_display_fixture() -> (
    Apps,
    Reactor,
    Vec<crate::model::VirtualWorkspaceId>,
    [WindowServerId; 2],
) {
    let (mut apps, mut reactor, _, _) = two_displays(shared_settings());
    make_active_app(&mut apps, &mut reactor, 2, make_windows(1), None);
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWorkspaceToDisplay {
            selector: DisplaySelector::Index(1),
            wrap_around: false,
        },
    )));
    apps.simulate_until_quiet(&mut reactor);
    let ids = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
    let wsids = [1, 2].map(|pid| reactor.test_window_server_id(WindowId::new(pid, 1)));
    (apps, reactor, ids, wsids)
}

fn shared_left() -> CGRect { CGRect::new(CGPoint::ZERO, CGSize::new(1000., 900.)) }
fn shared_right() -> CGRect { CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1600., 1000.)) }

#[test]
fn retrying_native_transfer_does_not_reveal_an_inactive_virtual_workspace() {
    let (a, b) = (SpaceId::new(1), SpaceId::new(2));
    let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(2));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(b),
        Some(ids[2])
    );
    for window in [WindowId::new(1, 1), WindowId::new(2, 1)] {
        assert!(!shared_right().contains(apps.windows[&window].frame.mid()));
    }
    // The second accepted snapshot changes only command-display context and
    // normally requests no arrangement; a retry still must restore parking.
    for _ in 0..2 {
        reactor.handle_event(space_state_event_with(
            vec![shared_left(), shared_right()],
            vec![Some(a), Some(b)],
            |state| {
                state.membership_complete = true;
                for wsid in wsids {
                    state.active_window_spaces.insert(wsid, a);
                }
            },
        ));
        apps.simulate_until_quiet(&mut reactor);
    }
    for window in [WindowId::new(1, 1), WindowId::new(2, 1)] {
        assert!(
            !shared_right().contains(apps.windows[&window].frame.mid()),
            "retry revealed {window:?} from the inactive workspace"
        );
        assert_eq!(reactor.state.windows.workspace_for_window(window), Some(ids[0]));
    }
}

#[test]
fn shared_destroyed_desktop_evacuates_even_when_its_display_stays_connected() {
    let (a, b, replacement) = (SpaceId::new(1), SpaceId::new(2), SpaceId::new(3));
    let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
    let mut config = reactor.config.clone();
    config.virtual_workspaces.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Index(2),
        layout: None,
        display: Some(vec!["test-display-1".into()]),
    }];
    reactor.handle_event(Event::ConfigUpdated(config));
    let mut survivor = reactor.space_state.screens[1].clone();
    // Clamshell transition from the log: the LG stays connected but borrows the
    // built-in desktop, and its original native desktop is destroyed.
    survivor.space = Some(a);
    survivor.frame.origin = CGPoint::ZERO;
    let mut snapshot = forwarded_space_state(vec![survivor.clone()]);
    snapshot.display_set_changed = true;
    snapshot.should_force_refresh_layout = true;
    snapshot.membership_complete = true;
    snapshot.destroyed_spaces.insert(b);
    snapshot.active_window_spaces.extend(wsids.map(|wsid| (wsid, a)));
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    apps.simulate_until_quiet(&mut reactor);
    let workspaces = reactor.layout_manager.layout_engine.workspaces();
    for &id in &ids {
        assert_eq!(
            workspaces[id].space, a,
            "no workspace may remain on a destroyed desktop"
        );
    }
    for window in [WindowId::new(1, 1), WindowId::new(2, 1)] {
        assert_eq!(reactor.state.windows.workspace_for_window(window), Some(ids[0]));
    }
    assert_eq!(workspaces[ids[0]].home_space, Some(b));

    // A later accepted sample identifies the external display's replacement.
    survivor.space = Some(replacement);
    let mut snapshot = forwarded_space_state(vec![survivor]);
    snapshot.display_space_ids.insert("test-display-0".into(), vec![a]);
    snapshot.space_remaps.push((b, replacement));
    snapshot.should_force_refresh_layout = true;
    snapshot.membership_complete = true;
    snapshot.active_window_spaces.extend(wsids.map(|wsid| (wsid, replacement)));
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    apps.simulate_until_quiet(&mut reactor);
    let workspaces = reactor.layout_manager.layout_engine.workspaces();
    for &id in &[ids[0], ids[2], ids[3]] {
        assert_eq!(
            workspaces[id].space, replacement,
            "{id:?} returns to its home display"
        );
    }
    assert_eq!(workspaces.active_workspace(replacement), Some(ids[0]));
    assert_eq!(
        workspaces[ids[1]].space, a,
        "the built-in desktop is dormant, not destroyed"
    );
    assert_eq!(workspaces.catalog().count(), 4);
    for window in [WindowId::new(1, 1), WindowId::new(2, 1)] {
        assert_eq!(reactor.state.windows.workspace_for_window(window), Some(ids[0]));
    }
}

#[test]
fn shared_display_returning_on_new_desktop_restores_its_workspaces() {
    let (a, b, b_new) = (SpaceId::new(1), SpaceId::new(2), SpaceId::new(3));
    let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
    reactor.handle_event(space_state_event_with(vec![], vec![], |s| {
        s.display_set_changed = true;
        s.membership_complete = true;
    }));
    reactor.handle_event(space_state_event_with(vec![shared_left()], vec![Some(a)], |s| {
        s.display_set_changed = true;
        s.membership_complete = true;
        // macOS migrates the lost display's desktop onto the remaining display.
        s.display_space_ids.insert("test-display-0".into(), vec![a, b]);
        for wsid in wsids {
            s.active_window_spaces.insert(wsid, a);
        }
    }));
    apps.simulate_until_quiet(&mut reactor);
    // The old desktop stays on the built-in display; the external returns on a new one.
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(b_new)],
        |s| {
            s.display_set_changed = true;
            s.membership_complete = true;
            s.display_space_ids.insert("test-display-0".into(), vec![a, b]);
            for wsid in wsids {
                s.active_window_spaces.insert(wsid, a);
            }
        },
    ));
    apps.simulate_until_quiet(&mut reactor);
    let ws = reactor.layout_manager.layout_engine.workspaces();
    for &id in [ids[0], ids[2], ids[3]].iter() {
        assert_eq!(ws[id].space, b_new);
    }
    assert_eq!(
        ws.active_workspace(b_new),
        Some(ids[0]),
        "shows what it showed before"
    );
    assert_eq!(ws.active_workspace(a), Some(ids[1]));
    assert_eq!(
        ws.catalog().count(),
        4,
        "no workspace is created for the new desktop"
    );
    for window in [WindowId::new(1, 1), WindowId::new(2, 1)] {
        let frame = reactor.state.windows.window(window).unwrap().frame_monotonic;
        assert!(
            shared_right().contains(frame.mid()),
            "{window:?} returns to the display"
        );
    }
}

#[test]
fn workspace_commands_follow_workspace_mode() {
    use crate::common::config::WorkspaceMode::{Global, PerDisplay};
    for mode in [Global, PerDisplay] {
        let mut settings = shared_settings();
        settings.mode = mode;
        settings.default_workspace_count = if mode == Global { 4 } else { 2 };
        let (_, mut reactor, a, b) = two_displays(settings);
        let ids: Vec<_> = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
        reactor
            .layout_manager
            .layout_engine
            .workspaces_mut()
            .set_active_workspace(a, ids[1]);
        reactor.space_state.command_space = Some(a);
        let outcome = reactor.dispatch_test_layout_command(LayoutCommand::NextWorkspace(None));
        if mode == Global {
            assert_eq!(outcome.display_switch_warp, Some(b));
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace(a),
                Some(ids[1])
            );
        } else {
            assert_eq!(outcome.display_switch_warp, None);
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace(a),
                Some(ids[0])
            );
        }
        reactor.space_state.command_space = Some(b);
        let outcome = reactor.dispatch_test_layout_command(LayoutCommand::PrevWorkspace(None));
        if mode == Global {
            assert_eq!(outcome.display_switch_warp, Some(a));
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace(b),
                Some(ids[2])
            );
        } else {
            assert_eq!(outcome.display_switch_warp, None);
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace(b),
                Some(ids[3])
            );
        }
    }
}

#[test]
fn shared_history_navigation_never_targets_a_dormant_native_space() {
    let (a1, a2, b1) = (SpaceId::new(1), SpaceId::new(3), SpaceId::new(2));
    let (_, mut reactor, ids, _) = shared_two_display_fixture();
    reactor
        .layout_manager
        .layout_engine
        .workspaces_mut()
        .settings
        .workspace_auto_back_and_forth = true;
    let screens =
        |a| space_state_event(vec![shared_left(), shared_right()], vec![Some(a), Some(b1)]);
    reactor.space_state.command_space = Some(a1);
    reactor.dispatch_test_layout_command(LayoutCommand::SwitchToWorkspace(3));
    let workspaces = |r: &Reactor| r.layout_manager.layout_engine.workspaces().active_workspace(b1);
    assert_eq!(workspaces(&reactor), Some(ids[3]));
    reactor.handle_event(screens(a2));
    reactor.space_state.command_space = Some(b1);
    for command in [
        LayoutCommand::SwitchToLastWorkspace,
        LayoutCommand::SwitchToWorkspace(3),
    ] {
        let outcome = reactor.dispatch_test_layout_command(command);
        assert!(outcome.display_switch_warp.is_none() && outcome.layout_responses.is_empty());
        assert_eq!(workspaces(&reactor), Some(ids[3]));
    }
    reactor.handle_event(screens(a1));
    reactor.space_state.command_space = Some(b1);
    let outcome = reactor.dispatch_test_layout_command(LayoutCommand::SwitchToLastWorkspace);
    assert_eq!(
        outcome.display_switch_warp,
        Some(a1),
        "retained history works again"
    );
}

#[test]
fn shared_fullscreen_exit_needs_native_evidence_and_follows_its_workspace() {
    let (a, a2, b) = (SpaceId::new(1), SpaceId::new(3), SpaceId::new(2));
    let fullscreen = SpaceId::new(0x400000000 + b.get());
    let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
    let window = WindowId::new(1, 1);
    let snapshot = |a, b, fs: bool, visible: &[(WindowServerId, SpaceId)]| {
        space_state_event_with(vec![shared_left(), shared_right()], vec![a, b], |state| {
            state.membership_complete = true;
            state.fullscreen_spaces.extend(fs.then_some(fullscreen));
            state.active_window_spaces.extend(visible.iter().copied());
        })
    };
    let pending = |r: &Reactor| r.state.windows.record(window).unwrap().pending_transfer().unwrap();
    let on_right = |apps: &Apps| shared_right().contains(apps.windows[&window].frame.mid());
    window_server_appeared(&mut reactor, wsids[0], fullscreen, SpaceEventKind::Fullscreen);
    reactor.handle_event(snapshot(Some(a), None, true, &[]));
    // A pin moves the workspace to the laptop while its member is fullscreen.
    let mut config = reactor.config.clone();
    config.virtual_workspaces.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Index(0),
        layout: None,
        display: Some(vec!["test-display-0".into()]),
    }];
    reactor.handle_event(Event::ConfigUpdated(config));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces()[ids[0]].space,
        a
    );
    assert_eq!(
        pending(&reactor).status,
        crate::model::window_store::TransferStatus::Unavailable
    );
    assert!(on_right(&apps), "no frame write reaches a fullscreen window");
    reactor.handle_event(snapshot(Some(a2), Some(b), false, &[]));
    assert!(reactor.state.windows.is_window_native_fullscreen_suspended(window));
    // Exit while the owner is dormant: membership kept, placement deferred.
    reactor.handle_event(snapshot(Some(a2), Some(b), false, &[(wsids[0], b)]));
    window_server_destroyed(&mut reactor, wsids[0], fullscreen, SpaceEventKind::Fullscreen);
    apps.simulate_until_quiet(&mut reactor);
    assert!(reactor.state.windows.native_fullscreen_record_for_window(window).is_none());
    assert_eq!(reactor.state.windows.workspace_for_window(window), Some(ids[0]));
    assert_eq!(pending(&reactor).requested_space, a);
    assert!(on_right(&apps));
    // The owner returns: the same transfer resumes onto the laptop.
    reactor.handle_event(snapshot(Some(a), Some(b), false, &[(wsids[0], b)]));
    reactor.space_state.command_space = Some(a);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    let expected = test_layout(&mut reactor, a, shared_left())
        .into_iter()
        .find(|(wid, _)| *wid == window)
        .unwrap()
        .1;
    assert!(apps.windows[&window].frame.same_as(expected));
    assert!(!shared_right().contains(apps.windows[&window].frame.mid()));
}

#[test]
fn another_displays_space_changes_never_move_workspaces_around_a_fullscreen_display() {
    let (a, a2, b) = (SpaceId::new(1), SpaceId::new(3), SpaceId::new(2));
    let fullscreen = SpaceId::new(0x400000000 + b.get());
    let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
    let [first, second] = [1, 2].map(|pid| WindowId::new(pid, 1));
    let model = |r: &Reactor| {
        let store = r.layout_manager.layout_engine.workspaces();
        let owners: Vec<_> = store.catalog().map(|id| (id, store[id].space)).collect();
        (
            owners,
            [first, second].map(|w| r.state.windows.workspace_for_window(w)),
        )
    };
    let before = model(&reactor);
    let snapshot =
        |screens: Vec<CGRect>, spaces, fs: bool, visible: &[(WindowServerId, SpaceId)]| {
            space_state_event_with(screens, spaces, |state| {
                state.membership_complete = true;
                state.fullscreen_spaces.extend(fs.then_some(fullscreen));
                state.display_space_ids.insert("test-display-0".into(), vec![a, a2]);
                state.display_space_ids.insert("test-display-1".into(), vec![b]);
                state.active_window_spaces.extend(visible.iter().copied());
            })
        };
    let both = || vec![shared_left(), shared_right()];
    window_server_appeared(&mut reactor, wsids[1], fullscreen, SpaceEventKind::Fullscreen);
    reactor.handle_event(snapshot(both(), vec![Some(a), None], true, &[]));
    apps.simulate_until_quiet(&mut reactor);
    let parked = apps.windows[&first].frame;
    // Left switches desktops, departs and returns while right stays fullscreen.
    for event in [
        snapshot(both(), vec![Some(a2), None], true, &[]),
        snapshot(vec![shared_right()], vec![None], true, &[]),
        snapshot(both(), vec![Some(a), None], true, &[]),
        snapshot(both(), vec![Some(a2), None], true, &[]),
    ] {
        reactor.handle_event(event);
        apps.simulate_until_quiet(&mut reactor);
        let current = model(&reactor);
        assert_eq!(&current.0[..before.0.len()], &before.0);
        assert_eq!(current.1, before.1);
        assert!(reactor.state.windows.is_window_native_fullscreen_suspended(second));
        assert_eq!(apps.windows[&first].frame, parked);
    }
    // Right exits while left shows another desktop; nothing else changes.
    reactor.handle_event(snapshot(both(), vec![Some(a2), Some(b)], false, &[
        (wsids[0], b),
        (wsids[1], b),
    ]));
    apps.simulate_until_quiet(&mut reactor);
    let current = model(&reactor);
    assert_eq!(&current.0[..before.0.len()], &before.0);
    assert_eq!(current.1, before.1);
    assert!(reactor.state.windows.native_fullscreen_record_for_window(second).is_none());
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces()[ids[0]].space,
        b
    );
    for window in [first, second] {
        assert!(has_window_in_layout(&mut reactor, b, shared_right(), window));
        assert!(shared_right().contains(apps.windows[&window].frame.mid()));
    }
}

#[test]
fn fullscreen_omission_is_inconclusive_and_completed_exits_do_not_resuspend() {
    for exit_by_membership in [false, true] {
        let (mut reactor, window, wsid, user, _, screen) = reactor_with_window_on_space1();
        let fullscreen = SpaceId::new(0x400000000 + user.get());
        let workspace = reactor.state.windows.workspace_for_window(window);
        window_server_appeared(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
        // Listing on a user Space while the fullscreen Space still exists is transitional.
        for (complete, returned) in [(false, true), (true, false), (true, true)] {
            reactor.handle_event(space_state_event_with(vec![screen], vec![Some(user)], |s| {
                s.membership_complete = complete;
                s.active_window_spaces.clear();
                if returned {
                    s.active_window_spaces.insert(wsid, user);
                    s.fullscreen_spaces.insert(fullscreen);
                }
            }));
            assert!(reactor.state.windows.is_window_native_fullscreen_suspended(window));
            assert!(!has_window_in_layout(&mut reactor, user, screen, window));
        }
        reactor.handle_event(space_state_event_with(vec![screen], vec![Some(user)], |s| {
            s.membership_complete = true;
            s.active_window_spaces.clear();
            if exit_by_membership {
                s.active_window_spaces.insert(wsid, user);
            } else {
                s.destroyed_spaces.insert(fullscreen);
            }
        }));
        assert!(reactor.state.windows.native_fullscreen_record_for_window(window).is_none());
        assert_eq!(reactor.state.windows.workspace_for_window(window), workspace);
        reactor.state.windows.set_window_server_space(wsid, Some(fullscreen));
        reactor.state.windows.mark_window_hidden(wsid);
        window_server_destroyed(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
        assert!(reactor.state.windows.native_fullscreen_record_for_window(window).is_none());
        assert!(has_window_in_layout(&mut reactor, user, screen, window));
        let next = SpaceId::new(fullscreen.get() + 10);
        window_server_appeared(&mut reactor, wsid, next, SpaceEventKind::Fullscreen);
        window_server_destroyed(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
        assert_eq!(
            reactor
                .state
                .windows
                .native_fullscreen_record_for_window(window)
                .unwrap()
                .fullscreen_space,
            next
        );
    }
}

#[test]
fn fullscreen_exit_waits_for_ax_identity_without_losing_workspace() {
    let (mut reactor, window, wsid, user, _, screen) = reactor_with_window_on_space1();
    let fullscreen = SpaceId::new(0x400000000 + user.get());
    let workspace = reactor.state.windows.workspace_for_window(window).unwrap();
    let info = reactor.state.windows.window(window).unwrap().info.clone();
    window_server_appeared(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
    let outcome = window_workflow::handle_window_destroyed(
        &mut reactor.state,
        &reactor.transaction_manager,
        &mut reactor.drag_manager,
        window_workflow::WindowDestroyedPayload { window },
    );
    reactor.apply_event_outcome(outcome);
    reactor.handle_event(space_state_event_with(vec![screen], vec![Some(user)], |state| {
        state.active_window_spaces.insert(wsid, user);
        state.membership_complete = true;
    }));
    assert_eq!(
        reactor.state.windows.workspace_for_window(window),
        Some(workspace)
    );
    assert!(reactor.state.windows.native_fullscreen_record_for_window(window).is_some());
    assert!(!has_window_in_layout(&mut reactor, user, screen, window));
    // A duplicate appearance of the exiting Space cannot roll recovery back
    // while AX admission is still unavailable.
    window_server_appeared(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
    // The surviving WindowServer identity binds a replacement AX identity.
    let replacement = WindowId::new(window.pid, 99);
    reactor.discover_test_windows(window.pid, vec![(replacement, info)], vec![replacement]);
    assert!(reactor.state.windows.native_fullscreen_record_for_window(replacement).is_none());
    assert_eq!(
        reactor.state.windows.workspace_for_window(replacement),
        Some(workspace)
    );
    assert!(has_window_in_layout(&mut reactor, user, screen, replacement));
    assert!(!has_window_in_layout(&mut reactor, user, screen, window));
}

#[test]
fn transfer_exhaustion_preserves_written_geometry_and_accepts_later_membership() {
    let (mut reactor, window, wsid, _, target, _) = reactor_with_window_on_space1();
    let stale = reactor.state.windows.window(window).unwrap().frame_monotonic;
    let written = CGRect::new(CGPoint::new(1300., 200.), CGSize::new(700., 500.));
    reactor.state.windows.window_mut(window).unwrap().frame_monotonic = written;
    reactor.track_test_window_server_info(wsid, window.pid, stale);
    let store = &mut reactor.state.windows;
    store.request_transfer(window, Some(written), target, true);
    let generation = store.record(window).unwrap().pending_transfer().unwrap().generation;
    for revision in [11, 12, 13] {
        store.advance_transfer(window, revision, true);
    }
    assert_eq!(store.record(window).unwrap().frame(), Some(written));
    assert_eq!(
        store.record(window).unwrap().pending_transfer().unwrap().status,
        crate::model::window_store::TransferStatus::Deferred
    );
    assert!(!store.confirm_transfer(window, generation, 14, None));
    assert!(store.confirm_transfer(window, generation, 14, Some(target)));
    assert_eq!(store.record(window).unwrap().frame(), Some(written));
}

#[test]
fn startup_discovers_fullscreen_without_an_entry_notification() {
    let mut reactor = test_reactor();
    let user = SpaceId::new(1);
    let fullscreen = SpaceId::new(0x400000001);
    let window = WindowId::new(61, 1);
    let wsid = WindowServerId::new(610001);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let frame = CGRect::new(CGPoint::new(50., 50.), CGSize::new(900., 700.));
    reactor.handle_event(space_state_event_with(vec![screen], vec![Some(user)], |state| {
        state.fullscreen_spaces.insert(fullscreen);
    }));
    reactor.add_test_app(window.pid);
    reactor.track_test_window_server_info(wsid, window.pid, frame);
    let info = make_window_info(frame, Some(wsid), "Already Fullscreen", None);
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![fullscreen.get()]));
    reactor.discover_test_windows(window.pid, vec![(window, info.clone())], vec![window]);
    assert!(reactor.state.windows.is_window_native_fullscreen_suspended(window));
    assert!(!has_window_in_layout(&mut reactor, user, screen, window));
    // The membership query can be transitional; a user Space alongside a
    // fullscreen Space in the same response is not an unambiguous return.
    crate::sys::window_server::set_window_spaces_override(
        wsid,
        Some(vec![fullscreen.get(), user.get()]),
    );
    reactor.discover_test_windows(window.pid, vec![(window, info.clone())], vec![window]);
    assert!(reactor.state.windows.is_window_native_fullscreen_suspended(window));
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![user.get()]));
    reactor.discover_test_windows(window.pid, vec![(window, info)], vec![window]);
    assert!(reactor.state.windows.native_fullscreen_record_for_window(window).is_none());
    assert!(has_window_in_layout(&mut reactor, user, screen, window));
    crate::sys::window_server::set_window_spaces_override(wsid, None);
}

#[test]
fn fullscreen_space_replacement_during_churn_keeps_geometry_suspended() {
    // A transitional listing on the user Space does not outweigh a live replacement.
    for listed in [false, true] {
        let (mut reactor, window, wsid, user, _, screen) = reactor_with_window_on_space1();
        let old = SpaceId::new(0x400000001);
        let new = SpaceId::new(0x400000002);
        let workspace = reactor.state.windows.workspace_for_window(window);
        window_server_appeared(&mut reactor, wsid, old, SpaceEventKind::Fullscreen);
        crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![new.get()]));
        reactor.handle_event(space_state_event_with(vec![screen], vec![Some(user)], |state| {
            state.fullscreen_spaces.insert(new);
            state.destroyed_spaces.insert(old);
            state.active_window_spaces.clear();
            if listed {
                state.membership_complete = true;
                state.active_window_spaces.insert(wsid, user);
            }
        }));
        let record = reactor.state.windows.native_fullscreen_record_for_window(window).unwrap();
        assert_eq!(record.fullscreen_space, new);
        assert_eq!(reactor.state.windows.workspace_for_window(window), workspace);
        assert!(!has_window_in_layout(&mut reactor, user, screen, window));
        crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![user.get()]));
        window_server_appeared(&mut reactor, wsid, user, SpaceEventKind::User);
        assert!(reactor.state.windows.native_fullscreen_record_for_window(window).is_none());
        assert!(has_window_in_layout(&mut reactor, user, screen, window));
        crate::sys::window_server::set_window_spaces_override(wsid, None);
    }
}

fn two_displays(
    settings: crate::common::config::VirtualWorkspaceSettings,
) -> (Apps, Reactor, SpaceId, SpaceId) {
    let mut reactor = test_reactor_with_workspace_settings(&settings);
    reactor.config.virtual_workspaces = settings;
    let (a, b) = (SpaceId::new(1), SpaceId::new(2));
    reactor.handle_event(space_state_event(vec![shared_left(), shared_right()], vec![
        Some(a),
        Some(b),
    ]));
    let mut apps = Apps::new();
    make_active_app(
        &mut apps,
        &mut reactor,
        1,
        make_windows(1),
        Some(WindowId::new(1, 1)),
    );
    (apps, reactor, a, b)
}

fn shared_settings() -> crate::common::config::VirtualWorkspaceSettings {
    crate::common::config::VirtualWorkspaceSettings {
        mode: crate::common::config::WorkspaceMode::Global,
        default_workspace_count: 4,
        ..Default::default()
    }
}

#[test]
fn native_return_waits_for_a_global_destination_without_losing_eviction() {
    use crate::layout_engine::systems::LayoutSystem;
    use crate::model::virtual_workspace::WorkspaceTransferReason;

    let mut settings = shared_settings();
    settings.default_workspace_count = 6;
    let (mut apps, mut reactor, original, landing_space) = two_displays(settings);
    let window = WindowId::new(1, 1);
    let original_workspaces = reactor.test_workspace_ids(original);
    let remembered = original_workspaces[2];
    assert!(reactor.assign_test_window_to_workspace(original, window, remembered));
    reactor.send_layout_event(LayoutEvent::WindowAdded(original, window));
    reactor.reassign_window_to_authoritative_space(window, landing_space, true);
    let landed = reactor.state.windows.workspace_for_window(window).unwrap();
    let landing_layout = reactor.layout_manager.layout_engine.workspaces()[landed]
        .active_layout()
        .unwrap();
    assert!(
        reactor.layout_manager.layout_engine.workspaces()[landed]
            .layout_system
            .contains_window(landing_layout, window)
    );
    let dormant = SpaceId::new(99);
    for &workspace in &original_workspaces {
        assert!(
            reactor.layout_manager.layout_engine.workspaces_mut().transfer_workspace(
                workspace,
                dormant,
                None,
                WorkspaceTransferReason::Restoration
            )
        );
    }
    apps.requests();
    let snapshot = [(reactor.test_window_server_id(window), Some(original))];
    for _ in 0..3 {
        reactor.reconcile_windows_in_authoritative_active_snapshot(&snapshot, &[]);
        assert_eq!(reactor.state.windows.workspace_for_window(window), Some(landed));
        assert!(
            reactor.layout_manager.layout_engine.workspaces()[landed]
                .layout_system
                .contains_window(landing_layout, window)
        );
        assert_eq!(
            reactor.layout_manager.layout_engine.eviction_ordinal(
                &reactor.state.windows,
                window,
                original
            ),
            Some(2)
        );
        assert!(reactor.test_workspace_ids(original).is_empty());
        assert!(reactor.state.windows.record(window).unwrap().pending_transfer().is_none());
        assert!(
            apps.requests().is_empty(),
            "incomplete recovery must not write geometry"
        );
    }
    for &workspace in &original_workspaces {
        assert!(
            reactor.layout_manager.layout_engine.workspaces_mut().transfer_workspace(
                workspace,
                original,
                None,
                WorkspaceTransferReason::Restoration
            )
        );
    }
    assert!(reactor.set_test_active_workspace(original, original_workspaces[0]));
    reactor.reconcile_windows_in_authoritative_active_snapshot(&snapshot, &[]);
    assert_eq!(
        reactor.state.windows.workspace_for_window(window),
        Some(remembered)
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.take_eviction(window),
        None,
        "successful restoration consumes the record"
    );
}

#[test]
fn native_return_preserves_normal_restoration_and_missing_ordinal_fallback() {
    use crate::common::config::WorkspaceMode;
    use crate::model::virtual_workspace::WorkspaceTransferReason;

    for (mode, missing_ordinal) in [
        (WorkspaceMode::Global, false),
        (WorkspaceMode::PerDisplay, false),
        (WorkspaceMode::Global, true),
    ] {
        let mut settings = shared_settings();
        settings.mode = mode;
        settings.default_workspace_count = 6;
        let (_, mut reactor, original, landing_space) = two_displays(settings);
        let window = WindowId::new(1, 1);
        let workspaces = reactor.test_workspace_ids(original);
        let remembered = workspaces[2];
        assert!(reactor.assign_test_window_to_workspace(original, window, remembered));
        reactor.send_layout_event(LayoutEvent::WindowAdded(original, window));
        reactor.reassign_window_to_authoritative_space(window, landing_space, true);
        assert_eq!(
            reactor.layout_manager.layout_engine.eviction_ordinal(
                &reactor.state.windows,
                window,
                original
            ),
            Some(2)
        );
        if missing_ordinal {
            assert!(
                reactor.layout_manager.layout_engine.workspaces_mut().transfer_workspace(
                    remembered,
                    SpaceId::new(99),
                    None,
                    WorkspaceTransferReason::Restoration
                )
            );
        }
        assert!(reactor.set_test_active_workspace(original, workspaces[0]));
        let snapshot = [(reactor.test_window_server_id(window), Some(original))];
        for _ in 0..2 {
            reactor.reconcile_windows_in_authoritative_active_snapshot(&snapshot, &[]);
            assert_eq!(
                reactor.state.windows.workspace_for_window(window),
                Some(if missing_ordinal {
                    workspaces[0]
                } else {
                    remembered
                })
            );
            assert_eq!(reactor.layout_manager.layout_engine.take_eviction(window), None);
        }
    }
}

#[test]
fn commands_follow_a_window_move_node_carried_to_another_display() {
    let (mut apps, mut reactor, a, b) = two_displays(Default::default());
    let window = WindowId::new(1, 1);
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Right));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(b));
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Left));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(a));
}

#[test]
fn shared_mode_places_windows_on_the_display_owning_the_pointer_pixel() {
    let points = [
        CGPoint::new(1500., 15.),
        CGPoint::new(1500., 980.),
        CGPoint::new(1000., 500.),
    ];
    let placed_on_external = points.map(|point| {
        let (mut apps, mut reactor, _, external) = two_displays(shared_settings());
        let display = reactor
            .space_state
            .screens
            .iter_mut()
            .find(|s| s.space == Some(external))
            .unwrap();
        reactor.physical_display_bounds.insert(display.id, display.frame);
        display.frame.origin.y += 30.;
        display.frame.size.height -= 80.;

        let window = WindowId::new(1, 1002);
        let frame = CGRect::new(CGPoint::new(200., 200.), CGSize::new(400., 400.));
        window_server::set_cursor_location_override(Some(point));
        reactor.handle_event(Event::WindowCreated(
            window,
            make_window_info(frame, None, "New Window", None),
            None,
            None,
        ));
        apps.simulate_until_quiet(&mut reactor);
        window_server::set_cursor_location_override(None);
        reactor.assigned_space_for_window_id(window) == Some(external)
    });
    assert_eq!(placed_on_external, [true; 3], "menu bar, Dock and shared edge");
}

#[test]
fn shared_mode_opens_new_windows_on_the_pointer_display() {
    let mut ruled = shared_settings();
    ruled.app_rules = vec![crate::common::config::AppWorkspaceRule {
        app_id: Some("com.testapp1".into()),
        workspace: Some(WorkspaceSelector::Index(1)),
        ..Default::default()
    }];
    for (settings, follows_pointer) in [(shared_settings(), true), (ruled, false)] {
        let (mut apps, mut reactor, a, b) = two_displays(settings);
        let window = WindowId::new(1, 1002);
        let frame = CGRect::new(CGPoint::new(200., 200.), CGSize::new(400., 400.));
        crate::sys::window_server::set_cursor_location_override(Some(CGPoint::new(1500., 500.)));
        reactor.handle_event(Event::WindowCreated(
            window,
            make_window_info(frame, None, "New Window", None),
            None,
            None,
        ));
        apps.simulate_until_quiet(&mut reactor);
        crate::sys::window_server::set_cursor_location_override(None);
        let expected = if follows_pointer { b } else { a };
        assert_eq!(reactor.assigned_space_for_window_id(window), Some(expected));
    }
}

#[test]
fn shared_move_workspace_to_display_moves_a_rule_bound_workspace_and_suspends_the_rule() {
    let mut settings = shared_settings();
    settings.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Index(0),
        layout: None,
        display: Some(vec!["test-display-0".into(), "right".into()]),
    }];
    let (_apps, mut reactor, a, b) = two_displays(settings);
    let pinned = reactor.test_workspace_ids(a)[0];
    for (index, target, overridden) in [(1, b, true), (0, a, false)] {
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWorkspaceToDisplay {
                selector: DisplaySelector::Index(index),
                wrap_around: false,
            },
        )));
        let outcome = reactor.reconcile_workspace_placements(
            &reactor.active_spaces.clone(),
            &reactor.space_state.screens.clone(),
            false,
            None,
            &[],
            &[],
        );
        reactor.apply_event_outcome(outcome);
        let workspace = &reactor.layout_manager.layout_engine.workspaces()[pinned];
        assert_eq!(
            (workspace.space, workspace.rule_overridden),
            (target, overridden)
        );
    }
}

#[test]
fn shared_destroyed_dormant_desktop_releases_ownership_without_rebuilding_catalog() {
    let (_, mut reactor, a, b) = two_displays(shared_settings());
    let dormant = reactor.test_workspace_ids(b);
    let next = SpaceId::new(3);
    // Switching desktops preserves the old desktop's ownership while it exists.
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(next)],
        |s| {
            s.display_space_ids.insert("test-display-1".into(), vec![b, next]);
            s.membership_complete = true;
        },
    ));
    assert!(
        dormant
            .iter()
            .all(|&id| reactor.layout_manager.layout_engine.workspaces()[id].space == b)
    );
    let catalog: Vec<_> = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
    // Deleting that inactive desktop does not change either visible desktop.
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(next)],
        |s| {
            s.destroyed_spaces.insert(b);
            s.should_force_refresh_layout = true;
            s.membership_complete = true;
        },
    ));
    let store = reactor.layout_manager.layout_engine.workspaces();
    assert!(dormant.iter().all(|&id| store[id].space == next));
    assert_eq!(store.catalog().collect::<Vec<_>>(), catalog);
}

#[test]
fn shared_explicit_move_overrides_an_unavailable_pin_across_reload_and_return() {
    let mut settings = shared_settings();
    settings.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Index(0),
        layout: None,
        display: Some(vec!["offline-pin".into()]),
    }];
    let (_, mut reactor, a, b) = two_displays(settings);
    let id = reactor.test_workspace_ids(a)[0];
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWorkspaceToDisplay {
            selector: DisplaySelector::Index(1),
            wrap_around: false,
        },
    )));
    reactor.handle_event(Event::ConfigUpdated(reactor.config.clone()));
    let mut snapshot =
        forwarded_space_state(make_screen_snapshots(vec![shared_left(), shared_right()], vec![
            Some(a),
            Some(b),
        ]));
    snapshot.screens[0].display_uuid = "offline-pin".into();
    snapshot.display_space_ids.remove("test-display-0");
    snapshot.display_space_ids.insert("offline-pin".into(), vec![a]);
    snapshot.display_set_changed = true;
    snapshot.membership_complete = true;
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    let workspace = &reactor.layout_manager.layout_engine.workspaces()[id];
    assert_eq!(
        workspace.space, b,
        "reconnecting a pin must preserve the explicit destination"
    );
    assert!(workspace.rule_overridden);

    let pin = reactor.config.virtual_workspaces.workspace_rules[0].clone();
    let layout = crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Name(workspace.name.clone()),
        layout: Some(LayoutMode::Scrolling),
        display: None,
    };
    // Layout-only rules and reordering leave the effective pin unchanged.
    // Removing it keeps ownership; adding it back explicitly reactivates it.
    for (rules, target, overridden) in [
        (vec![pin.clone(), layout.clone()], b, true),
        (vec![layout.clone(), pin.clone()], b, true),
        (vec![layout.clone()], b, true),
        (vec![layout, pin], a, false),
    ] {
        let mut config = reactor.config.clone();
        config.virtual_workspaces.workspace_rules = rules;
        reactor.handle_event(Event::ConfigUpdated(config));
        let workspace = &reactor.layout_manager.layout_engine.workspaces()[id];
        assert_eq!(
            (workspace.space, workspace.rule_overridden),
            (target, overridden)
        );
        assert_eq!(workspace.layout_mode(), LayoutMode::Scrolling);
    }
    // A changed ordered rule explicitly reactivates automatic placement.
    let mut config = reactor.config.clone();
    config.virtual_workspaces.workspace_rules.last_mut().unwrap().display =
        Some(vec!["test-display-1".into(), "offline-pin".into()]);
    reactor.handle_event(Event::ConfigUpdated(config));
    let workspace = &reactor.layout_manager.layout_engine.workspaces()[id];
    assert_eq!((workspace.space, workspace.rule_overridden), (b, false));
}

#[test]
fn connecting_display_applies_named_pin_after_disambiguating_native_workspaces() {
    let mut settings = shared_settings();
    settings.default_workspace_count = 1;
    settings.workspace_names = vec!["Code".into()];
    settings.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Name("Code".into()),
        layout: None,
        display: Some(vec!["test-display-1".into()]),
    }];
    let mut reactor = test_reactor_with_workspace_settings(&settings);
    reactor.config.virtual_workspaces = settings;
    let (a, b, external) = (SpaceId::new(1), SpaceId::new(2), SpaceId::new(3));
    let single = |space| {
        space_state_event_with(vec![shared_left()], vec![Some(space)], |state| {
            state.display_space_ids.insert("test-display-0".into(), vec![a, b]);
        })
    };
    reactor.handle_event(single(a));
    let original = reactor.test_workspace_ids(a)[0];
    reactor.handle_event(single(b));
    let independent = reactor.test_workspace_ids(b)[0];
    reactor.handle_event(single(a));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces()[independent].name,
        "Code"
    );
    let connect = || {
        space_state_event_with(
            vec![shared_left(), shared_right()],
            vec![Some(a), Some(external)],
            |state| {
                state.display_space_ids.insert("test-display-0".into(), vec![a, b]);
            },
        )
    };
    // A duplicate snapshot must not move the now-disambiguated workspace later.
    for _ in 0..2 {
        reactor.handle_event(connect());
        let workspaces = reactor.layout_manager.layout_engine.workspaces();
        assert_eq!(
            workspaces[independent].space, b,
            "the other native Space stays isolated"
        );
        assert_eq!(
            workspaces[original].space, external,
            "the named pin still applies"
        );
        assert_ne!(workspaces[independent].name, workspaces[original].name);
        assert_eq!(
            workspaces.catalog().count(),
            3,
            "connecting seeds the emptied display without replacing existing identities"
        );
    }
}

#[test]
fn named_pin_reload_moves_immediately_and_seeds_only_once() {
    for create_scratch in [false, true] {
        let mut settings = shared_settings();
        settings.default_workspace_count = 2;
        settings.workspace_names = vec!["a".into(), "d".into()];
        settings.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
            workspace: WorkspaceSelector::Name("d".into()),
            layout: Some(LayoutMode::Scrolling),
            display: Some(vec!["test-display-1".into()]),
        }];
        let (mut apps, mut reactor, a, b) = two_displays(settings);
        let window = WindowId::new(1, 1);
        reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
            workspace: WorkspaceSelector::Name("d".into()),
            follow: false,
            window_id: Some(1),
        });
        apps.simulate_until_quiet(&mut reactor);
        let ids: Vec<_> = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
        assert_eq!(reactor.state.windows.workspace_for_window(window), Some(ids[1]));
        for (display, target) in [("test-display-0", a), ("test-display-1", b)] {
            let mut config = reactor.config.clone();
            config.virtual_workspaces.workspace_rules[0].display = Some(vec![display.into()]);
            let outcome = reactor.dispatch_workflow(Event::ConfigUpdated(config)).unwrap();
            let screen = if target == a {
                shared_left()
            } else {
                shared_right()
            };
            assert!(
                outcome
                    .pre_layout_window_frame_writes
                    .iter()
                    .any(|write| { write.window == window && screen.contains(write.frame.mid()) }),
                "reloading a named pin must prepare the native move before any workspace switch"
            );
            reactor.apply_event_outcome(outcome);
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces()[ids[1]].space,
                target
            );
            reactor.handle_event(space_state_event_with(
                vec![shared_left(), shared_right()],
                vec![Some(a), Some(b)],
                |s| s.should_force_refresh_layout = true,
            ));
            if target == a {
                if create_scratch {
                    let workspaces = reactor.layout_manager.layout_engine.workspaces_mut();
                    assert!(workspaces.active_workspace(b).is_some());
                    workspaces.create_workspace(b, Some("scratch".into())).unwrap();
                }
                let snapshot = reactor
                    .layout_manager
                    .layout_engine
                    .serialize_to_string(&reactor.state.windows)
                    .replace(
                        "rule_overridden:false",
                        "rule_overridden:false,display_fallback:true",
                    );
                reactor.layout_manager.layout_engine =
                    LayoutEngine::deserialize_from_str(&snapshot).unwrap();
                reactor.handle_event(Event::ConfigUpdated(reactor.config.clone()));
            }
        }
        let catalog: Vec<_> = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
        assert_eq!(&catalog[..ids.len()], &ids);
        assert_eq!(catalog.len(), ids.len() + 1 + usize::from(create_scratch));
    }
}

#[test]
fn window_moves_never_relocate_workspaces_or_strand_layout_members() {
    let (a, b) = (SpaceId::new(1), SpaceId::new(2));
    let windows = [1, 2, 3].map(|idx| WindowId::new(1, idx));
    for count in [1, 2] {
        let mut settings = shared_settings();
        settings.default_workspace_count = count;
        let mut reactor = test_reactor_with_workspace_settings(&settings);
        reactor.config.virtual_workspaces = settings;
        reactor.handle_event(space_state_event(vec![shared_left()], vec![Some(a)]));
        let mut apps = Apps::new();
        make_active_app(&mut apps, &mut reactor, 1, make_windows(3), Some(windows[0]));
        reactor.handle_event(space_state_event(vec![shared_left(), shared_right()], vec![
            Some(a),
            Some(b),
        ]));
        let model = |r: &Reactor| {
            let store = r.layout_manager.layout_engine.workspaces();
            let owners: Vec<_> = store.catalog().map(|id| (id, store[id].space)).collect();
            (owners, windows.map(|w| r.state.windows.workspace_for_window(w)))
        };
        let before = model(&reactor);
        let move_first = |index| {
            Event::Command(Command::Reactor(ReactorCommand::MoveWindowToDisplay {
                selector: DisplaySelector::Index(index),
                window_id: Some(1),
            }))
        };
        let target = reactor.layout_manager.layout_engine.workspaces().active_workspace(b).unwrap();
        for _ in 0..2 {
            reactor.handle_event(move_first(1));
            apps.simulate_until_quiet(&mut reactor);
        }
        let opened = WindowId::new(1, 9);
        crate::sys::window_server::set_cursor_location_override(Some(CGPoint::new(1500., 500.)));
        reactor.handle_event(Event::WindowCreated(
            opened,
            make_window_info(shared_left(), None, "New Window", None),
            None,
            None,
        ));
        apps.simulate_until_quiet(&mut reactor);
        crate::sys::window_server::set_cursor_location_override(None);
        assert_eq!(reactor.assigned_space_for_window_id(opened), Some(b));
        let wsids = windows.map(|w| reactor.test_window_server_id(w));
        reactor.handle_event(space_state_event_with(
            vec![shared_left(), shared_right()],
            vec![Some(a), Some(b)],
            |s| {
                s.membership_complete = true;
                s.active_window_spaces.extend([(wsids[0], b), (wsids[1], a), (wsids[2], a)]);
            },
        ));
        apps.simulate_until_quiet(&mut reactor);
        let (owners, members) = model(&reactor);
        assert_eq!(owners, before.0, "window moves preserve workspace ownership");
        assert_eq!(members, [Some(target), before.1[1], before.1[2]]);
        assert!(has_window_in_layout(&mut reactor, b, shared_right(), windows[0]));
        assert!(!has_window_in_layout(&mut reactor, a, shared_left(), windows[0]));
        for window in &windows[1..] {
            assert!(has_window_in_layout(&mut reactor, a, shared_left(), *window));
            assert!(shared_left().contains(apps.windows[window].frame.mid()));
        }
        assert!(shared_right().contains(apps.windows[&windows[0]].frame.mid()));
    }
}

#[test]
fn deminiaturized_window_restores_exact_layout_including_restart() {
    for mode in [LayoutMode::Scrolling] {
        for (stale_snapshot, native_metadata, native_event_first) in [
            (false, false, true),
            (true, false, true),
            (true, true, true),
            (false, false, false),
        ] {
            let mut apps = Apps::new();
            let mut reactor = test_reactor();
            let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
            let space = SpaceId::new(1);
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

            apps.make_app_and_settle(&mut reactor, 1, make_windows(3));
            let original = test_layout(&mut reactor, space, screen);
            let native_frames: Vec<_> =
                original.iter().map(|(wid, _)| (*wid, apps.windows[wid].frame)).collect();
            let restored = WindowId::new(1, 2);
            let owner = reactor.state.windows.workspace_for_window(restored).unwrap();
            if native_event_first {
                reactor.handle_event(Event::WindowServerHidden(
                    reactor.test_window_server_id(restored),
                ));
            }
            let visible = [WindowId::new(1, 1), WindowId::new(1, 3)]
                .map(|wid| (reactor.test_window_server_id(wid), Some(space)))
                .to_vec();
            reactor.reconcile_authoritative_active_window_snapshot(visible, false, &[]);
            assert_eq!(
                reactor.state.windows.workspace_for_window(restored),
                Some(owner),
                "native hide preceding AX minimize must preserve the workspace"
            );
            assert!(!reactor.state.windows.is_temporarily_unavailable(restored));
            assert_eq!(test_layout(&mut reactor, space, screen), original);
            if stale_snapshot && native_metadata {
                let wsid = reactor.test_window_server_id(restored);
                let mut info = reactor.state.windows.get_window_server_info(wsid).unwrap();
                info.frame = apps.windows[&restored].frame;
                info.layer = 1;
                reactor.update_partial_window_server_info(vec![info]);
                assert_eq!(
                    reactor.state.windows.workspace_for_window(restored),
                    Some(owner),
                    "transitional native metadata while hidden must retain the workspace"
                );
                info.layer = 0;
                reactor.update_partial_window_server_info(vec![info]);
            } else if stale_snapshot {
                let mut transitional = reactor.state.windows.window(restored).unwrap().info.clone();
                transitional.is_standard = false;
                transitional.frame = apps.windows[&restored].frame;
                reactor.on_windows_discovered_with_app_info(
                    restored.pid,
                    vec![(restored, transitional)],
                    vec![WindowId::new(1, 1), WindowId::new(1, 3)],
                    None,
                );
                assert_eq!(
                    reactor.state.windows.workspace_for_window(restored),
                    Some(owner),
                    "transitional AX metadata while hidden must retain the workspace"
                );
                reactor.state.windows.window_mut(restored).unwrap().info.is_standard = true;
            }
            reactor.handle_event(Event::WindowMinimized(restored));
            apps.simulate_until_quiet(&mut reactor);
            if stale_snapshot {
                let snapshot = reactor
                    .layout_manager
                    .layout_engine
                    .serialize_to_string(&reactor.state.windows);
                reactor.layout_manager.layout_engine =
                    LayoutEngine::deserialize_from_str(&snapshot).unwrap();
                reactor
                    .layout_manager
                    .layout_engine
                    .set_layout_settings(&reactor.config.settings.layout);
                let ids: Vec<_> = (1..=3).map(|idx| WindowId::new(1, idx)).collect();
                let discovered = ids
                    .iter()
                    .map(|&wid| {
                        let mut info = reactor.state.windows.window(wid).unwrap().info.clone();
                        info.frame = apps.windows[&wid].frame;
                        (wid, info)
                    })
                    .collect();
                for &wid in &ids {
                    reactor.state.windows.remove_window_assignment(wid);
                }
                reactor.on_windows_discovered_with_app_info(1, discovered, ids, None);
                apps.simulate_until_quiet(&mut reactor);
                assert!(reactor.state.windows.workspace_for_window(restored).is_some());
                assert!(
                    !test_layout(&mut reactor, space, screen)
                        .iter()
                        .any(|(wid, _)| *wid == restored)
                );
            }
            let original_workspace = reactor.state.windows.workspace_for_window(restored).unwrap();
            let visible = [WindowId::new(1, 1), WindowId::new(1, 3)]
                .map(|wid| (reactor.test_window_server_id(wid), Some(space)))
                .to_vec();
            reactor.reconcile_authoritative_active_window_snapshot(visible, false, &[]);
            assert_eq!(
                reactor.state.windows.workspace_for_window(restored),
                Some(original_workspace)
            );
            reactor.handle_test_workspace_command(space, &LayoutCommand::CreateWorkspace);
            reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
            apps.simulate_until_quiet(&mut reactor);
            let active_workspace =
                reactor.layout_manager.layout_engine.workspaces().active_workspace(space);
            let mut fresh = reactor.state.windows.window(restored).unwrap().info.clone();
            fresh.is_minimized = false;
            if stale_snapshot {
                // Some apps expose a nonstandard AX snapshot while minimized.
                reactor.state.windows.window_mut(restored).unwrap().info.is_standard = false;
            }

            reactor.handle_event(Event::WindowDeminiaturized(restored));
            apps.simulate_until_quiet(&mut reactor);
            // The requested inventory refresh returns the restored snapshot.
            reactor.on_windows_discovered_with_app_info(
                restored.pid,
                vec![(restored, fresh)],
                (1..=3).map(|idx| WindowId::new(1, idx)).collect(),
                None,
            );
            apps.simulate_until_quiet(&mut reactor);
            // Restoring placement and Wm's quiet activations do not select the
            // workspace. Explicit user activation is covered separately.
            reactor.handle_event(Event::ApplicationMainWindowChanged(
                1,
                Some(restored),
                Quiet::Yes,
            ));
            reactor.handle_event(Event::ApplicationActivated(1, Quiet::Yes));
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace(space),
                active_workspace,
                "restoring an inactive window must not follow a quiet activation"
            );
            assert!(
                !test_layout(&mut reactor, space, screen).iter().any(|(wid, _)| *wid == restored)
            );
            assert!(
                !screen.contains(apps.windows[&restored].frame.mid()),
                "the restored window must remain parked outside the active workspace: {mode:?}, stale={stale_snapshot}, native={native_metadata}, frame={:?}",
                apps.windows[&restored].frame
            );

            assert_eq!(
                reactor.state.windows.workspace_for_window(restored),
                Some(original_workspace),
                "restore must retain the workspace where the window was minimized"
            );
            reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
            apps.simulate_until_quiet(&mut reactor);
            let layout = test_layout(&mut reactor, space, screen);
            assert_eq!(layout, original, "{mode:?} stale={stale_snapshot}");
            for (wid, frame) in native_frames {
                assert!(
                    apps.windows[&wid].frame.same_as(frame),
                    "{mode:?} stale={stale_snapshot} {wid:?}"
                );
            }
        }
    }
}

#[test]
fn restored_window_can_be_explicitly_moved_into_the_active_workspace() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let window = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    reactor.handle_event(Event::WindowMinimized(window));
    reactor.handle_test_workspace_command(space, &LayoutCommand::CreateWorkspace);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_event(Event::WindowDeminiaturized(window));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(1),
    });
    apps.simulate_until_quiet(&mut reactor);
    assert!(has_window_in_layout(&mut reactor, space, screen, window));
    assert!(screen.contains(apps.windows[&window].frame.mid()));
}

#[test]
fn overview_activation_arranges_and_focuses_under_cover() {
    for switch_workspace in [false, true] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let target = WindowId::new(1, 3);
        let mut config = reactor.config.clone();
        config.settings.layout.scrolling.column_width_ratio = 1.;
        config.settings.layout.scrolling.preserve_window_sizes = false;
        reactor
            .layout_manager
            .layout_engine
            .set_layout_settings(&config.settings.layout);
        reactor.config = config;
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
        apps.simulate_until_quiet(&mut reactor);
        reactor.send_layout_event(LayoutEvent::WindowFocused(space, WindowId::new(1, 1)));
        reactor.update_layout_or_warn(false, false, Some(space));
        apps.simulate_until_quiet(&mut reactor);
        if switch_workspace {
            reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(1),
                follow: false,
                window_id: Some(3),
            });
            apps.simulate_until_quiet(&mut reactor);
        }
        let workspace = reactor.test_workspace_ids(space)[usize::from(switch_workspace)];
        apps.requests();
        // Deliberately leave the ordinary presenter busy. A covered handoff must
        // dispatch the final native placements without waiting for its next tick.
        let (animation_tx, animation_rx) = super::animation::AnimationSender::channel();
        reactor.animation_tx = Some(animation_tx);
        let (wm_tx, mut wm_rx) = actor::channel();
        reactor.communication_manager.wm_sender = Some(wm_tx);
        let stamp = Instant::now();
        let display = reactor.space_state.screen_by_space(space).unwrap().display_uuid.clone();
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        reactor.state.windows.mark_window_hidden(reactor.test_window_server_id(target));
        reactor.handle_event(Event::OverviewSelectWorkspace {
            display: display.clone(),
            workspace,
            window: Some(target),
            transition: Some(stamp),
        });
        let requests = apps.requests();
        assert!(requests.iter().any(|request| matches!(request,
        Request::SetWindowFrames(frames, _, _, _, _) if frames.iter().any(|(id, _)| *id == target)
    )), "workspace must be placed behind the overview, not left on the presentation queue: {requests:?}");
        assert!(
            animation_rx.commands.try_iter().all(|message| !matches!(
                message,
                super::animation::Message::Camera(_)
                    | super::animation::Message::Replace(_)
                    | super::animation::Message::SkipToEnd(_)
            )),
            "the overview must own the only visible transition"
        );
        let prepared = std::iter::from_fn(|| wm_rx.try_recv().ok())
            .find_map(|(_, e)| match e {
                WmEvent::OverviewActivationTarget(target) => Some(target),
                _ => None,
            })
            .expect("workspace preparation must reply before revealing native windows");
        assert_eq!(
            (prepared.workspace, prepared.window, prepared.stamp),
            (workspace, Some(target), stamp)
        );
        assert_eq!(prepared.frames.len(), if switch_workspace { 1 } else { 3 });
        let (_, raise_manager::Event::RaiseRequest(request)) = raise_rx.try_recv().unwrap() else {
            panic!("overview preparation must request native focus under the cover");
        };
        assert_eq!(
            request.focus_window.map(|(window, _)| window),
            Some(target),
            "stale native visibility must not replace the explicitly selected window"
        );
        animation_rx.commands.try_iter().for_each(drop);
        reactor.handle_event(Event::RaiseCompleted {
            window_id: target,
            sequence_id: 42,
        });
        assert!(reactor.overview_focus.is_none());
        assert!(
            animation_rx.commands.try_iter().all(|message| !matches!(
                message,
                super::animation::Message::Camera(_) | super::animation::Message::Replace(_)
            )),
            "late focus completion must place the final viewport without another scroll"
        );
        let (reply, mut snapshots) = actor::channel();
        reactor.handle_loop_event(Event::Query(query::QueryRequest::Overview {
            shared: true,
            generation: 7,
            moved: Some(target),
            reply,
        }));
        let (
            _,
            crate::actor::mission_control::Event::Snapshot {
                generation, moved, workspaces, ..
            },
        ) = snapshots.try_recv().unwrap()
        else {
            panic!("overview metadata must arrive through its asynchronous reply");
        };
        assert_eq!((generation, moved), (7, Some(target)));
        let frame = workspaces
            .iter()
            .flat_map(|ws| &ws.windows)
            .find(|w| w.id == target)
            .map(|w| w.layout_frame.unwrap_or(w.info.frame))
            .expect("overview must know the final frame before asynchronous native focus");
        assert!(
            frame.min().x >= screen.min().x && frame.max().x <= screen.max().x,
            "activation target is still in the old scrolling viewport: {frame:?}"
        );
        assert!(
            prepared.frames.iter().any(|&(id, f)| id == target && f.same_as(frame)),
            "prepared native placement and overview destination must agree"
        );
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(target)
        );
        // Empty workspaces require the same preparation acknowledgement, even
        // though no selected window can provide one.
        let empty = reactor.test_workspace_ids(space)[2];
        reactor.handle_event(Event::OverviewSelectWorkspace {
            display,
            workspace: empty,
            window: None,
            transition: Some(stamp),
        });
        let empty_target = std::iter::from_fn(|| wm_rx.try_recv().ok())
            .find_map(|(_, e)| match e {
                WmEvent::OverviewActivationTarget(target) => Some(target),
                _ => None,
            })
            .expect("empty workspaces must acknowledge preparation too");
        assert_eq!(empty_target.workspace, empty);
        assert!(empty_target.window.is_none() && empty_target.frames.is_empty());
    }
}

#[test]
fn display_refresh_reapplies_frames_when_macos_resized_windows_without_notification() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1920., 1039.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(5));

    apps.simulate_until_quiet(&mut reactor);
    let expected: Vec<_> = apps.windows.iter().map(|(&wid, window)| (wid, window.frame)).collect();
    assert!(expected.iter().any(|(_, frame)| {
        crate::model::hidden_window_placement::HiddenWindowPlacement::is_hidden(screen, *frame, &[])
    }));
    // macOS can resize windows during hotplug without a usable AX notification.
    // Keep both Wm's observed frame and its transaction cache unchanged.
    for window in apps.windows.values_mut() {
        window.frame.size.height = 1065.;
    }
    let mut snapshot =
        forwarded_space_state(make_screen_snapshots(vec![screen], vec![Some(space)]));
    snapshot.display_set_changed = true;
    snapshot.should_force_refresh_layout = true;
    snapshot.membership_complete = false;
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    apps.simulate_until_quiet(&mut reactor);
    for (wid, frame) in expected {
        assert!(
            apps.windows[&wid].frame.same_as(frame),
            "stale frame for {wid:?}: {:?}",
            apps.windows[&wid].frame
        );
    }
}

mod claims;

#[test]
fn master_restore_returns_a_window_to_the_display_it_was_saved_on() {
    let (mut apps, mut reactor, a, b) = two_displays(Default::default());
    let window = WindowId::new(1, 1);
    reactor.state.windows.window_mut(window).unwrap().info.bundle_id = Some("com.example".into());
    let path = std::env::temp_dir().join(format!("wm-displays-{}.ron", std::process::id()));
    let engine = &reactor.layout_manager.layout_engine;
    engine
        .save_current_layout(path.clone(), &reactor.state.windows, Some(a))
        .unwrap();
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWindowToDisplay {
            selector: DisplaySelector::Index(1),
            window_id: Some(1),
        },
    )));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(b));

    reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::RestoreLayout {
        path: path.clone(),
        scope: layout::RestoreScope::Displays,
        source: layout::RestoreSource::CurrentSpace,
    })));
    let _ = std::fs::remove_file(path);

    assert_eq!(reactor.assigned_space_for_window_id(window), Some(a));
    let pending = reactor.state.windows.record(window).unwrap().pending_transfer();
    assert_eq!(pending.map(|transfer| transfer.requested_space), Some(a));
}

#[test]
fn ax_dialog_is_unmanaged_and_blocks_mouse_focus_until_hidden() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1512., 982.))],
        vec![Some(space)],
    ));
    reactor.handle_events(apps.make_app(1, make_windows(1)));
    let target = WindowId::new(1, 1);
    let about = WindowId::new(2, 1);
    let mut info = make_windows(1).remove(0);
    info.bundle_id = Some("com.test.dialog".into());
    info.ax_role = Some("AXWindow".into());
    info.ax_subrole = Some("AXDialog".into());
    info.is_resizable = false;
    info.title.clear();
    info.frame = CGRect::new(CGPoint::new(616., 144.), CGSize::new(280., 503.));
    reactor.handle_events(apps.make_app_with_opts(2, vec![info], Some(about), true, true));
    reactor.handle_event(Event::ApplicationGloballyActivated(2));
    assert!(!reactor.state.windows.window(about).unwrap().is_admitted());
    assert!(reactor.test_workspace_for_window(space, about).is_none());
    assert!(reactor.transient_blocks_mouse_focus());
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_tx;
    reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
    assert!(raise_rx.try_recv().is_err());
    let wsid = reactor.test_window_server_id(about);
    reactor.handle_event(Event::WindowServerHidden(wsid));
    assert!(!reactor.transient_blocks_mouse_focus());
    assert!(reactor.should_raise_on_mouse_over(target, Some(space)));
    reactor.handle_event(Event::WindowServerUnhidden(wsid));
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.handle_event(Event::WindowClosed(wsid));
    assert!(!reactor.transient_blocks_mouse_focus());

    let mut dialog = make_windows(1).remove(0);
    dialog.ax_role = Some("AXWindow".into());
    dialog.ax_subrole = Some("AXDialog".into());
    dialog.sys_id = Some(WindowServerId::new(20002));
    let created = WindowId::new(2, 2);
    reactor.handle_event(Event::WindowCreated(created, dialog, None, None));
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.handle_event(Event::WindowDestroyed(created));
    assert!(!reactor.transient_blocks_mouse_focus());

    let mut report = make_windows(1).remove(0);
    report.bundle_id = Some("com.test.dialog".into());
    report.ax_role = Some("AXWindow".into());
    report.ax_subrole = Some("AXStandardWindow".into());
    report.is_resizable = true;
    let primary = WindowId::new(3, 1);
    reactor.handle_events(apps.make_app_with_opts(3, vec![report], Some(primary), true, true));
    reactor.handle_event(Event::ApplicationGloballyActivated(3));
    assert!(reactor.state.windows.window(primary).unwrap().is_admitted());
    assert!(reactor.test_workspace_for_window(space, primary).is_some());
    assert!(!reactor.transient_blocks_mouse_focus());
}

#[test]
fn attached_controls_and_sharing_indicators_allow_mouse_focus_on_another_window() {
    let chrome = "com.google.Chrome";
    let find_tags = 0x1400c2482;
    let modal = crate::sys::skylight::SLSWindowTags::MODAL.bits();
    let sharing = crate::sys::skylight::SLSWindowTags::WINDOW_SHARING_INDICATOR.bits();
    let indicator_tags = 0x20000001000c2080;
    for (bundle_id, tags, role, subrole, should_focus) in [
        (chrome, find_tags, "AXWindow", "AXUnknown", true),
        (chrome, find_tags | modal, "AXWindow", "AXUnknown", false),
        (chrome, find_tags, "AXWindow", "AXDialog", false),
        (chrome, 0x00002001400c2481, "AXPopover", "AXUnknown", false),
        ("com.example.Browser", find_tags, "AXWindow", "AXUnknown", false),
        (chrome, indicator_tags, "AXWindow", "AXDialog", true),
        (
            "com.example.Browser",
            indicator_tags,
            "AXWindow",
            "AXDialog",
            true,
        ),
        (chrome, indicator_tags & !sharing, "AXWindow", "AXDialog", false),
        (chrome, indicator_tags | modal, "AXWindow", "AXDialog", false),
    ] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1512., 982.));
        let space = SpaceId::new(1);
        let pid = 1234;
        let first = WindowId::new(pid, 1);
        let other = WindowId::new(pid, 2);
        let find = WindowId::new(pid, 3);
        let find_id = WindowServerId::new(12_340_003);
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        let mut events = apps.make_app_with_opts(pid, make_windows(2), Some(first), true, true);
        let Event::ApplicationLaunched { info, .. } = &mut events[0] else {
            unreachable!()
        };
        info.bundle_id = Some(bundle_id.into());
        reactor.handle_events(events);
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_event(Event::ApplicationGloballyActivated(pid));
        reactor.handle_event(Event::WindowServerFocusChanged(first, space));
        apps.simulate_until_quiet(&mut reactor);

        let parent = reactor.test_window_server_id(first);
        window_server::set_window_tags_override(find_id, Some(tags));
        window_server::set_window_parent_override(find_id, Some(Some(parent)));
        reactor.handle_event(Event::WindowServerAppeared(find_id, space, SpaceEventKind::User));
        window_server::set_window_tags_override(find_id, None);
        window_server::set_window_parent_override(find_id, None);
        let mut info = make_window(3);
        info.sys_id = Some(find_id);
        info.ax_role = Some(role.into());
        info.ax_subrole = Some(subrole.into());
        info.is_standard = false;
        info.is_root = false;
        info.is_resizable = false;
        reactor.handle_event(Event::WindowCreated(find, info, None, None));
        assert!(reactor.state.windows.window(find).unwrap().native_transient);
        assert!(reactor.test_workspace_for_window(space, find).is_none());
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(other)));
        let raise = raise_rx.try_recv();
        if should_focus {
            assert!(
                matches!(
                    raise,
                    Ok((_, raise_manager::Event::MouseRaiseRequest(RaiseRequest { focus_window, .. }, _)))
                        if focus_window.is_some_and(|(window, _)| window == other)
                ),
                "hovering another window must request focus for {bundle_id} {tags:#x} {role}/{subrole}"
            );
        } else {
            assert!(
                raise.is_err(),
                "the transient must retain its hover veto for {bundle_id} {tags:#x} {role}/{subrole}"
            );
        }
    }
}

#[test]
fn zoom_reactions_panel_allows_mouse_focus_on_another_app() {
    let zoom = "us.zoom.xos";
    let panel_tags = 0x2001400d28a2;
    let modal = crate::sys::skylight::SLSWindowTags::MODAL.bits();
    let document = crate::sys::skylight::SLSWindowTags::DOCUMENT.bits();
    for (bundle_id, tags, is_modal, is_root, should_focus) in [
        (zoom, Some(panel_tags), Some(false), false, true),
        (zoom, Some(panel_tags), Some(true), false, false),
        (zoom, Some(panel_tags), None, false, false),
        (zoom, Some(panel_tags), Some(false), true, false),
        (zoom, Some(panel_tags | modal), Some(false), false, false),
        (zoom, Some(panel_tags | document), Some(false), false, false),
        (zoom, None, Some(false), false, false),
        (
            "com.example.Meeting",
            Some(panel_tags),
            Some(false),
            false,
            false,
        ),
    ] {
        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1512., 982.));
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        let target = WindowId::new(1, 1);
        let owner = WindowId::new(2, 1);
        reactor.handle_events(apps.make_app(1, make_windows(1)));
        reactor.handle_events(apps.make_app_with_opts(2, make_windows(1), Some(owner), true, true));
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(owner, space));
        apps.simulate_until_quiet(&mut reactor);

        let panel = WindowId::new(2, 2);
        let panel_id = WindowServerId::new(20002);
        let parent = (!is_root).then(|| reactor.test_window_server_id(owner));
        window_server::set_window_tags_override(panel_id, tags);
        window_server::set_window_parent_override(panel_id, Some(parent));
        reactor.handle_event(Event::WindowServerAppeared(
            panel_id,
            space,
            SpaceEventKind::User,
        ));
        let mut info = make_window(2);
        info.sys_id = Some(panel_id);
        info.bundle_id = Some(bundle_id.into());
        info.ax_role = Some("AXWindow".into());
        info.ax_subrole = Some("AXSystemDialog".into());
        info.is_standard = false;
        info.is_modal = is_modal;
        info.is_root = is_root;
        reactor.handle_event(Event::WindowCreated(panel, info, None, None));
        window_server::set_window_tags_override(panel_id, None);
        window_server::set_window_parent_override(panel_id, None);
        assert!(!reactor.state.windows.window(panel).unwrap().is_admitted());
        assert!(reactor.test_workspace_for_window(space, panel).is_none());

        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
        let raise = raise_rx.try_recv();
        if should_focus {
            assert!(
                matches!(
                    raise,
                    Ok((_, raise_manager::Event::MouseRaiseRequest(RaiseRequest { focus_window, .. }, _)))
                        if focus_window.is_some_and(|(window, _)| window == target)
                ),
                "hovering another app must request focus while Zoom reactions are open"
            );
        } else {
            assert!(
                raise.is_err(),
                "the panel must retain its hover veto for {bundle_id} {tags:?} {is_modal:?} {is_root}"
            );
        }
    }
}

#[test]
fn click_through_system_panel_allows_hover_focus_on_another_app() {
    use crate::sys::skylight::SLSWindowTags;

    let probe = SLSWindowTags::from_bits_retain(0x2001000d2a02);
    for (tags, is_modal, should_focus) in [
        (probe, false, true),
        (probe - SLSWindowTags::IGNORE_FOR_EVENTS, false, false),
        (probe - SLSWindowTags::PREVENTS_ACTIVATION, false, false),
        (probe | SLSWindowTags::MODAL, false, false),
        (probe, true, false),
    ] {
        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1512., 982.));
        let target = WindowId::new(1, 1);
        let owner = WindowId::new(2, 1);
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        reactor.handle_events(apps.make_app(1, make_windows(1)));
        reactor.handle_events(apps.make_app_with_opts(2, make_windows(1), Some(owner), true, true));
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(owner, space));
        apps.simulate_until_quiet(&mut reactor);

        let panel_id = WindowServerId::new(20002);
        window_server::set_window_tags_override(panel_id, Some(tags.bits()));
        let mut panel = make_window(2);
        panel.sys_id = Some(panel_id);
        panel.ax_role = Some("AXWindow".into());
        panel.ax_subrole = Some("AXSystemDialog".into());
        panel.is_standard = false;
        panel.is_modal = Some(is_modal);
        panel.is_root = true;
        panel.frame.size = CGSize::new(1., 1.);
        reactor.handle_event(Event::WindowCreated(WindowId::new(2, 2), panel, None, None));
        window_server::set_window_tags_override(panel_id, None);

        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
        assert_eq!(
            matches!(
                raise_rx.try_recv(),
                Ok((_, raise_manager::Event::MouseRaiseRequest(RaiseRequest { focus_window, .. }, _)))
                    if focus_window.is_some_and(|(window, _)| window == target)
            ),
            should_focus,
            "Hover focus for system panel with tags {tags:?} and AX modal state {is_modal}"
        );
    }
}

#[test]
fn native_only_transient_appearance_preserves_discovery_and_scopes_hover_cancellation() {
    for background in [false, true] {
        let (_, mut reactor, space, main, mut info) = pending_activation_context();
        if background {
            info.pid += 1;
        }
        let token = reactor.mouse_raise_token.clone();
        reactor.transient_focus.native(info.id, info.pid, space, Some(Blocking));
        let outcome = topology_workflow::handle_window_server_appeared(
            &mut reactor.state,
            topology_workflow::WindowServerLifecyclePayload {
                window_server_id: info.id,
                space,
                kind: SpaceEventKind::User,
            },
            topology_workflow::WindowServerAppearedObservations {
                resolved_space: Some(space),
                active_spaces: [space].into_iter().collect(),
                mission_control_active: false,
                last_known_user_space: Some(space),
                window_server_info: Some(info),
                app_known: true,
                running_app_info: None,
            },
        )
        .unwrap();
        assert!(
            outcome.window_inventory_requests.contains(&info.pid),
            "first appearance must still request discovery"
        );
        reactor.apply_event_outcome(outcome);
        assert!(reactor.state.windows.tracked_window_id(info.id).is_none());
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        assert_eq!(token.is_cancelled(), !background);
        reactor.discover_test_windows(main.pid, vec![], vec![main]);
        assert!(
            reactor
                .notification_manager
                .last_sls_notification_ids
                .contains(&info.id.as_u32()),
            "native-only transients need lifecycle notifications too"
        );
        reactor.handle_event(Event::ApplicationGloballyActivated(info.pid));
        assert!(reactor.transient_blocks_mouse_focus());
        reactor.handle_event(Event::ApplicationGloballyActivated(main.pid));
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        // Attached sheets/popovers are classified by the appearance query but
        // excluded from the parent-filtered manageable-window Space inventory.
        let main_wsid = reactor.test_window_server_id(main);
        assert!(reactor.state.windows.is_window_visible(main_wsid));
        reactor.space_state.membership_complete = true;
        reactor.reconcile_authoritative_active_window_snapshot(vec![], false, &[]);
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        assert!(
            !reactor.state.windows.is_window_visible(main_wsid),
            "ordinary snapshot absence must still hide normal windows"
        );
        reactor.handle_event(Event::WindowServerHidden(info.id));
        reactor.reconcile_authoritative_active_window_snapshot(vec![], false, &[]);
        assert!(!reactor.transient_blocks_mouse_focus());
        reactor.handle_event(Event::WindowServerUnhidden(info.id));
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        window_server::set_window_spaces_override(info.id, Some(vec![99]));
        reactor.handle_event(Event::WindowServerDestroyed(
            info.id,
            space,
            SpaceEventKind::User,
        ));
        window_server::set_window_spaces_override(info.id, None);
        assert!(!reactor.transient_blocks_mouse_focus());
        assert!(reactor.transient_focus.windows.contains_key(&info.id));
        // A delayed departure from the old Space must preserve a visible return.
        window_server::set_window_spaces_override(info.id, Some(vec![space.get()]));
        reactor.handle_event(Event::WindowServerDestroyed(
            info.id,
            SpaceId::new(99),
            SpaceEventKind::User,
        ));
        window_server::set_window_spaces_override(info.id, None);
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        reactor.handle_event(Event::WindowServerAppeared(info.id, space, SpaceEventKind::User));
        assert!(!reactor.transient_blocks_mouse_focus());
        reactor.transient_focus.native(info.id, info.pid, space, Some(Blocking));
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
        assert!(reactor.refreshes_blocked());
        reactor.handle_loop_event(Event::WindowClosed(info.id));
        assert!(!reactor.transient_blocks_mouse_focus());
        assert!(reactor.state.windows.contains_window(main));
        reactor.transient_focus.native(info.id, info.pid, space, Some(Blocking));
        reactor.handle_event(Event::ApplicationThreadTerminated(info.pid));
        assert!(!reactor.transient_blocks_mouse_focus());
    }
}

#[test]
fn admission_loss_suspends_membership_until_return_or_destruction() {
    for (role, subrole, standard, root, manage) in [
        ("AXWindow", "AXDialog", false, true, None),
        ("AXWindow", "AXSystemDialog", false, true, Some(true)),
        ("AXSheet", "", false, false, Some(true)),
        ("AXPopover", "", false, false, Some(true)),
        ("AXWindow", "AXStandardWindow", false, true, None),
        ("AXWindow", "AXStandardWindow", true, false, None),
    ] {
        let cfg = crate::common::config::VirtualWorkspaceSettings {
            default_workspace_count: 2,
            app_rules: vec![crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp2".into()),
                manage,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut reactor = test_reactor_with_workspace_settings(&cfg);
        let mut apps = Apps::new();
        let space = SpaceId::new(1);
        apps.make_app_and_settle_on_screen(
            &mut reactor,
            CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.)),
            space,
            2,
            make_windows(1),
        );
        let wid = WindowId::new(2, 1);
        let home = reactor.test_workspace_for_window(space, wid).unwrap();
        let other = reactor.test_workspace(space, 1);
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(1));
        let original = reactor.state.windows.window(wid).unwrap().info.clone();
        let mut info = original.clone();
        info.ax_role = Some(role.into());
        info.ax_subrole = Some(subrole.into());
        info.is_standard = standard;
        info.is_root = root;
        let popup = WindowId::new(2, 2);
        let mut popup_info = info.clone();
        popup_info.sys_id = Some(WindowServerId::new(20002));
        for _ in 0..2 {
            reactor.discover_test_windows(
                2,
                vec![(wid, info.clone()), (popup, popup_info.clone())],
                vec![],
            );
            assert!(!reactor.state.windows.is_admitted(wid));
            assert_eq!(reactor.test_workspace_for_window(space, wid), Some(home));
            assert!(reactor.test_workspace_for_window(space, popup).is_none());
            assert_eq!(
                reactor.state.windows.window(wid).unwrap().info.ax_subrole,
                info.ax_subrole
            );
        }
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        // Selecting the owning workspace must not resume an inadmissible window.
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(0));
        assert!(!reactor.state.windows.is_admitted(wid));
        assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(1));
        reactor.discover_test_windows(2, vec![(wid, original)], vec![popup]);
        assert!(reactor.state.windows.is_admitted(wid));
        assert_eq!(reactor.test_workspace_for_window(space, wid), Some(home));
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace(space),
            Some(other)
        );
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(0));
        assert!(has_window_in_layout(&mut reactor, space, screen, wid));
        // Permanent destruction must still discard retained ownership.
        reactor.discover_test_windows(2, vec![(wid, info)], vec![popup]);
        reactor.handle_event(Event::WindowDestroyed(wid));
        assert!(reactor.test_workspace_for_window(space, wid).is_none());
        assert!(!reactor.state.windows.contains_window(wid));
    }
}

#[test]
fn ax_reclassification_updates_blocking_and_preserves_native_only_identity() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
        vec![Some(space)],
    ));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
    reactor.handle_event(Event::ApplicationGloballyActivated(2));
    let wid = WindowId::new(2, 1);
    let wsid = reactor.test_window_server_id(wid);
    let mut info = reactor.state.windows.window(wid).unwrap().info.clone();
    info.ax_role = Some("AXWindow".into());
    info.ax_subrole = Some("AXDialog".into());
    reactor.discover_test_windows(2, vec![(wid, info.clone())], vec![]);
    assert!(reactor.transient_blocks_mouse_focus());
    assert!(!reactor.state.windows.window(wid).unwrap().is_admitted());
    info.ax_subrole = Some("AXStandardWindow".into());
    reactor.discover_test_windows(2, vec![(wid, info.clone())], vec![]);
    assert!(!reactor.transient_blocks_mouse_focus());
    assert!(reactor.state.windows.window(wid).unwrap().is_admitted());
    let mut native = reactor.state.windows.get_window_server_info(wsid).unwrap();
    reactor.transient_focus.native(native.id, native.pid, space, Some(Blocking));
    // Missing AX role metadata cannot erase positive native evidence.
    info.ax_role = None;
    info.ax_subrole = None;
    reactor.discover_test_windows(2, vec![(wid, info)], vec![]);
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.state.windows.reconcile_ax_identity(wid, Some(WindowServerId::new(999)));
    assert!(reactor.state.windows.tracked_window_id(wsid).is_none());
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.handle_event(Event::WindowClosed(wsid));
    assert!(!reactor.transient_blocks_mouse_focus());
    native.id = WindowServerId::new(999);
    reactor.transient_focus.native(native.id, native.pid, space, Some(Blocking));
    reactor.state.windows.track_window_server_info(native);
    reactor.state.windows.observe_native_space(native.id, space, true);
    assert!(reactor.transient_blocks_mouse_focus());
    window_server::set_window_spaces_override(native.id, Some(vec![]));
    window_server::set_window_ordered_in_override(native.id, Some(false));
    window_server::set_window_suitability_override(native.id, Some(false));
    reactor.handle_event(Event::WindowServerDestroyed(
        native.id,
        space,
        SpaceEventKind::User,
    ));
    window_server::set_window_suitability_override(native.id, None);
    window_server::set_window_spaces_override(native.id, None);
    window_server::set_window_ordered_in_override(native.id, None);
    assert!(!reactor.transient_blocks_mouse_focus());
    assert!(!reactor.state.windows.contains_window(wid));
}

#[test]
fn managed_attached_window_requires_explicit_standard_rule() {
    let (mut apps, mut reactor, space, main, _) = pending_activation_context();
    let id = WindowServerId::new(20003);
    reactor.transient_focus.native(id, main.pid, space, Some(Blocking));
    let wid = WindowId::new(main.pid, 3);
    let mut info = make_windows(1).remove(0);
    info.sys_id = Some(id);
    info.ax_role = Some("AXWindow".into());
    info.ax_subrole = Some("AXStandardWindow".into());
    reactor.handle_event(Event::WindowCreated(wid, info, None, None));
    for (role, subrole, manage, minimized, admitted) in [
        (Some("AXWindow"), Some("AXStandardWindow"), None, false, false),
        (
            Some("AXWindow"),
            Some("AXStandardWindow"),
            Some(false),
            false,
            false,
        ),
        (
            Some("AXWindow"),
            Some("AXStandardWindow"),
            Some(true),
            false,
            true,
        ),
        (
            Some("AXWindow"),
            Some("AXStandardWindow"),
            Some(true),
            true,
            false,
        ),
        (Some("AXWindow"), Some("AXDialog"), Some(true), false, false),
        (
            Some("AXWindow"),
            Some("AXSystemDialog"),
            Some(true),
            false,
            false,
        ),
        (
            Some("AXSheet"),
            Some("AXStandardWindow"),
            Some(true),
            false,
            false,
        ),
        (Some("AXPopover"), None, Some(true), false, false),
        (Some("AXWindow"), Some("AXUnknown"), Some(true), false, false),
        (Some("AXWindow"), None, Some(true), false, false),
        (None, Some("AXStandardWindow"), Some(true), false, false),
    ] {
        let window = reactor.state.windows.window_mut(wid).unwrap();
        window.info.ax_role = role.map(str::to_owned);
        window.info.ax_subrole = subrole.map(str::to_owned);
        window.info.is_minimized = minimized;
        window.manage_override = manage;
        assert_eq!(window.is_admitted(), admitted, "{role:?} {subrole:?} {manage:?}");
    }
    assert!(reactor.test_workspace_for_window(space, wid).is_none());
    reactor.handle_event(Event::WindowServerAppeared(id, space, SpaceEventKind::User));
    assert!(!reactor.state.windows.window(wid).unwrap().native_transient);
    apps.simulate_until_quiet(&mut reactor);
}

#[test]
fn managed_attached_window_tiles_without_blocking_hover_focus() {
    let cfg = crate::common::config::VirtualWorkspaceSettings {
        app_rules: vec![crate::common::config::AppWorkspaceRule {
            app_id: Some("com.testapp2".into()),
            title_regex: Some("^Settings$".into()),
            ax_role: Some("AXWindow".into()),
            ax_subrole: Some("AXStandardWindow".into()),
            manage: Some(true),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut reactor = test_reactor_with_workspace_settings(&cfg);
    let mut apps = Apps::new();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let wid = WindowId::new(2, 2);
    let id = WindowServerId::new(20002);
    let mut windows = make_windows(2);
    windows[1].title = "Settings".into();
    windows[1].is_root = false;
    windows[1].ax_role = Some("AXWindow".into());
    windows[1].ax_subrole = Some("AXStandardWindow".into());
    reactor.transient_focus.native(id, wid.pid, space, Some(Blocking));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, wid.pid, windows);

    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::ApplicationGloballyActivated(wid.pid));
    assert!(reactor.state.windows.window(wid).unwrap().native_transient);
    assert_eq!(
        reactor.state.windows.window(wid).unwrap().manage_override,
        Some(true)
    );
    assert!(reactor.query_window_info(wid).is_some_and(|window| !window.is_floating));
    assert!(has_window_in_layout(&mut reactor, space, screen, wid));
    assert!(!reactor.transient_blocks_mouse_focus());
    assert!(reactor.transient_focus.windows.contains_key(&id));
    let parent = WindowId::new(wid.pid, 1);
    crate::sys::window_server::set_window_parent_override(
        id,
        Some(Some(WindowServerId::new(20001))),
    );
    reactor.handle_event(Event::WindowServerFocusChanged(wid, space));
    assert!(reactor.query_window_info(wid).unwrap().is_focused);
    reactor.handle_event(Event::WindowServerFocusChanged(parent, space));
    assert!(reactor.query_window_info(parent).unwrap().is_focused);
    reactor.handle_event(Event::WindowServerFocusChanged(wid, space));
    assert!(reactor.query_window_info(wid).unwrap().is_focused);

    reactor.state.windows.window_mut(wid).unwrap().manage_override = None;
    assert!(reactor.transient_blocks_mouse_focus());
    assert_eq!(reactor.resolve_native_focus(wid), parent);
    reactor.state.windows.window_mut(wid).unwrap().manage_override = Some(true);
    reactor.state.windows.window_mut(wid).unwrap().info.ax_subrole = Some("AXDialog".into());
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.state.windows.window_mut(wid).unwrap().info.ax_subrole =
        Some("AXStandardWindow".into());
    assert!(!reactor.transient_blocks_mouse_focus());

    let native_only = WindowServerId::new(20003);
    reactor.transient_focus.native(native_only, wid.pid, space, Some(Blocking));
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.transient_focus.windows.remove(&native_only);
    reactor.transient_focus.native(id, wid.pid + 1, space, Some(Blocking));
    reactor.handle_event(Event::ApplicationGloballyActivated(wid.pid + 1));
    assert!(reactor.transient_blocks_mouse_focus());
    crate::sys::window_server::set_window_parent_override(id, None);
}

#[test]
fn only_current_actor_exit_clears_native_blockers() {
    let (_, mut reactor, space, main, info) = pending_activation_context();
    let active = reactor.app_manager.apps[&main.pid].handle.clone();
    let (stale, _) = AppThreadHandle::channel();
    reactor.transient_focus.native(info.id, main.pid, space, Some(Blocking));
    reactor.handle_event(Event::AppActorExited(main.pid, stale));
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.handle_event(Event::AppActorExited(main.pid, active));
    assert!(!reactor.transient_blocks_mouse_focus());
}

#[test]
fn rule_owned_window_survives_late_cross_display_notifications() {
    use crate::layout_engine::systems::LayoutSystem;
    let mut settings = shared_settings();
    settings.app_rules = vec![crate::common::config::AppWorkspaceRule {
        app_id: Some("com.testapp1".into()),
        workspace: Some(WorkspaceSelector::Index(1)),
        ..Default::default()
    }];
    let (mut apps, mut reactor, a, b) = two_displays(settings);
    let window = WindowId::new(1, 1002);
    let wsid = WindowServerId::new(1002);
    let frame = CGRect::new(CGPoint::new(1500., 200.), CGSize::new(400., 400.));
    reactor.handle_event(Event::WindowCreated(
        window,
        make_window_info(frame, Some(wsid), "Ghostty", None),
        None,
        None,
    ));
    assert_eq!(
        reactor.assigned_space_for_window_id(window),
        Some(a),
        "creation finalization"
    );
    let owner = reactor.state.windows.workspace_for_window(window).unwrap();
    for _ in 0..2 {
        reactor.handle_event(Event::WindowServerAppeared(wsid, b, SpaceEventKind::User));
        assert_eq!(
            reactor.state.windows.workspace_for_window(window),
            Some(owner),
            "late appearance"
        );
        reactor.send_layout_event(LayoutEvent::WindowAdded(b, window));
        assert_eq!(
            reactor.state.windows.workspace_for_window(window),
            Some(owner),
            "duplicate add"
        );
        reactor.reconcile_windows_in_authoritative_active_snapshot(&[(wsid, Some(b))], &[]);
        assert_eq!(
            reactor.state.windows.workspace_for_window(window),
            Some(owner),
            "pending snapshot"
        );
    }
    apps.simulate_until_quiet(&mut reactor);
    let workspace = &reactor.layout_manager.layout_engine.workspaces()[owner];
    assert!(
        workspace
            .layout_system
            .contains_window(workspace.active_layout().unwrap(), window)
    );
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(a));
    assert!(shared_left().contains(apps.windows[&window].frame.mid()));
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(b)],
        |s| {
            s.membership_complete = true;
            s.active_window_spaces.insert(wsid, a);
        },
    ));
    assert!(reactor.state.windows.record(window).unwrap().pending_transfer().is_none());
    let before = test_layout(&mut reactor, a, shared_left());
    let focused = reactor.layout_manager.layout_engine.focused_window();
    apps.requests();
    for _ in 0..2 {
        reactor.handle_event(Event::WindowServerAppeared(wsid, b, SpaceEventKind::User));
        reactor.send_layout_event(LayoutEvent::WindowAdded(b, window));
    }
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), focused);
    assert!(reactor.state.windows.record(window).unwrap().pending_transfer().is_none());
    assert!(apps.requests().is_empty(), "duplicates must not write geometry");
    assert_eq!(reactor.state.windows.workspace_for_window(window), Some(owner));
    assert_eq!(test_layout(&mut reactor, a, shared_left()), before);
}

#[test]
fn native_fullscreen_restores_middle_window_exactly_across_notification_orderings() {
    use crate::model::window_store::InventoryWindowObservation;
    for mode in [LayoutMode::Scrolling] {
        for early in 0..8 {
            let mut apps = Apps::new();
            let mut reactor = test_reactor();
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
            let space = SpaceId::new(1);
            let fullscreen = SpaceId::new(0x400000001);
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

            apps.make_app_and_settle(&mut reactor, 1, make_windows(3));
            let window = WindowId::new(1, 2);
            let wsid = reactor.test_window_server_id(window);
            let original = test_layout(&mut reactor, space, screen);
            let native_frames: Vec<_> =
                original.iter().map(|(wid, _)| (*wid, apps.windows[wid].frame)).collect();
            let topology =
                reactor.layout_manager.layout_engine.serialize_to_string(&reactor.state.windows);
            if early >= 6 {
                reactor.mark_test_window_visible_in_space(wsid, space);
            }
            if early == 1 || early >= 6 {
                let outcome = topology_workflow::handle_window_server_destroyed(
                    &mut reactor.state,
                    &reactor.transaction_manager,
                    &mut reactor.drag_manager,
                    topology_workflow::WindowServerLifecyclePayload {
                        window_server_id: wsid,
                        space,
                        kind: SpaceEventKind::User,
                    },
                    topology_workflow::WindowServerDestroyedObservations {
                        resolved_space: Some(space),
                        active_spaces: [space].into_iter().collect(),
                        ordered_in: Some(false),
                        suitable: Some(true),
                    },
                )
                .unwrap();
                reactor.apply_event_outcome(outcome);
            } else if early == 2 {
                let retired = reactor.state.windows.reconcile_app_inventory(
                    1,
                    &[WindowId::new(1, 1), WindowId::new(1, 3)],
                    &HashSet::default(),
                    |_, info| InventoryWindowObservation {
                        info,
                        suitable: Some(true),
                        ordered_in: Some(false),
                    },
                );
                assert!(retired.is_empty(), "ordered out is not closed");
            }
            if early >= 6 {
                // The log reports native departure, then an ordered-out resize
                // to the fullscreen content rect before fullscreen membership.
                reactor.handle_event(Event::WindowServerHidden(wsid));
                reactor.handle_event(Event::WindowFrameChanged(
                    window,
                    CGRect::new(CGPoint::new(0., 1.), CGSize::new(1000., 999.)),
                    Some(reactor.transaction_manager.get_last_sent_txid(wsid)),
                    Requested(false),
                    Some(if early == 7 {
                        MouseState::Down
                    } else {
                        MouseState::Up
                    }),
                ));
                if early == 7 {
                    reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
                }
            }
            if early == 3 || early == 4 {
                reactor.space_state.fullscreen_spaces.insert(fullscreen);
                if early == 4 {
                    crate::sys::window_server::set_window_spaces_override(
                        wsid,
                        Some(vec![fullscreen.get()]),
                    );
                }
                // Native membership can lose the window before fullscreen entry
                // or an ordered-out notification identifies the transition.
                let visible = [WindowId::new(1, 1), WindowId::new(1, 3)]
                    .map(|wid| (reactor.test_window_server_id(wid), Some(space)))
                    .to_vec();
                reactor.reconcile_authoritative_active_window_snapshot(visible, false, &[]);
                if early == 3 {
                    assert!(
                        !reactor.state.windows.is_temporarily_unavailable(window),
                        "fullscreen topology alone does not identify this window as fullscreen"
                    );
                }
                if early == 4 {
                    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
                    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
                    assert!(
                        !test_layout(&mut reactor, space, screen)
                            .iter()
                            .any(|(wid, _)| *wid == window),
                        "fullscreen must not leave an empty tile after workspace activation: {mode:?}"
                    );
                    crate::sys::window_server::set_window_spaces_override(wsid, None);
                }
            }
            window_server_appeared(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
            window_server_appeared(&mut reactor, wsid, space, SpaceEventKind::User);
            if early == 5 {
                // Exit is visible to the live query before the Space inventory catches up.
                reactor.space_state.fullscreen_spaces.clear();
                crate::sys::window_server::set_window_spaces_override(
                    wsid,
                    Some(vec![space.get()]),
                );
                let visible = [WindowId::new(1, 1), WindowId::new(1, 3)]
                    .map(|wid| (reactor.test_window_server_id(wid), Some(space)))
                    .to_vec();
                reactor.reconcile_authoritative_active_window_snapshot(visible, false, &[]);
                window_server_appeared(&mut reactor, wsid, space, SpaceEventKind::User);
                let windows = (1..=3)
                    .map(|idx| {
                        let wid = WindowId::new(1, idx);
                        (wid, reactor.state.windows.window(wid).unwrap().info.clone())
                    })
                    .collect();
                reactor.discover_test_windows(1, windows, vec![]);
                crate::sys::window_server::set_window_spaces_override(wsid, None);
            }
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(
                test_layout(&mut reactor, space, screen),
                original,
                "{mode:?}, order={early}"
            );
            // Workspace switches and hiding during a stale snapshot can change focus.
            // The geometry assertions still require the exact original arrangement.
            if early < 4 {
                assert_eq!(
                    reactor
                        .layout_manager
                        .layout_engine
                        .serialize_to_string(&reactor.state.windows),
                    topology
                );
            }
            for (wid, frame) in native_frames {
                assert!(
                    apps.windows[&wid].frame.same_as(frame),
                    "native frame {mode:?} {wid:?}"
                );
            }
            // AX replacement must rekey the retained middle node in place.
            let replacement = WindowId::new(1, 99);
            let info = reactor.state.windows.window(window).unwrap().info.clone();
            reactor.discover_test_windows(1, vec![(replacement, info)], vec![
                WindowId::new(1, 1),
                WindowId::new(1, 3),
            ]);
            let rekeyed: Vec<_> = original
                .iter()
                .map(|&(wid, frame)| (if wid == window { replacement } else { wid }, frame))
                .collect();
            assert_eq!(test_layout(&mut reactor, space, screen), rekeyed);
            reactor.handle_event(Event::WindowClosed(wsid));
            assert!(!reactor.state.windows.contains_window(replacement));
            assert!(
                !test_layout(&mut reactor, space, screen).iter().any(|(wid, _)| *wid == window)
            );
        }
    }
}

#[test]
fn presentation_inventory_tracks_visibility_without_forgetting_layout() {
    // Application hiding uses the same AX suspension events as minimization.
    for native in [false, true] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let wid = WindowId::new(1, 1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
        let wsid = reactor.test_window_server_id(wid);
        let assignment = reactor.state.windows.workspace_for_window(wid);
        let positions = reactor
            .query_windows(Some(space))
            .iter()
            .map(|w| (w.id, w.layout_position))
            .collect::<Vec<_>>();
        assert!(reactor.query_window_info(wid).is_some());
        for duplicate in [false, true] {
            if native {
                reactor.handle_event(Event::WindowServerHidden(wsid));
                if !duplicate {
                    assert!(!reactor.state.windows.is_temporarily_unavailable(wid));
                }
            }
            let outcome = reactor.dispatch_workflow(Event::WindowMinimized(wid)).unwrap();
            assert_eq!(
                outcome
                    .wm_events
                    .iter()
                    .filter(|e| matches!(e, WmEvent::OverviewChanged))
                    .count(),
                usize::from(!duplicate)
            );
            reactor.apply_event_outcome(outcome);
            assert!(reactor.query_window_info(wid).is_none());
            assert!(
                reactor
                    .query_workspaces(Some(space))
                    .iter()
                    .all(|ws| ws.windows.iter().all(|w| w.id != wid))
            );
            assert_eq!(reactor.state.windows.workspace_for_window(wid), assignment);
        }
        if native {
            reactor.handle_event(Event::WindowServerUnhidden(wsid));
            assert!(reactor.state.windows.is_temporarily_unavailable(wid));
        }
        reactor.handle_event(Event::WindowDeminiaturized(wid));
        apps.simulate_until_quiet(&mut reactor);
        assert!(reactor.query_window_info(wid).is_some());
        assert_eq!(reactor.state.windows.workspace_for_window(wid), assignment);
        assert_eq!(
            reactor
                .query_windows(Some(space))
                .iter()
                .map(|w| (w.id, w.layout_position))
                .collect::<Vec<_>>(),
            positions
        );
        reactor.handle_event(Event::WindowDestroyed(wid));
        assert!(reactor.query_window_info(wid).is_none());
        assert!(!reactor.state.windows.contains_window(wid));
    }
}

#[test]
fn late_picker_registration_respects_the_latest_native_focus() {
    #[derive(Clone, Copy, Debug)]
    enum Step {
        NativeFocus(i32),
        Register(&'static str),
        RegisterStandard,
        TitleChanged,
        FocusEditor,
        Deactivate,
        Activate(i32),
    }
    use Step::*;

    let cases: &[(&[Step], usize)] = &[
        (&[NativeFocus(1), Register("Live Grep")], 1),
        (
            &[
                Register("Live Grep"),
                NativeFocus(1),
                Deactivate,
                Activate(2),
                Activate(1),
                FocusEditor,
            ],
            1,
        ),
        (
            &[
                Register("Live Grep"),
                NativeFocus(1),
                Deactivate,
                Activate(2),
                Activate(1),
                NativeFocus(1),
            ],
            2,
        ),
        (
            &[
                Register("Live Grep"),
                NativeFocus(1),
                Deactivate,
                Activate(2),
                NativeFocus(1),
                Activate(1),
            ],
            2,
        ),
        (&[NativeFocus(1), FocusEditor, Register("Live Grep")], 0),
        (&[NativeFocus(1), Register(""), TitleChanged], 1),
        (&[Register(""), NativeFocus(1), TitleChanged], 1),
        (
            &[
                RegisterStandard,
                NativeFocus(1),
                TitleChanged,
                NativeFocus(1),
            ],
            1,
        ),
        (&[NativeFocus(1), Register(""), FocusEditor, TitleChanged], 0),
        (
            &[
                Deactivate,
                NativeFocus(1),
                Register("Live Grep"),
                Activate(1),
            ],
            1,
        ),
        (&[NativeFocus(2), Register("Live Grep")], 0),
        (
            &[
                NativeFocus(1),
                Register(""),
                Activate(2),
                Activate(1),
                TitleChanged,
            ],
            0,
        ),
    ];
    for &(steps, expected_warps) in cases {
        let settings = crate::common::config::VirtualWorkspaceSettings {
            app_rules: vec![crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp1".into()),
                title_regex: Some("^(Fuzzy Finder|Live Grep)$".into()),
                manage: Some(false),
                track_focus: true,
                follow_parent: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut reactor = test_reactor_with_workspace_settings(&settings);
        reactor.config.virtual_workspaces.reapply_app_rules_on_title_change = true;
        let mut apps = Apps::new();
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        let editor = WindowId::new(1, 1);
        make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(editor));
        reactor.handle_event(Event::WindowServerFocusChanged(editor, space));
        reactor.config.settings.mouse_follows_focus = true;
        reactor.handle_event(Event::PointerFocusIntent(None, Instant::now()));
        let dialog = WindowId::new(1, 2);
        let native_id = 10_002;
        crate::sys::window_server::set_window_parent_override(
            WindowServerId::new(native_id),
            Some(Some(reactor.test_window_server_id(editor))),
        );
        let (input_tx, mut input_rx) = actor::channel();
        reactor.communication_manager.input_tx = Some(input_tx);
        let mut info = make_window(2);
        info.sys_id = Some(WindowServerId::new(native_id));
        info.ax_role = Some("AXWindow".into());
        info.ax_subrole = Some("AXDialog".into());
        let center = info.frame.mid();
        for &step in steps {
            match step {
                NativeFocus(pid) => reactor.handle_event(Event::WindowServerFocusChanged(
                    WindowId::new(pid, native_id),
                    space,
                )),
                Register(title) => {
                    info.title = title.into();
                    reactor.handle_event(Event::WindowCreated(dialog, info.clone(), None, None));
                }
                RegisterStandard => {
                    info.title.clear();
                    info.ax_subrole = Some("AXStandardWindow".into());
                    reactor.handle_event(Event::WindowCreated(dialog, info.clone(), None, None));
                    assert!(reactor.state.windows.is_admitted(dialog));
                }
                TitleChanged => {
                    reactor.handle_event(Event::WindowTitleChanged(dialog, "Live Grep".into()))
                }
                FocusEditor => reactor.handle_event(Event::WindowServerFocusChanged(editor, space)),
                Deactivate => reactor.handle_event(Event::ApplicationGloballyDeactivated(1)),
                Activate(pid) => {
                    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
                    reactor.handle_event(Event::ApplicationActivated(pid, Quiet::No));
                }
            }
        }
        crate::sys::window_server::set_window_parent_override(WindowServerId::new(native_id), None);
        reactor.handle_event(Event::WindowTitleChanged(editor, "Edited file".into()));
        let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
            .filter_map(|(_, request)| match request {
                input::Request::FocusPointer(pointer) => pointer.window,
                input::Request::Warp(point) if point == center => {
                    Some(WindowServerId::new(native_id))
                }
                _ => None,
            })
            .collect();
        let picker_warps = warps.iter().filter(|id| id.as_u32() == native_id).count();
        assert_eq!(picker_warps, expected_warps, "{steps:?}");
        if matches!(steps.first(), Some(RegisterStandard)) {
            assert_eq!(
                warps,
                [WindowServerId::new(native_id)],
                "reclassifying a focused window must preserve native focus"
            );
        }
        assert!(!has_window_in_layout(&mut reactor, space, screen, dialog));
        assert!(has_window_in_layout(&mut reactor, space, screen, editor));
    }
}

#[test]
fn unmanaged_dialog_tracks_hover_and_keyboard_focus_without_joining_layout() {
    for hover in [false, true] {
        let settings = crate::common::config::VirtualWorkspaceSettings {
            app_rules: vec![crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp1".into()),
                title_regex: Some("^Fuzzy Finder$".into()),
                manage: Some(false),
                track_focus: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut reactor = test_reactor_with_workspace_settings(&settings);
        let mut apps = Apps::new();
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        let editor = WindowId::new(1, 1);
        let dialog = WindowId::new(1, 2);
        let mut windows = make_windows(2);
        windows[1].title = "Fuzzy Finder".into();
        windows[1].ax_role = Some("AXWindow".into());
        windows[1].ax_subrole = Some("AXStandardWindow".into());
        let dialog_frame = windows[1].frame;
        make_active_app(&mut apps, &mut reactor, 1, windows, Some(editor));
        reactor.handle_event(Event::WindowServerFocusChanged(editor, space));
        apps.simulate_until_quiet(&mut reactor);
        let wsid = reactor.test_window_server_id(dialog);
        let (input_tx, mut input_rx) = actor::channel();
        reactor.communication_manager.input_tx = Some(input_tx);
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        reactor.config.settings.mouse_follows_focus = true;
        if hover {
            reactor.handle_event(Event::MouseMoved(wsid));
            assert!(matches!(
                raise_rx.try_recv().expect("hover raises the dialog").1,
                raise_manager::Event::MouseRaiseRequest(request, _)
                    if request.focus_window.map(|(window, _)| window) == Some(dialog)
            ));
        } else {
            reactor.handle_event(Event::PointerFocusIntent(None, Instant::now()));
        }
        reactor.handle_event(Event::WindowServerFocusChanged(dialog, space));
        let destinations: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
            .filter_map(|(_, request)| match request {
                input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
                input::Request::Warp(point) => Some(point),
                input::Request::WarpRelative { .. } => panic!("unexpected relative warp"),
                _ => None,
            })
            .collect();
        if hover {
            assert!(destinations.is_empty(), "hover must leave the pointer in place");
        } else {
            assert_eq!(destinations, [dialog_frame.mid()]);
        }
        assert!(reactor.test_workspace_for_window(space, dialog).is_none());
        assert!(!has_window_in_layout(&mut reactor, space, screen, dialog));
        assert!(has_window_in_layout(&mut reactor, space, screen, editor));
        assert_eq!(
            reactor.state.windows.window(dialog).unwrap().frame_monotonic,
            dialog_frame
        );
        if !hover {
            reactor.handle_event(Event::WindowDestroyed(dialog));
            reactor.handle_event(Event::WindowServerFocusChanged(editor, space));
            assert!(
                std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| matches!(
                    request,
                    input::Request::FocusPointer(_) | input::Request::Warp(_)
                )),
                "closing the dialog should follow keyboard focus back to the editor"
            );
        }
    }
}

#[test]
fn excluded_tooltip_focus_does_not_raise_or_warp_its_document() {
    for (mode, native_parent) in [LayoutMode::Scrolling]
        .into_iter()
        .flat_map(|mode| [false, true].map(move |parent| (mode, parent)))
    {
        for mouse_moved in [false, true] {
            let (mut apps, mut reactor) = test_context();
            let space = SpaceId::new(1);
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

            let document = WindowId::new(1, 1);
            make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(document));
            reactor.handle_event(Event::WindowServerFocusChanged(document, space));
            apps.simulate_until_quiet(&mut reactor);
            let tooltip = WindowId::new(1, 2);
            let tooltip_server = WindowServerId::new(10002);
            let mut info = make_window(2);
            info.is_standard = false;
            info.is_resizable = false;
            info.title.clear();
            info.ax_role = Some("AXWindow".into());
            info.ax_subrole = Some("AXUnknown".into());
            info.sys_id = Some(tooltip_server);
            info.frame = CGRect::new(CGPoint::new(21., 663.), CGSize::new(76., 34.));
            reactor.handle_event(Event::WindowCreated(tooltip, info, None, None));
            assert!(!reactor.state.windows.is_admitted(tooltip));
            crate::sys::window_server::set_window_parent_override(
                tooltip_server,
                Some(native_parent.then(|| reactor.test_window_server_id(document))),
            );
            reactor.config.settings.mouse_follows_focus = true;
            let (input_tx, mut input_rx) = actor::channel();
            reactor.communication_manager.input_tx = Some(input_tx);
            let (raise_tx, mut raise_rx) = actor::channel();
            reactor.communication_manager.raise_manager_tx = raise_tx;

            reactor.handle_event(Event::WindowServerFocusChanged(tooltip, space));
            if mouse_moved {
                for _ in 0..2 {
                    reactor
                        .handle_event(Event::MouseMoved(reactor.test_window_server_id(document)));
                }
            }
            reactor.handle_event(Event::WindowServerHidden(tooltip_server));
            reactor.handle_event(Event::WindowClosed(tooltip_server));
            reactor.handle_event(Event::WindowServerFocusChanged(document, space));

            assert!(
                raise_rx.try_recv().is_err(),
                "mode={mode:?}, mouse_moved={mouse_moved}, native_parent={native_parent}: a tooltip must not raise its document"
            );
            assert!(
                !std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| matches!(
                    request,
                    input::Request::Warp(_)
                        | input::Request::FocusPointer(_)
                        | input::Request::WarpRelative { .. }
                )),
                "mode={mode:?}, mouse_moved={mouse_moved}, native_parent={native_parent}: a tooltip must not move the cursor"
            );
            assert_eq!(reactor.query_window_info(document).unwrap().is_focused, true);
            crate::sys::window_server::set_window_parent_override(tooltip_server, None);
        }
    }
}

#[test]
fn nonstandard_focus_preserves_admission_claims_and_native_modals() {
    use wm_protocol::WindowClaimFlags;

    use crate::model::window_store::ClaimOwner;

    for (case, native_parent) in ["admitted", "claimed", "native_modal"]
        .into_iter()
        .flat_map(|case| [false, true].map(move |parent| (case, parent)))
    {
        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        let document = WindowId::new(1, 1);
        let target = WindowId::new(1, 2);
        make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(document));
        reactor.handle_event(Event::WindowServerFocusChanged(document, space));
        apps.simulate_until_quiet(&mut reactor);
        let target_server = reactor.test_window_server_id(target);
        let state = reactor.state.windows.window_mut(target).unwrap();
        state.info.is_standard = false;
        state.info.ax_role = Some("AXWindow".into());
        state.info.ax_subrole = Some("AXUnknown".into());
        state.is_manageable = false;
        match case {
            "admitted" => state.manage_override = Some(true),
            "claimed" => {
                reactor
                    .claim_window(
                        target,
                        ClaimOwner(101),
                        WindowClaimFlags::SUPPRESS_FOCUS_FOLLOWS_MOUSE,
                    )
                    .unwrap();
            }
            "native_modal" => {
                state.native_transient = true;
                reactor.transient_focus.native(target_server, target.pid, space, Some(Blocking));
            }
            _ => unreachable!(),
        }
        crate::sys::window_server::set_window_parent_override(
            target_server,
            Some(native_parent.then(|| reactor.test_window_server_id(document))),
        );
        reactor.config.settings.mouse_follows_focus = true;
        let (input_tx, mut input_rx) = actor::channel();
        reactor.communication_manager.input_tx = Some(input_tx);
        reactor.handle_event(Event::WindowServerFocusChanged(target, space));
        let expected_focus = if case == "native_modal" && native_parent {
            document
        } else {
            target
        };
        assert_eq!(
            reactor.main_window(),
            Some(expected_focus),
            "case={case}, native_parent={native_parent}"
        );
        let requests: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
            .map(|(_, request)| request)
            .collect();
        if case == "admitted" {
            assert!(
                requests.iter().any(|request| matches!(
                    request,
                    input::Request::Warp(_) | input::Request::FocusPointer(_)
                )),
                "explicitly admitted nonstandard windows must retain cursor following"
            );
        } else if case == "claimed" {
            assert!(
                requests.iter().any(|request| matches!(
                    request,
                    input::Request::SetFocusFollowsMouseEnabled(false)
                )),
                "a focused nonstandard claim must suppress hover focus"
            );
        } else {
            let (raise_tx, mut raise_rx) = actor::channel();
            reactor.communication_manager.raise_manager_tx = raise_tx;
            reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(document)));
            assert!(
                raise_rx.try_recv().is_err(),
                "native modal focus must block hover raises"
            );
        }
        crate::sys::window_server::set_window_parent_override(target_server, None);
    }
}

#[test]
fn external_application_activation_warps_to_destination() {
    for mode in [LayoutMode::Scrolling] {
        for (enabled, quiet, restored, pointer_on_target) in [
            (true, Quiet::No, false, false),
            (false, Quiet::No, false, false),
            (true, Quiet::Yes, false, false),
            (true, Quiet::No, true, false),
            (true, Quiet::No, false, true),
        ] {
            let (mut apps, mut reactor) = test_context();
            let space = SpaceId::new(1);
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
            reactor.config.settings.layout.scrolling.column_width_ratio = 1.0;
            reactor.config.settings.layout.scrolling.animate = Some(false);
            reactor.config.settings.layout.scrolling.preserve_window_sizes = false;
            reactor
                .layout_manager
                .layout_engine
                .set_layout_settings(&reactor.config.settings.layout);
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

            let source = WindowId::new(1, 1);
            let target = WindowId::new(2, 1);
            apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
            make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(source));
            reactor.send_layout_event(LayoutEvent::WindowFocused(space, source));
            apps.simulate_until_quiet(&mut reactor);
            if mode == LayoutMode::Scrolling {
                let frame = reactor.state.windows.window(target).unwrap().frame_monotonic;
                assert!(
                    !screen.contains(frame.mid()),
                    "destination starts outside the viewport"
                );
            }
            reactor.config.settings.mouse_follows_focus = enabled;
            reactor.suppress_auto_workspace_switch_until_input = restored;
            let hovered = pointer_on_target.then(|| reactor.test_window_server_id(target));
            crate::sys::window_server::set_window_under_cursor_override(Some(hovered));
            if pointer_on_target {
                reactor.handle_event(Event::PointerFocusIntent(hovered, Instant::now()));
            }
            let (input_tx, mut input_rx) = actor::channel();
            reactor.communication_manager.input_tx = Some(input_tx);

            reactor.handle_event(Event::ApplicationGloballyActivated(target.pid));
            reactor.handle_event(Event::ApplicationActivated(target.pid, quiet));

            crate::sys::window_server::set_window_under_cursor_override(None);
            let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
                .filter_map(|(_, request)| match request {
                    input::Request::Warp(point) => Some(point),
                    input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
                    _ => None,
                })
                .collect();
            let expected = if enabled && quiet == Quiet::No && !restored && !pointer_on_target {
                let frame = reactor.state.windows.window(target).unwrap().frame_monotonic;
                assert!(
                    screen.contains(frame.mid()),
                    "activated destination must be revealed"
                );
                vec![frame.mid()]
            } else {
                vec![]
            };
            assert_eq!(
                warps, expected,
                "mode={mode:?}, enabled={enabled}, quiet={quiet:?}, restored={restored}, pointer_on_target={pointer_on_target}"
            );
        }
    }
}

#[test]
fn delayed_native_focus_after_display_drop_preserves_pointer_until_keyboard_input() {
    use crate::actor::drag::{DragMotion, MouseButton};

    let (mut reactor, dragged, _, source, destination, frame, other_screen) =
        reactor_with_window_on_space1_two_displays();
    let sibling = WindowId::new(dragged.pid, 2);
    reactor.add_test_window(sibling, WindowServerId::new(122), Some(source), frame);
    let workspace = reactor.test_workspace(source, 0);
    assert!(reactor.assign_test_window_to_workspace(source, sibling, workspace));
    for window in [dragged, sibling] {
        reactor.send_layout_event(LayoutEvent::WindowAdded(source, window));
    }
    reactor.handle_event(Event::WindowServerFocusChanged(dragged, source));
    reactor.config.settings.mouse_follows_focus = true;
    let point = other_screen.mid();
    let mut held = reactor.state.windows.window(dragged).unwrap().frame_monotonic;
    held.origin.x += 30.;
    reactor.handle_event(Event::WindowFrameChanged(
        dragged,
        held,
        None,
        Requested(false),
        Some(MouseState::Down),
    ));
    reactor.handle_event(Event::DragMotion(DragMotion { point }));
    window_server::set_window_under_cursor_override(Some(None));
    reactor.handle_event(Event::MouseReleased {
        button: MouseButton::Left,
        point,
    });
    window_server::set_window_under_cursor_override(None);
    assert_eq!(reactor.assigned_space_for_window_id(dragged), Some(destination));

    let (input_tx, mut input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);
    let mut warped = || {
        std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| {
            matches!(
                request,
                input::Request::FocusPointer(_)
                    | input::Request::Warp(_)
                    | input::Request::WarpRelative { .. }
            )
        })
    };
    reactor.handle_event(Event::WindowServerFocusChanged(sibling, source));
    assert!(
        !warped(),
        "focus returning to the source display after a drop moved the pointer"
    );
    reactor.handle_event(Event::WindowServerFocusChanged(dragged, destination));
    assert!(
        !warped(),
        "focus settling on the dropped window moved the pointer"
    );
    reactor.handle_event(Event::KeyboardInput);
    reactor.handle_event(Event::WindowServerFocusChanged(sibling, source));
    assert!(warped(), "keyboard-driven focus should move the pointer again");
}

#[test]
fn same_application_native_focus_warps_to_destination() {
    for mode in [LayoutMode::Scrolling] {
        for ax_first in [false, true] {
            for (enabled, restored, pointer_on_target, dragging) in [
                (true, false, false, false),
                (false, false, false, false),
                (true, true, false, false),
                (true, false, true, false),
                (true, false, false, true),
            ] {
                let (mut apps, mut reactor) = test_context();
                let space = SpaceId::new(1);
                let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
                reactor.config.settings.layout.scrolling.column_width_ratio = 1.0;
                reactor.config.settings.layout.scrolling.animate = Some(false);
                reactor.config.settings.layout.scrolling.preserve_window_sizes = false;
                reactor
                    .layout_manager
                    .layout_engine
                    .set_layout_settings(&reactor.config.settings.layout);
                reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

                let source = WindowId::new(1, 1);
                let target = WindowId::new(1, 2);
                make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(source));
                reactor.handle_event(Event::WindowServerFocusChanged(source, space));
                apps.simulate_until_quiet(&mut reactor);
                reactor.config.settings.mouse_follows_focus = enabled;
                reactor.suppress_auto_workspace_switch_until_input = restored;
                let hovered = pointer_on_target.then(|| reactor.test_window_server_id(target));
                crate::sys::window_server::set_window_under_cursor_override(Some(hovered));
                if pointer_on_target {
                    reactor.handle_event(Event::PointerFocusIntent(hovered, Instant::now()));
                }
                let (input_tx, mut input_rx) = actor::channel();
                reactor.communication_manager.input_tx = Some(input_tx);
                if dragging {
                    let mut frame = reactor.state.windows.window(source).unwrap().frame_monotonic;
                    frame.origin.y += 40.;
                    reactor.handle_event(Event::WindowFrameChanged(
                        source,
                        frame,
                        None,
                        Requested(false),
                        Some(MouseState::Down),
                    ));
                    assert!(reactor.is_in_drag());
                }
                let ax_event = Event::ApplicationMainWindowChanged(1, Some(target), Quiet::No);
                if ax_first {
                    reactor.handle_event(ax_event);
                    reactor.handle_event(Event::WindowServerFocusChanged(target, space));
                } else {
                    reactor.handle_event(Event::WindowServerFocusChanged(target, space));
                    reactor.handle_event(ax_event);
                }
                let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
                    .filter_map(|(_, request)| match request {
                        input::Request::Warp(point) => Some(point),
                        input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
                        _ => None,
                    })
                    .collect();
                let expected = if enabled && !restored && !pointer_on_target && !dragging {
                    let frame = reactor.state.windows.window(target).unwrap().frame_monotonic;
                    assert!(
                        screen.contains(frame.mid()),
                        "native destination must be revealed"
                    );
                    vec![frame.mid()]
                } else {
                    vec![]
                };
                assert_eq!(
                    warps, expected,
                    "mode={mode:?}, ax_first={ax_first}, enabled={enabled}, restored={restored}, pointer_on_target={pointer_on_target}, dragging={dragging}"
                );
                reactor.handle_event(Event::WindowServerFocusChanged(target, space));
                assert!(
                    !std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| matches!(
                        request,
                        input::Request::Warp(_) | input::Request::FocusPointer(_)
                    )),
                    "duplicate native focus must not warp"
                );
                crate::sys::window_server::set_window_under_cursor_override(None);
            }
        }
    }
}

#[test]
fn url_link_activation_warps_when_browser_covers_click_source() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    let source = WindowId::new(1, 1);
    let browser = WindowId::new(2, 1);
    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(source));
    reactor.config.settings.mouse_follows_focus = true;
    reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(browser)));
    reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(source)));
    crate::sys::window_server::set_window_under_cursor_override(Some(Some(
        reactor.test_window_server_id(source),
    )));
    reactor.handle_event(Event::PointerFocusIntent(
        Some(reactor.test_window_server_id(source)),
        Instant::now(),
    ));
    reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
    let (input_tx, mut input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);
    crate::sys::window_server::set_window_under_cursor_override(Some(Some(
        reactor.test_window_server_id(browser),
    )));
    reactor.handle_event(Event::ApplicationGloballyActivated(browser.pid));
    reactor.handle_event(Event::ApplicationActivated(browser.pid, Quiet::No));
    crate::sys::window_server::set_window_under_cursor_override(None);
    let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
        .filter_map(|(_, request)| match request {
            input::Request::Warp(point) => Some(point),
            input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
            _ => None,
        })
        .collect();
    let browser_frame = reactor.state.windows.window(browser).unwrap().frame_monotonic;
    assert_eq!(
        warps,
        vec![browser_frame.mid()],
        "opening a link must follow the browser, even when the newly raised browser covers the source click"
    );
}

#[test]
fn external_focus_uses_recent_input_instead_of_raised_window_hit_test() {
    for mode in [LayoutMode::Scrolling] {
        for intent in [
            "source-click",
            "target-click",
            "keyboard-after-click",
            "expired-click",
        ] {
            let (mut apps, mut reactor) = test_context();
            let space = SpaceId::new(1);
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
            reactor.config.settings.layout.scrolling.animate = Some(false);
            reactor
                .layout_manager
                .layout_engine
                .set_layout_settings(&reactor.config.settings.layout);
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

            let source = WindowId::new(1, 1);
            let target = WindowId::new(2, 1);
            apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
            make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(source));
            reactor.config.settings.mouse_follows_focus = true;
            let clicked = if intent == "source-click" {
                source
            } else {
                target
            };
            let captured = Instant::now()
                - if intent == "expired-click" {
                    Duration::from_secs(2)
                } else {
                    Duration::ZERO
                };
            reactor.handle_event(Event::PointerFocusIntent(
                Some(reactor.test_window_server_id(clicked)),
                captured,
            ));
            if intent == "keyboard-after-click" {
                reactor.handle_event(Event::PointerFocusIntent(None, Instant::now()));
            }
            crate::sys::window_server::set_window_under_cursor_override(Some(Some(
                reactor.test_window_server_id(target),
            )));
            let (input_tx, mut input_rx) = actor::channel();
            reactor.communication_manager.input_tx = Some(input_tx);
            reactor.handle_event(Event::ApplicationGloballyActivated(target.pid));
            reactor.handle_event(Event::ApplicationActivated(target.pid, Quiet::No));
            crate::sys::window_server::set_window_under_cursor_override(None);
            let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
                .filter_map(|(_, request)| match request {
                    input::Request::Warp(point) => Some(point),
                    input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
                    _ => None,
                })
                .collect();
            let expected = if intent == "target-click" {
                vec![]
            } else {
                vec![reactor.state.windows.window(target).unwrap().frame_monotonic.mid()]
            };
            assert_eq!(warps, expected, "mode={mode:?}, intent={intent}");
        }
    }
}

#[test]
fn external_focus_warp_uses_animated_destination_after_native_focus() {
    for ratio in [0.6, 1.0] {
        for native_first in [false, true] {
            for same_app in [false, true] {
                let (mut apps, mut reactor) = test_context();
                let space = SpaceId::new(1);
                let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
                reactor.config.settings.layout.scrolling.column_width_ratio = ratio;
                reactor.config.settings.layout.scrolling.max_column_width_ratio = 1.0;
                reactor.config.settings.layout.scrolling.animate = Some(false);
                reactor.config.settings.layout.scrolling.preserve_window_sizes = false;
                reactor
                    .layout_manager
                    .layout_engine
                    .set_layout_settings(&reactor.config.settings.layout);
                reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

                let source = WindowId::new(1, 1);
                let target = if same_app {
                    WindowId::new(1, 2)
                } else {
                    WindowId::new(2, 1)
                };
                if same_app {
                    make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(source));
                } else {
                    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
                    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(source));
                }
                reactor.handle_event(Event::WindowServerFocusChanged(source, space));
                apps.simulate_until_quiet(&mut reactor);
                let old_center =
                    reactor.state.windows.window(target).unwrap().frame_monotonic.mid();
                reactor.config.settings.layout.scrolling.animate = Some(true);
                reactor
                    .layout_manager
                    .layout_engine
                    .set_layout_settings(&reactor.config.settings.layout);
                let (animation_tx, _animation_rx) = super::animation::AnimationSender::channel();
                reactor.animation_tx = Some(animation_tx);
                reactor.config.settings.mouse_follows_focus = true;
                let (input_tx, mut input_rx) = actor::channel();
                reactor.communication_manager.input_tx = Some(input_tx);
                if !same_app {
                    reactor.handle_event(Event::ApplicationGloballyActivated(target.pid));
                }
                if native_first {
                    reactor.handle_event(Event::WindowServerFocusChanged(target, space));
                }
                if same_app {
                    reactor.handle_event(Event::ApplicationMainWindowChanged(
                        target.pid,
                        Some(target),
                        Quiet::No,
                    ));
                } else {
                    reactor.handle_event(Event::ApplicationActivated(target.pid, Quiet::No));
                }
                if !native_first {
                    reactor.handle_event(Event::WindowServerFocusChanged(target, space));
                }
                let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
                    .filter_map(|(_, request)| match request {
                        input::Request::Warp(point) => Some(point),
                        input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
                        _ => None,
                    })
                    .collect();
                let destination = CGPoint::new(
                    if ratio == 1.0 {
                        500.0
                    } else if same_app {
                        700.0
                    } else {
                        300.0
                    },
                    500.0,
                );
                assert!(screen.contains(destination));
                assert_ne!(
                    old_center, destination,
                    "fixture must reveal a different target center"
                );
                assert!(
                    !warps.is_empty(),
                    "missing warp: native_first={native_first}, same_app={same_app}, target={destination:?}"
                );
                assert!(
                    warps.iter().all(|point| *point == destination),
                    "stale warp: native_first={native_first}, same_app={same_app}, warps={warps:?}, target={destination:?}"
                );
            }
        }
    }
}

#[test]
fn hover_focus_preserves_pointer_on_boundary() {
    for mode in [LayoutMode::Scrolling] {
        for enabled in [false, true] {
            let (mut apps, mut reactor) = test_context();
            let space = SpaceId::new(1);
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
            reactor.config.settings.layout.scrolling.animate = Some(false);
            reactor
                .layout_manager
                .layout_engine
                .set_layout_settings(&reactor.config.settings.layout);
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

            let source = WindowId::new(1, 1);
            let target = WindowId::new(2, 1);
            apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
            make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(source));
            apps.simulate_until_quiet(&mut reactor);
            reactor.config.settings.mouse_follows_focus = enabled;
            let (input_tx, mut input_rx) = actor::channel();
            reactor.communication_manager.input_tx = Some(input_tx);
            let (raise_tx, mut raise_rx) = actor::channel();
            reactor.communication_manager.raise_manager_tx = raise_tx;
            reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
            assert!(matches!(
                raise_rx.try_recv().unwrap().1,
                raise_manager::Event::MouseRaiseRequest(..)
            ));
            let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
                .filter_map(|(_, request)| match request {
                    input::Request::Warp(point) => Some(point),
                    input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
                    input::Request::WarpRelative { .. } => {
                        panic!("hover focus must not request a relative warp")
                    }
                    _ => None,
                })
                .collect();
            assert!(
                warps.is_empty(),
                "mode={mode:?}, enabled={enabled}: hover focus must preserve the pointer"
            );
        }
    }
}

#[test]
fn hover_focus_preserves_pointer_after_raise_completion_unless_keyboard_intervenes() {
    for complete_first in [false, true] {
        for keyboard in [false, true] {
            let (mut apps, mut reactor) = test_context();
            let space = SpaceId::new(1);
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
            let source = WindowId::new(1, 1);
            let target = WindowId::new(1, 2);
            make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(source));
            reactor.handle_event(Event::WindowServerFocusChanged(source, space));
            apps.simulate_until_quiet(&mut reactor);
            reactor.config.settings.mouse_follows_focus = true;
            let (input_tx, mut input_rx) = actor::channel();
            reactor.communication_manager.input_tx = Some(input_tx);
            let (raise_tx, mut raise_rx) = actor::channel();
            reactor.communication_manager.raise_manager_tx = raise_tx;
            reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
            assert!(
                matches!(
                    raise_rx.try_recv().unwrap().1,
                    raise_manager::Event::MouseRaiseRequest(..)
                ),
                "hover must request focus"
            );
            if complete_first {
                reactor.handle_event(Event::RaiseCompleted {
                    window_id: target,
                    sequence_id: 0,
                });
            }
            if keyboard {
                reactor.handle_event(Event::PointerFocusIntent(None, Instant::now()));
            }
            reactor.handle_event(Event::WindowServerFocusChanged(target, space));
            if !complete_first {
                reactor.handle_event(Event::RaiseCompleted {
                    window_id: target,
                    sequence_id: 0,
                });
            }
            let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
                .filter_map(|(_, request)| match request {
                    input::Request::Warp(point) => Some(point),
                    input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
                    input::Request::WarpRelative { .. } => {
                        panic!("hover focus must not request a relative warp")
                    }
                    _ => None,
                })
                .collect();
            let expected = if keyboard {
                vec![reactor.state.windows.window(target).unwrap().frame_monotonic.mid()]
            } else {
                vec![]
            };
            assert_eq!(
                warps, expected,
                "complete_first={complete_first}, keyboard={keyboard}"
            );
        }
    }
}

#[test]
fn rapid_hover_focus_notifications_preserve_pointer() {
    for mode in [LayoutMode::Scrolling] {
        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

        let source = WindowId::new(1, 1);
        let first = WindowId::new(1, 2);
        let second = WindowId::new(1, 3);
        make_active_app(&mut apps, &mut reactor, 1, make_windows(3), Some(source));
        reactor.handle_event(Event::WindowServerFocusChanged(source, space));
        apps.simulate_until_quiet(&mut reactor);
        reactor.config.settings.mouse_follows_focus = true;
        let (input_tx, mut input_rx) = actor::channel();
        reactor.communication_manager.input_tx = Some(input_tx);
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        reactor.workspace_switch_manager.pending_focus_mouse_warp = Some(source);
        for target in [first, second] {
            reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
            assert!(matches!(
                raise_rx.try_recv().unwrap().1,
                raise_manager::Event::MouseRaiseRequest(..)
            ));
        }
        for target in [first, second] {
            reactor.handle_event(Event::WindowServerFocusChanged(target, space));
            reactor.handle_event(Event::RaiseCompleted {
                window_id: target,
                sequence_id: 0,
            });
        }
        let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
            .filter_map(|(_, request)| match request {
                input::Request::Warp(point) => Some(point),
                input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
                input::Request::WarpRelative { .. } => {
                    panic!("hover focus must not request a relative warp")
                }
                _ => None,
            })
            .collect();
        assert!(
            warps.is_empty(),
            "mode={mode:?}, rapid hover must not warp: {warps:?}"
        );
    }
}

#[test]
fn hover_focus_layout_response_preserves_pointer() {
    for mode in [LayoutMode::Scrolling] {
        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

        let source = WindowId::new(1, 1);
        let target = WindowId::new(2, 1);
        apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
        make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(source));
        apps.simulate_until_quiet(&mut reactor);
        reactor.config.settings.mouse_follows_focus = true;
        let (input_tx, mut input_rx) = actor::channel();
        reactor.communication_manager.input_tx = Some(input_tx);
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
        assert!(matches!(
            raise_rx.try_recv().unwrap().1,
            raise_manager::Event::MouseRaiseRequest(..)
        ));
        reactor.handle_event(Event::ApplicationGloballyActivated(target.pid));
        reactor.handle_event(Event::ApplicationActivated(target.pid, Quiet::No));
        reactor.handle_event(Event::WindowServerFocusChanged(target, space));
        reactor.handle_layout_response(
            layout::EventResponse {
                changed: true,
                raise_windows: vec![target],
                focus_window: Some(target),
                ..layout::EventResponse::default()
            },
            None,
            None,
        );
        let mut raise_warps = Vec::new();
        while let Ok((_, event)) = raise_rx.try_recv() {
            if let raise_manager::Event::RaiseRequest(request) = event {
                if let Some((_, Some(point))) = request.focus_window {
                    raise_warps.push(point);
                }
            }
        }
        let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
            .filter_map(|(_, request)| match request {
                input::Request::Warp(point) => Some(point),
                input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
                input::Request::WarpRelative { .. } => {
                    panic!("hover focus must not request a relative warp")
                }
                _ => None,
            })
            .collect();
        assert!(
            raise_warps.is_empty(),
            "mode={mode:?}, hover layout must not carry warp: {raise_warps:?}"
        );
        assert!(
            warps.is_empty(),
            "mode={mode:?}, hover activation must not warp: {warps:?}"
        );
        assert_eq!(
            reactor.workspace_switch_manager.pending_focus_mouse_warp, None,
            "hover layout must not schedule a deferred warp"
        );
    }
}

#[test]
fn explicit_focus_after_hover_follows_the_pointer() {
    for menu in [false, true] {
        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        let source = WindowId::new(1, 1);
        let target = WindowId::new(1, 2);
        make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(source));
        reactor.handle_event(Event::WindowServerFocusChanged(source, space));
        apps.simulate_until_quiet(&mut reactor);
        reactor.config.settings.mouse_follows_focus = true;
        let (input_tx, mut input_rx) = actor::channel();
        reactor.communication_manager.input_tx = Some(input_tx);
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
        assert!(matches!(
            raise_rx.try_recv().unwrap().1,
            raise_manager::Event::MouseRaiseRequest(..)
        ));
        if menu {
            reactor.handle_event(Event::RevealWindow(target));
        } else {
            reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
                window_id: target.into(),
                window_server_id: None,
            })));
        }
        reactor.handle_event(Event::WindowServerFocusChanged(target, space));
        let mut warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
            .filter_map(|(_, request)| match request {
                input::Request::Warp(point) => Some(point),
                input::Request::FocusPointer(pointer) => Some(pointer.visible.mid()),
                input::Request::WarpRelative { .. } => {
                    panic!("document focus must not warp between displays")
                }
                _ => None,
            })
            .collect();
        while let Ok((_, event)) = raise_rx.try_recv() {
            if let raise_manager::Event::RaiseRequest(request) = event {
                if let Some((_, Some(point))) = request.focus_window {
                    warps.push(point);
                }
            }
        }
        assert!(
            !warps.is_empty(),
            "menu={menu}: explicit focus after hover must move the cursor"
        );
    }
}

#[test]
fn expired_hover_intent_does_not_suppress_native_focus() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    let source = WindowId::new(1, 1);
    let target = WindowId::new(1, 2);
    make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(source));
    reactor.handle_event(Event::WindowServerFocusChanged(source, space));
    apps.simulate_until_quiet(&mut reactor);
    reactor.config.settings.mouse_follows_focus = true;
    let (input_tx, mut input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);
    let (raise_tx, _raise_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_tx;
    reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
    reactor
        .pointer_focus_targets
        .insert(target, Instant::now() - Duration::from_secs(2));
    reactor.handle_event(Event::WindowServerFocusChanged(target, space));
    assert!(
        std::iter::from_fn(|| input_rx.try_recv().ok()).any(|(_, request)| matches!(
            request,
            input::Request::Warp(_) | input::Request::FocusPointer(_)
        )),
        "expired hover intent must allow native cursor following"
    );
}

#[test]
fn focus_warp_request_rejects_queued_hover_before_hit_testing() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
        vec![Some(space)],
    ));
    let source = WindowId::new(1, 1);
    let target = WindowId::new(2, 1);
    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(source));
    apps.simulate_until_quiet(&mut reactor);
    let (input_tx, _input_rx) = actor::channel();
    reactor.communication_manager.input_tx = Some(input_tx);
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.communication_manager.raise_manager_tx = raise_tx;
    let publisher = MouseFocusPublisher::default();
    let (sender, mut receiver) = actor::channel();
    publisher.publish(&sender, 1).unwrap();
    reactor.warp_mouse(CGPoint::new(500., 500.));
    window_server::set_window_under_cursor_override(Some(Some(
        reactor.test_window_server_id(target),
    )));
    let reactor = Rc::new(RefCell::new(reactor));
    Reactor::handle_thread_event(&reactor, receiver.try_recv().unwrap().1);
    assert!(
        raise_rx.try_recv().is_err(),
        "pre-request hover must not raise another window"
    );
    publisher
        .publish(&sender, crate::sys::event::hid_event_timestamp_now())
        .unwrap();
    Reactor::handle_thread_event(&reactor, receiver.try_recv().unwrap().1);
    assert!(matches!(
        raise_rx.try_recv().unwrap().1,
        raise_manager::Event::MouseRaiseRequest(..)
    ));
    window_server::set_window_under_cursor_override(None);
}

#[test]
fn screen_zoom_hover_uses_current_logical_cursor_at_window_boundaries() {
    for (hid_x, current_x, expected_index) in [
        (400., 600., 2),
        (600., 400., 1),
        (400., 400., 1),
        (600., 600., 2),
    ] {
        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        reactor.handle_event(space_state_event(
            vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
            vec![Some(space)],
        ));
        apps.make_app_and_settle(&mut reactor, 2, make_windows(2));
        let source = WindowId::new(1, 1);
        make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(source));
        reactor.send_layout_event(LayoutEvent::WindowFocused(space, source));
        apps.simulate_until_quiet(&mut reactor);
        let first = WindowId::new(2, 1);
        let second = WindowId::new(2, 2);
        window_server::set_window_at_point_regions(Some(vec![
            (
                CGRect::new(CGPoint::ZERO, CGSize::new(500., 1000.)),
                reactor.test_window_server_id(first),
            ),
            (
                CGRect::new(CGPoint::new(500., 0.), CGSize::new(500., 1000.)),
                reactor.test_window_server_id(second),
            ),
        ]));
        window_server::set_cursor_location_override(Some(CGPoint::new(current_x, 500.)));
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        let reactor = Rc::new(RefCell::new(reactor));
        let publisher = MouseFocusPublisher::default();
        let (sender, mut receiver) = actor::channel();
        publisher.publish(&sender, 1).unwrap();
        publisher.publish(&sender, 2).unwrap();
        let event = receiver.try_recv().unwrap().1;
        assert!(
            receiver.try_recv().is_err(),
            "pointer motions should coalesce into one wake"
        );
        Reactor::handle_thread_event(&reactor, event);
        let (_, raise_manager::Event::MouseRaiseRequest(request, _)) = raise_rx.try_recv().unwrap()
        else {
            panic!("expected pointer focus request");
        };
        assert_eq!(
            request.focus_window.map(|(window, _)| window),
            Some(WindowId::new(2, expected_index)),
            "hid_x={hid_x}, current_x={current_x}"
        );
        assert!(raise_rx.try_recv().is_err());
        Reactor::handle_thread_event(&reactor, Event::MouseFocusPending(publisher));
        assert!(
            raise_rx.try_recv().is_err(),
            "drained wake must not repeat pointer focus"
        );
        window_server::set_cursor_location_override(None);
        window_server::set_window_at_point_regions(None);
    }
}

#[test]
fn menu_bar_window_list_tracks_scrolling_order_titles_focus_and_workspace() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    reactor.handle_event(Event::WindowServerFocusChanged(WindowId::new(1, 1), space));
    let native_ids = (1..=3)
        .map(|idx| reactor.test_window_server_id(WindowId::new(1, idx)))
        .collect::<Vec<_>>();
    for id in &native_ids {
        crate::sys::window_server::set_window_ordered_in_override(*id, Some(true));
    }
    reactor.config.settings.ui.menu_bar.enabled = true;
    reactor.config.settings.ui.menu_bar.show_window_list = true;
    reactor.config.settings.ui.menu_bar.display_style =
        crate::common::config::WorkspaceDisplayStyle::Label;

    apps.simulate_until_quiet(&mut reactor);
    let (tx, mut rx) = crate::actor::channel();
    reactor.menu_manager.menu_tx = Some(tx);
    reactor.maybe_send_menu_update();
    let latest = |rx: &mut crate::actor::Receiver<menu_bar::Event>, stage: &str| {
        let mut latest = None;
        while let Ok((_, event)) = rx.try_recv() {
            if let menu_bar::Event::Update(update) = event {
                latest = Some(update);
            }
        }
        latest.unwrap_or_else(|| panic!("menu update must be published after {stage}"))
    };
    let update = latest(&mut rx, "initial projection");
    let windows = &update
        .context_workspaces()
        .iter()
        .find(|workspace| workspace.is_active)
        .unwrap()
        .window_list;
    let expected = reactor
        .query_windows(None)
        .into_iter()
        .map(|window| window.id)
        .collect::<Vec<_>>();
    assert_eq!(
        windows.iter().map(|window| window.id).collect::<Vec<_>>(),
        expected
    );
    assert_eq!(windows.len(), 3);
    let runtime = reactor.query_windows(None);
    for window in windows {
        let expected_position = runtime
            .iter()
            .find(|entry| entry.id == window.id)
            .unwrap()
            .layout_position
            .unwrap();
        assert_eq!(
            window.layout_position,
            Some(menu_bar::MenuLayoutPosition {
                column_id: window.layout_position.unwrap().column_id,
                column: expected_position.column,
                row: expected_position.row,
            })
        );
    }

    let target = windows[0].id;
    let focus_target = windows.iter().find(|window| !window.focused).unwrap().id;
    reactor.handle_event(Event::WindowTitleChanged(
        target,
        "renamed without moving".into(),
    ));
    let update = latest(&mut rx, "title change");
    assert_eq!(
        update.context_workspaces()[0].window_list[0].title,
        "renamed without moving"
    );
    reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
        window_id: focus_target.into(),
        window_server_id: None,
    })));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::WindowServerFocusChanged(focus_target, space));
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        focus_target.pid,
        Some(focus_target),
        Quiet::No,
    ));
    let update = latest(&mut rx, "focus change");
    assert_eq!(
        update.context_workspaces()[0]
            .window_list
            .iter()
            .filter(|window| window.focused)
            .map(|window| window.id)
            .collect::<Vec<_>>(),
        [focus_target]
    );
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    let update = latest(&mut rx, "workspace switch");
    assert!(
        update
            .context_workspaces()
            .iter()
            .find(|workspace| workspace.is_active)
            .unwrap()
            .window_list
            .is_empty()
    );
    let parked = update
        .context_workspaces()
        .iter()
        .find(|workspace| !workspace.window_list.is_empty())
        .unwrap();
    assert!(!parked.is_active);
    assert_eq!(
        parked.window_list.iter().map(|window| window.id).collect::<Vec<_>>(),
        expected
    );
    reactor.config.settings.ui.menu_bar.mode = crate::common::config::MenuBarDisplayMode::Active;
    reactor.maybe_send_menu_update();
    let update = latest(&mut rx, "active-only mode");
    assert!(
        update
            .context_workspaces()
            .iter()
            .all(|workspace| workspace.window_list.is_empty())
    );
    reactor.config.settings.ui.menu_bar.show_window_list = false;
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    let update = latest(&mut rx, "disable");
    assert!(
        update
            .context_workspaces()
            .iter()
            .all(|workspace| workspace.window_list.is_empty())
    );
    for id in native_ids {
        crate::sys::window_server::set_window_ordered_in_override(id, None);
    }
}

#[test]
fn menu_bar_native_visibility_omits_hidden_windows_without_retiring_layout_membership() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    let ids = (1..=3)
        .map(|idx| reactor.test_window_server_id(WindowId::new(1, idx)))
        .collect::<Vec<_>>();
    for id in &ids {
        crate::sys::window_server::set_window_ordered_in_override(*id, Some(true));
    }
    let hidden = WindowId::new(1, 2);
    let owner = reactor.state.windows.workspace_for_window(hidden);
    reactor.config.settings.ui.menu_bar.enabled = true;
    reactor.config.settings.ui.menu_bar.show_window_list = true;

    let (tx, mut rx) = crate::actor::channel();
    reactor.menu_manager.menu_tx = Some(tx);
    let latest = |rx: &mut crate::actor::Receiver<menu_bar::Event>| {
        let mut update = None;
        while let Ok((_, event)) = rx.try_recv() {
            if let menu_bar::Event::Update(value) = event {
                update = Some(value);
            }
        }
        update.expect("native visibility must refresh the menu")
    };
    reactor.maybe_send_menu_update();
    let initial = latest(&mut rx);
    assert_eq!(initial.context_workspaces()[0].window_list.len(), 3);
    let canonical_columns = initial.context_workspaces()[0].columns.clone();
    assert!(canonical_columns.iter().any(|column| column.members.contains(&hidden)));
    assert_eq!(initial.context_workspaces()[0].key, owner.unwrap());
    reactor.handle_event(Event::WindowServerHidden(ids[1]));
    let update = latest(&mut rx);
    assert_eq!(
        update.context_workspaces()[0].columns,
        canonical_columns,
        "drag witnesses retain rows hidden from visible menu icons"
    );
    let shown = &update.context_workspaces()[0].window_list;
    assert_eq!(shown.len(), 2);
    assert!(shown.iter().all(|window| window.id != hidden));
    assert!(shown.iter().any(|window| window.id == WindowId::new(1, 1)));
    assert_eq!(reactor.state.windows.workspace_for_window(hidden), owner);
    assert!(reactor.state.windows.contains_window(hidden));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    let update = latest(&mut rx);
    let inactive = update
        .context_workspaces()
        .iter()
        .find(|workspace| workspace.index == 0)
        .unwrap();
    assert!(!inactive.is_active);
    assert_eq!(inactive.window_list.len(), 2);
    assert!(inactive.window_list.iter().all(|window| window.id != hidden));
    reactor.handle_event(Event::WindowServerUnhidden(ids[1]));
    assert_eq!(latest(&mut rx).context_workspaces()[0].window_list.len(), 3);
    for id in ids {
        crate::sys::window_server::set_window_ordered_in_override(id, None);
    }
}

#[test]
fn menu_bar_restores_a_parked_window_from_positive_inventory() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    apps.simulate_until_quiet(&mut reactor);
    let window = WindowId::new(1, 1);
    let wsid = reactor.test_window_server_id(window);
    let owner = reactor.state.windows.workspace_for_window(window).unwrap();
    reactor.config.settings.ui.menu_bar.enabled = true;
    reactor.config.settings.ui.menu_bar.show_window_list = true;
    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.handle_event(Event::WindowServerHidden(wsid));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));

    let (tx, mut rx) = crate::actor::channel();
    reactor.menu_manager.menu_tx = Some(tx);
    reactor.maybe_send_menu_update();
    while rx.try_recv().is_ok() {}
    let info = reactor.state.windows.window(window).unwrap().info.clone();
    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(true));
    reactor.discover_test_windows(window.pid, vec![(window, info)], vec![window]);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);
    let parked = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|(_, event)| match event {
            menu_bar::Event::Update(update) => Some(update),
            _ => None,
        })
        .last()
        .expect("the menu must show the parked workspace");
    let preview = parked
        .context_workspaces()
        .iter()
        .find(|workspace| workspace.key == owner)
        .unwrap();
    assert!(!preview.is_active);
    assert_eq!(
        preview.window_list.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        [window]
    );

    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    let (_, menu_bar::Event::Update(reopened)) =
        rx.try_recv().expect("workspace switch must update menu")
    else {
        panic!("expected a workspace menu update")
    };
    let active = reopened
        .context_workspaces()
        .iter()
        .find(|workspace| workspace.is_active)
        .unwrap();
    assert_eq!(active.key, owner);
    assert_eq!(
        active.window_list.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        [window]
    );
}

#[test]
fn inventory_ax_invalidation_updates_menu_and_retires_closed_scrolling_window() {
    for native_hide_first in [false, true] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));

        apps.simulate_until_quiet(&mut reactor);
        let hidden = WindowId::new(1, 2);
        let survivors = [WindowId::new(1, 1), WindowId::new(1, 3)];
        let wsid = reactor.test_window_server_id(hidden);
        let owner = reactor.state.windows.workspace_for_window(hidden);
        let original = test_layout(&mut reactor, space, screen);
        let info = reactor.state.windows.window(hidden).unwrap().info.clone();
        let ids: Vec<_> = (1..=3)
            .map(|idx| reactor.test_window_server_id(WindowId::new(1, idx)))
            .collect();
        for id in &ids {
            crate::sys::window_server::set_window_ordered_in_override(*id, Some(true));
        }
        crate::sys::window_server::set_window_suitability_override(wsid, Some(true));
        reactor.config.settings.ui.menu_bar.enabled = true;
        reactor.config.settings.ui.menu_bar.show_window_list = true;
        let (tx, mut rx) = crate::actor::channel();
        reactor.menu_manager.menu_tx = Some(tx);
        reactor.maybe_send_menu_update();
        while rx.try_recv().is_ok() {}
        crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
        if native_hide_first {
            reactor.handle_event(Event::WindowServerHidden(wsid));
        }
        reactor.handle_event(Event::WindowInvalidated(
            hidden,
            super::WindowInvalidationSource::AxDestroyedNotification,
        ));
        let layout = test_layout(&mut reactor, space, screen);
        assert_eq!(layout.len(), 2, "invalid AX window must leave no blank tile");
        assert!(layout.iter().all(|(wid, _)| *wid != hidden));
        assert_eq!(reactor.state.windows.workspace_for_window(hidden), owner);
        assert!(reactor.state.windows.contains_window(hidden));
        crate::sys::window_server::set_window_ordered_in_override(wsid, Some(true));
        reactor.discover_test_windows(1, vec![(hidden, info.clone())], vec![
            hidden,
            survivors[0],
            survivors[1],
        ]);
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(test_layout(&mut reactor, space, screen), original);
        crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
        reactor.handle_event(Event::WindowInvalidated(
            hidden,
            super::WindowInvalidationSource::AxDestroyedNotification,
        ));
        apps.windows.remove(&hidden);
        apps.requests();
        reactor.discover_test_windows(1, vec![], survivors.to_vec());
        assert!(!reactor.state.windows.contains_window(hidden));
        assert_eq!(reactor.state.windows.workspace_for_window(hidden), None);
        let layout = test_layout(&mut reactor, space, screen);
        assert_eq!(layout.len(), 2, "closed window must leave no blank tile");
        assert!(layout.iter().all(|(wid, _)| *wid != hidden));
        let requests = apps.requests();
        assert!(
            !requests.iter().any(|request| matches!(request,
                Request::SetWindowFrames(frames, ..) if frames.iter().any(|(wid, _)| *wid == hidden)
            )),
            "closed window must receive no frame writes"
        );
        for event in apps.simulate_events_for_requests(requests) {
            reactor.handle_event(event);
        }
        apps.simulate_until_quiet(&mut reactor);
        let mut update = None;
        while let Ok((_, event)) = rx.try_recv() {
            if let menu_bar::Event::Update(value) = event {
                update = Some(value);
            }
        }
        let update = update.expect("inventory retirement must refresh the menu");
        assert_eq!(update.context_workspaces()[0].window_list.len(), 2);
        assert!(
            update.context_workspaces()[0]
                .window_list
                .iter()
                .all(|window| window.id != hidden)
        );
        let arrangements = reactor.layout_update_count;
        reactor.discover_test_windows(1, vec![], survivors.to_vec());
        assert_eq!(
            reactor.layout_update_count, arrangements,
            "duplicate inventory must not arrange again"
        );
        for id in ids {
            crate::sys::window_server::set_window_ordered_in_override(id, None);
        }
        crate::sys::window_server::set_window_suitability_override(wsid, None);
    }
}

#[test]
fn inventory_native_ordering_out_preserves_scrolling_slot_and_refocus() {
    for native_hide_notification in [false, true] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));

        apps.simulate_until_quiet(&mut reactor);
        let hidden = WindowId::new(1, 2);
        let survivors = [WindowId::new(1, 1), WindowId::new(1, 3)];
        let wsid = reactor.test_window_server_id(hidden);
        let owner = reactor.state.windows.workspace_for_window(hidden);
        let original = test_layout(&mut reactor, space, screen);
        let ids: Vec<_> = (1..=3)
            .map(|idx| reactor.test_window_server_id(WindowId::new(1, idx)))
            .collect();
        for id in &ids {
            crate::sys::window_server::set_window_ordered_in_override(*id, Some(true));
        }
        crate::sys::window_server::set_window_suitability_override(wsid, Some(true));
        crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
        if native_hide_notification {
            reactor.handle_event(Event::WindowServerHidden(wsid));
        }
        apps.requests();
        for _ in 0..2 {
            reactor.discover_test_windows(1, vec![], survivors.to_vec());
            assert_eq!(
                test_layout(&mut reactor, space, screen),
                original,
                "native ordering and AX inventory omission must retain a live window's slot"
            );
            assert!(!reactor.state.windows.is_window_visible(wsid));
            assert_eq!(reactor.state.windows.workspace_for_window(hidden), owner);
            assert!(reactor.state.windows.contains_window(hidden));
        }
        crate::sys::window_server::set_window_ordered_in_override(wsid, Some(true));
        if native_hide_notification {
            reactor.handle_event(Event::WindowServerUnhidden(wsid));
            reactor.handle_event(Event::WindowServerHidden(wsid));
            reactor.discover_test_windows(1, vec![], vec![survivors[0], hidden, survivors[1]]);
            assert!(
                !reactor.state.windows.is_window_visible(wsid),
                "an older inventory cannot undo a newer hide"
            );
        }
        reactor.discover_test_windows(1, vec![], vec![survivors[0], hidden, survivors[1]]);
        assert!(reactor.state.windows.is_window_visible(wsid));
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.communication_manager.raise_manager_tx = raise_tx;
        reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
            window_id: hidden.into(),
            window_server_id: Some(wsid.as_u32()),
        })));
        assert!(
            std::iter::from_fn(|| raise_rx.try_recv().ok()).any(|(_, event)| matches!(
                event,
                raise_manager::Event::RaiseRequest(RaiseRequest { focus_window: Some((wid, _)), .. })
                    if wid == hidden
            )),
            "a restored native window must accept an explicit focus request"
        );
        reactor.handle_event(Event::ApplicationGloballyActivated(hidden.pid));
        reactor.handle_event(Event::WindowServerFocusChanged(hidden, space));
        reactor.handle_event(Event::ApplicationMainWindowChanged(
            hidden.pid,
            Some(hidden),
            Quiet::No,
        ));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(hidden)
        );
        assert!(reactor.query_window_info(hidden).unwrap().is_focused);
        assert_eq!(reactor.state.windows.workspace_for_window(hidden), owner);
        assert_eq!(
            test_layout(&mut reactor, space, screen)
                .iter()
                .map(|(wid, _)| *wid)
                .collect::<Vec<_>>(),
            original.iter().map(|(wid, _)| *wid).collect::<Vec<_>>(),
            "restoring and focusing a live window must preserve column order"
        );
        for id in ids {
            crate::sys::window_server::set_window_ordered_in_override(id, None);
        }
        crate::sys::window_server::set_window_suitability_override(wsid, None);
    }
}

#[test]
fn managed_nonmodal_dialog_requires_positive_modal_evidence_and_explicit_rule() {
    let mut info = make_windows(1).remove(0);
    info.is_standard = false;
    info.ax_role = Some("AXWindow".into());
    info.ax_subrole = Some("AXDialog".into());
    for modal in [None, Some(true), Some(false)] {
        for manage in [None, Some(false), Some(true)] {
            let mut window = WindowState::from(info.clone());
            window.info.is_modal = modal;
            window.manage_override = manage;
            assert_eq!(
                window.is_admitted(),
                modal == Some(false) && manage == Some(true)
            );
        }
    }
    for (role, subrole, root, resizable, native, minimized) in [
        ("AXWindow", "AXDialog", false, true, false, false),
        ("AXWindow", "AXDialog", true, false, false, false),
        ("AXWindow", "AXDialog", true, true, true, false),
        ("AXWindow", "AXDialog", true, true, false, true),
        ("AXWindow", "AXSheet", true, true, false, false),
        ("AXWindow", "AXSystemDialog", true, true, false, false),
        ("AXSheet", "AXDialog", true, true, false, false),
    ] {
        let mut window = WindowState::from(info.clone());
        window.info.ax_role = Some(role.into());
        window.info.ax_subrole = Some(subrole.into());
        window.info.is_modal = Some(false);
        window.info.is_root = root;
        window.info.is_resizable = resizable;
        window.info.is_minimized = minimized;
        window.native_transient = native;
        window.manage_override = Some(true);
        assert!(
            !window.is_admitted(),
            "{role} {subrole} root={root} resizable={resizable} native={native} minimized={minimized}"
        );
    }
    let mut legacy = serde_json::to_value(&info).unwrap();
    legacy.as_object_mut().unwrap().remove("is_modal");
    let restored: WindowInfo = serde_json::from_value(legacy).unwrap();
    assert_eq!(restored.is_modal, None);
    assert!(!WindowState::from(restored).is_admitted_with_override(Some(true)));
}

#[test]
fn managed_nonmodal_dialog_rule_tiles_preferences_and_preserves_raw_guard() {
    let cfg = crate::common::config::VirtualWorkspaceSettings {
        app_rules: vec![crate::common::config::AppWorkspaceRule {
            app_id: Some("net.ankiweb.anki".into()),
            title_regex: Some("^Preferences$".into()),
            ax_role: Some("AXWindow".into()),
            ax_subrole: Some("AXDialog".into()),
            manage: Some(true),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut reactor = test_reactor_with_workspace_settings(&cfg);
    let mut apps = Apps::new();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let wid = WindowId::new(2, 2);
    let id = WindowServerId::new(20002);
    let mut windows = make_windows(2);
    for window in &mut windows {
        window.bundle_id = Some("net.ankiweb.anki".into());
    }
    windows[1].title = "Preferences".into();
    windows[1].is_standard = false;
    windows[1].is_modal = Some(false);
    windows[1].ax_role = Some("AXWindow".into());
    windows[1].ax_subrole = Some("AXDialog".into());
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    let mut launched = apps.make_app(wid.pid, windows);
    for event in &mut launched {
        if let Event::ApplicationLaunched { info, .. } = event {
            info.bundle_id = Some("net.ankiweb.anki".into());
        }
    }
    reactor.handle_events(launched);
    apps.simulate_until_quiet(&mut reactor);

    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::ApplicationGloballyActivated(wid.pid));
    assert_eq!(
        reactor.state.windows.window(wid).unwrap().manage_override,
        Some(true)
    );
    assert!(reactor.query_window_info(wid).is_some_and(|window| !window.is_floating));
    assert!(has_window_in_layout(&mut reactor, space, screen, wid));
    assert!(reactor.transient_focus.windows.contains_key(&id));
    assert!(!reactor.transient_blocks_mouse_focus());
    reactor.state.windows.window_mut(wid).unwrap().info.is_modal = Some(true);
    assert!(reactor.query_window_info(wid).is_none());
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.state.windows.window_mut(wid).unwrap().info.is_modal = Some(false);
    reactor.state.windows.window_mut(wid).unwrap().manage_override = None;
    assert!(reactor.query_window_info(wid).is_none());
    assert!(reactor.transient_blocks_mouse_focus());
}

#[test]
fn tiled_drag_drop_seam_noop_and_vertical_split_previews() {
    use crate::actor::drag::{DragMotion, MouseButton, PreviewAnchor, PreviewKind};
    use crate::common::config::{LayoutMode, LayoutSettings, VirtualWorkspaceSettings};

    let mut layout_settings = LayoutSettings {
        mode: LayoutMode::Scrolling,
        ..Default::default()
    };
    layout_settings.scrolling.column_width_ratio = 0.3;
    layout_settings.scrolling.preserve_window_sizes = false;
    layout_settings.gaps.inner.horizontal = 10.0;
    layout_settings.gaps.inner.vertical = 10.0;

    let setup = || {
        let mut reactor = Reactor::new_for_test(LayoutEngine::new(
            &VirtualWorkspaceSettings::default(),
            &layout_settings,
            None,
        ));
        reactor.config.settings.layout = layout_settings.clone();
        reactor.layout_manager.layout_engine.set_layout_settings(&layout_settings);
        let mut apps = Apps::new();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1200.0, 800.0));
        let space = SpaceId::new(1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
        let mut cols: Vec<(WindowId, CGRect)> = [1, 2, 3]
            .into_iter()
            .map(|idx| {
                let wid = WindowId::new(1, idx);
                (wid, reactor.state.windows.window(wid).unwrap().frame_monotonic)
            })
            .collect();
        cols.sort_by(|lhs, rhs| lhs.1.min().x.total_cmp(&rhs.1.min().x));
        let [(a, a_frame), (b, b_frame), (c, c_frame)] = [cols[0], cols[1], cols[2]];
        assert!(
            a_frame.max().x < b_frame.min().x && b_frame.max().x < c_frame.min().x,
            "expected three separated columns, got {a_frame:?}, {b_frame:?}, {c_frame:?}"
        );
        (
            apps,
            reactor,
            screen,
            space,
            (a, b, c),
            (a_frame, b_frame, c_frame),
        )
    };

    let start_drag = |reactor: &mut Reactor, space: SpaceId, wid: WindowId, anchor: CGPoint| {
        let wsid = reactor.test_window_server_id(wid);
        reactor.mark_test_window_visible_in_space(wsid, space);
        window_server::set_window_spaces_override(wsid, Some(vec![space.get()]));
        window_server::set_window_under_cursor_override(Some(Some(wsid)));
        reactor.handle_event(Event::ModifierMouseDown {
            button: MouseButton::Left,
            point: anchor,
            window: Some(wsid),
            action: crate::common::config::MouseAction::Move,
        });
        wsid
    };

    let finish_drag = |reactor: &mut Reactor, wsid: WindowServerId| {
        reactor.handle_event(Event::MouseUp(MouseButton::Left));
        window_server::set_window_under_cursor_override(None);
        window_server::set_window_spaces_override(wsid, None);
    };

    {
        let (_, mut reactor, screen, space, (a, b, c), (a_frame, b_frame, _)) = setup();
        let wsid = start_drag(&mut reactor, space, a, a_frame.mid());
        reactor.handle_event(Event::DragMotion(DragMotion {
            point: CGPoint::new(b_frame.min().x + 20.0, b_frame.min().y + 10.0),
        }));
        assert!(reactor.drag_manager.actor.preview_target().is_none());
        assert!(reactor.drag_manager.actor.target().is_none());
        finish_drag(&mut reactor, wsid);
        let frames = test_layout(&mut reactor, space, screen);
        let mut ordered: Vec<(WindowId, f64)> =
            frames.into_iter().map(|(w, f)| (w, f.min().x)).collect();
        ordered.sort_by(|lhs, rhs| lhs.1.total_cmp(&rhs.1));
        assert_eq!(ordered.into_iter().map(|(w, _)| w).collect::<Vec<_>>(), vec![
            a, b, c
        ]);
    }

    {
        let (_, mut reactor, screen, space, (a, b, c), (a_frame, b_frame, c_frame)) = setup();
        let wsid = start_drag(&mut reactor, space, a, a_frame.mid());
        reactor.handle_event(Event::DragMotion(DragMotion {
            point: CGPoint::new(b_frame.max().x - 10.0, b_frame.min().y + 12.0),
        }));
        let b_east_preview = reactor.drag_manager.actor.preview_target().unwrap();
        assert_eq!(b_east_preview.kind, PreviewKind::Seam);
        assert_eq!(b_east_preview.anchor, PreviewAnchor::Front);

        reactor.handle_event(Event::DragMotion(DragMotion {
            point: CGPoint::new(c_frame.min().x + 10.0, c_frame.min().y + 12.0),
        }));
        let c_west_preview = reactor.drag_manager.actor.preview_target().unwrap();
        assert_eq!(c_west_preview.kind, PreviewKind::Seam);
        assert_eq!(c_west_preview.anchor, PreviewAnchor::Front);
        assert_eq!(c_west_preview.preview_area, b_east_preview.preview_area);
        let gap_mid_x = (b_frame.max().x + c_frame.min().x) / 2.0;
        assert!((c_west_preview.preview_area.mid().x - gap_mid_x).abs() < 1e-6);

        // WindowServer can still hit the old neighbor before the new frames are applied.
        window_server::set_window_under_cursor_override(Some(Some(
            reactor.test_window_server_id(c),
        )));
        finish_drag(&mut reactor, wsid);
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(a)
        );
        let frames = test_layout(&mut reactor, space, screen);
        let mut ordered: Vec<(WindowId, f64)> =
            frames.into_iter().map(|(w, f)| (w, f.min().x)).collect();
        ordered.sort_by(|lhs, rhs| lhs.1.total_cmp(&rhs.1));
        assert_eq!(ordered.into_iter().map(|(w, _)| w).collect::<Vec<_>>(), vec![
            b, a, c
        ]);
    }

    {
        let (mut apps, mut reactor, screen, space, (a, b, _), (a_frame, b_frame, _)) = setup();
        let wsid = start_drag(&mut reactor, space, a, a_frame.mid());
        reactor.handle_event(Event::DragMotion(DragMotion {
            point: CGPoint::new(b_frame.mid().x, b_frame.min().y + 12.0),
        }));
        let north_preview = reactor.drag_manager.actor.preview_target().unwrap();
        assert_eq!(north_preview.kind, PreviewKind::Seam);
        assert_eq!(north_preview.anchor, PreviewAnchor::Front);
        assert_eq!(north_preview.preview_area.size.height, 6.0);
        assert_eq!(north_preview.preview_area.mid().x, b_frame.mid().x);
        assert!((north_preview.preview_area.mid().y - b_frame.min().y).abs() <= 5.0);

        finish_drag(&mut reactor, wsid);
        apps.simulate_until_quiet(&mut reactor);
        let a_after = laid_out_frame(&mut reactor, space, screen, a).unwrap();
        let b_after = laid_out_frame(&mut reactor, space, screen, b).unwrap();
        assert!((a_after.min().x - b_after.min().x).abs() < 1e-6);
        assert!(a_after.max().y < b_after.min().y);

        let wsid = start_drag(&mut reactor, space, a, a_after.mid());
        reactor.handle_event(Event::DragMotion(DragMotion {
            point: CGPoint::new(a_after.min().x + 12.0, a_after.mid().y),
        }));
        let left_preview = reactor
            .drag_manager
            .actor
            .preview_target()
            .expect("the dragged row's left edge should offer a new column");
        assert_eq!(left_preview.kind, PreviewKind::Seam);
        finish_drag(&mut reactor, wsid);
        let a_after = laid_out_frame(&mut reactor, space, screen, a).unwrap();
        let b_after = laid_out_frame(&mut reactor, space, screen, b).unwrap();
        assert!(a_after.max().x < b_after.min().x);
        assert_eq!(a_after.origin.y, b_after.origin.y);
        assert_eq!(a_after.size.height, b_after.size.height);
    }
}

mod explicit_display_moves;
