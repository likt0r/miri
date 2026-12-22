use niri_ipc::Action;

use crate::ipc::MiriOverride;
use crate::niri_ipc_utils::{get_focused_window_id, send_action};
use crate::service_state::{Mode, PendingMoveFocus, ServiceState};
use niri_ipc::socket::Socket;

fn passthrough_action(action: Action, action_socket: &mut Socket) {
    send_action(action_socket, action);
}

pub fn scroll_passthrough(override_action: MiriOverride, action_socket: &mut Socket) {
    match override_action {
        MiriOverride::MoveColumnLeft => {
            passthrough_action(Action::MoveColumnLeft {}, action_socket);
        }
        MiriOverride::MoveColumnRight => {
            passthrough_action(Action::MoveColumnRight {}, action_socket);
        }
        MiriOverride::MoveColumnToFirst => {
            passthrough_action(Action::MoveColumnToFirst {}, action_socket);
        }
        MiriOverride::MoveColumnToLast => {
            passthrough_action(Action::MoveColumnToLast {}, action_socket);
        }
        MiriOverride::MoveColumnToMonitorUp => {
            passthrough_action(Action::MoveColumnToMonitorUp {}, action_socket);
        }
        MiriOverride::MoveColumnToMonitorDown => {
            passthrough_action(Action::MoveColumnToMonitorDown {}, action_socket);
        }
        MiriOverride::MoveColumnToMonitorLeft => {
            passthrough_action(Action::MoveColumnToMonitorLeft {}, action_socket);
        }
        MiriOverride::MoveColumnToMonitorRight => {
            passthrough_action(Action::MoveColumnToMonitorRight {}, action_socket);
        }
        MiriOverride::MoveColumnToWorkspaceUp => {
            passthrough_action(Action::MoveColumnToWorkspaceUp { focus: true }, action_socket);
        }
        MiriOverride::MoveColumnToWorkspaceDown => {
            passthrough_action(Action::MoveColumnToWorkspaceDown { focus: true }, action_socket);
        }
        MiriOverride::MoveColumnToWorkspace { reference } => {
            passthrough_action(Action::MoveColumnToWorkspace { reference, focus: true }, action_socket);
        }
    }
}

fn master_override(override_action: MiriOverride, action_socket: &mut Socket) {
    match override_action {
        MiriOverride::MoveColumnLeft => {
            passthrough_action(Action::SwapWindowLeft {}, action_socket);
        }
        MiriOverride::MoveColumnRight => {
            passthrough_action(Action::SwapWindowRight {}, action_socket);
        }
        MiriOverride::MoveColumnToFirst => {
            passthrough_action(Action::SwapWindowLeft {}, action_socket);
        }
        MiriOverride::MoveColumnToLast => {
            passthrough_action(Action::SwapWindowRight {}, action_socket);
        }
        MiriOverride::MoveColumnToMonitorUp => {
            passthrough_action(Action::MoveWindowToMonitorUp {}, action_socket);
        }
        MiriOverride::MoveColumnToMonitorDown => {
            passthrough_action(Action::MoveWindowToMonitorDown {}, action_socket);
        }
        MiriOverride::MoveColumnToMonitorLeft => {
            passthrough_action(Action::MoveWindowToMonitorLeft {}, action_socket);
        }
        MiriOverride::MoveColumnToMonitorRight => {
            passthrough_action(Action::MoveWindowToMonitorRight {}, action_socket);
        }
        MiriOverride::MoveColumnToWorkspaceUp => {
            passthrough_action(Action::MoveWindowToWorkspaceUp { focus: true }, action_socket);
        }
        MiriOverride::MoveColumnToWorkspaceDown => {
            passthrough_action(Action::MoveWindowToWorkspaceDown { focus: true }, action_socket);
        }
        MiriOverride::MoveColumnToWorkspace { reference } => {
            if let Some(window_id) = get_focused_window_id(action_socket) {
                passthrough_action(
                    Action::MoveWindowToWorkspace {
                        window_id: Some(window_id),
                        reference,
                        focus: true,
                    },
                    action_socket,
                );
            }
        }
    }
}

/// Move the focused window to another workspace without following focus, and remember to focus
/// it once the target's layout has been arranged: with `focus: true` niri scrolls the view to the
/// moved window mid-transition, and that stale scroll offset is what the grid then had to scroll
/// back. Moving unfocused, arranging, and only then focusing means the window is already visible
/// where it belongs, so focusing it never scrolls. See [`PendingMoveFocus`].
fn unfocused_workspace_move(action: Action, action_socket: &mut Socket, service_state: &mut ServiceState) {
    if let (Some(window), Some(from_workspace)) = (
        get_focused_window_id(action_socket),
        service_state
            .current_layout
            .get_focused_workspace()
            .map(|workspace| workspace.id),
    ) {
        service_state.pending_move_focus = Some(PendingMoveFocus { window, from_workspace });
    }
    send_action(action_socket, action);
}

fn grid_override(override_action: MiriOverride, action_socket: &mut Socket, service_state: &mut ServiceState) {
    match override_action {
        MiriOverride::MoveColumnToWorkspaceUp => {
            unfocused_workspace_move(
                Action::MoveWindowToWorkspaceUp { focus: false },
                action_socket,
                service_state,
            );
        }
        MiriOverride::MoveColumnToWorkspaceDown => {
            unfocused_workspace_move(
                Action::MoveWindowToWorkspaceDown { focus: false },
                action_socket,
                service_state,
            );
        }
        MiriOverride::MoveColumnToWorkspace { reference } => {
            if let Some(window_id) = get_focused_window_id(action_socket) {
                unfocused_workspace_move(
                    Action::MoveWindowToWorkspace {
                        window_id: Some(window_id),
                        reference,
                        focus: false,
                    },
                    action_socket,
                    service_state,
                );
            }
        }
        // monitor moves and in-workspace reorders have no scroll race, master behavior applies
        other => master_override(other, action_socket),
    }
}

pub fn handle_override(override_action: MiriOverride, action_socket: &mut Socket, service_state: &mut ServiceState) {
    // without a focused workspace there is no mode to honor, so behave like plain niri
    let mode = match service_state.current_layout.get_focused_workspace() {
        Some(workspace) => workspace.mode,
        None => Mode::Scroll,
    };

    match mode {
        Mode::Scroll => scroll_passthrough(override_action, action_socket),
        // grid windows are moved one by one like master windows; the grid is rebuilt afterwards
        Mode::Master => master_override(override_action, action_socket),
        Mode::Grid => grid_override(override_action, action_socket, service_state),
    }
}
