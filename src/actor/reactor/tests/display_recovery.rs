// Modified by kdnk for wm on 2026-12-03. Original attribution is preserved in LICENSE.
use super::{
    Apps, SpaceId, WindowServerId, WmEvent, actor, shared_left, shared_right, space_state_event,
    space_state_event_with, test_reactor, window_server,
};

#[test]
fn reconnect_discovers_an_unattached_app_on_the_external_display() {
    let mut reactor = test_reactor();
    let internal = SpaceId::new(1);
    let external = SpaceId::new(2);
    reactor.handle_event(space_state_event(vec![shared_left()], vec![Some(internal)]));
    let (sender, mut events) = actor::channel();
    reactor.communication_manager.wm_sender = Some(sender);
    let windows = [WindowServerId::new(4343), WindowServerId::new(4344)];
    let owner = window_server::get_windows(&windows)[0].pid;
    let snapshot = |display_set_changed, membership_complete| {
        space_state_event_with(
            vec![shared_left(), shared_right()],
            vec![Some(internal), Some(external)],
            |snapshot| {
                snapshot.display_set_changed = display_set_changed;
                snapshot.membership_complete = membership_complete;
                snapshot.active_window_spaces.extend(windows.map(|id| (id, external)));
            },
        )
    };
    let mut discovered = || {
        std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|(_, event)| match event {
                WmEvent::DiscoverWindowOwner(pid) => Some(pid),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    reactor.handle_event(snapshot(true, false));
    assert!(
        discovered().is_empty(),
        "partial snapshots can contain stale membership"
    );
    reactor.handle_event(snapshot(false, true));
    assert_eq!(discovered(), [owner], "discover the owner of both windows once");
    reactor.handle_event(snapshot(false, true));
    assert!(
        discovered().is_empty(),
        "restating membership must not repeat discovery"
    );

    let mut apps = Apps::new();
    reactor.handle_events(apps.make_app(owner, vec![]));
    reactor.handle_event(snapshot(true, true));
    assert!(
        discovered().is_empty(),
        "the attached app already receives an inventory request"
    );
}
