// Modified by kdnk for wm on 2026-12-04. Original attribution is preserved in LICENSE.
use test_log::test;

use super::*;

#[test]
fn moving_the_focused_window_keeps_an_unmanaged_dialog_out_of_the_destination_layout() {
    let (mut apps, mut reactor, _, external) = two_displays(Default::default());
    let dialog = WindowId::new(2, 1);
    let mut info = make_window(1);
    info.ax_role = Some("AXWindow".into());
    info.ax_subrole = Some("AXDialog".into());
    info.is_resizable = false;
    make_active_app(&mut apps, &mut reactor, 2, vec![info], Some(dialog));
    assert_eq!(reactor.main_window(), Some(dialog));
    assert!(!reactor.state.windows.is_admitted(dialog));
    assert_eq!(reactor.assigned_space_for_window_id(dialog), None);

    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWindowToDisplay {
            selector: DisplaySelector::Index(1),
            window_id: None,
        },
    )));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.assigned_space_for_window_id(dialog), None);
    assert!(!has_window_in_layout(
        &mut reactor,
        external,
        shared_right(),
        dialog
    ));
}
