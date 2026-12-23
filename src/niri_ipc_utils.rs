use niri_ipc::Action;
use niri_ipc::socket::Socket;
use niri_ipc::{Output, Request, Response, Window, Workspace, state::EventStreamState};

pub const SUPPORTED_NIRI_VERSION: &str = "26.04";

pub fn get_niri_version(action_socket: &mut Socket) -> Option<String> {
    let reply = action_socket.send(Request::Version).ok()?;
    let response = reply.ok()?;
    match response {
        Response::Version(version) => Some(version),
        _ => None,
    }
}

pub fn warn_if_version_mismatch(action_socket: &mut Socket) {
    let Some(running_version) = get_niri_version(action_socket) else {
        eprintln!("[Warning]: Could not determine niri version");
        return;
    };
    let running_version_base = match running_version.split_whitespace().next() {
        Some(base) => base,
        None => {
            eprintln!("[Warning]: Could not parse niri version string");
            return;
        }
    };
    if running_version_base != SUPPORTED_NIRI_VERSION {
        eprintln!(
            "[Warning]: niri version mismatch! Expected {}, but running {}",
            SUPPORTED_NIRI_VERSION, running_version
        );
    }
}

pub fn get_focused_window(event_state: &EventStreamState) -> Option<&Window> {
    event_state.windows.windows.values().find(|window| window.is_focused)
}

fn get_focused_workspace(event_state: &EventStreamState) -> Option<&Workspace> {
    event_state
        .workspaces
        .workspaces
        .values()
        .find(|workspace| workspace.is_focused)
}

pub fn get_windows_on_focused_workspace(event_state: &EventStreamState) -> Option<Vec<&Window>> {
    let Some(focused_workspace) = get_focused_workspace(event_state) else {
        eprintln!("Could not get focused workspace");
        return None;
    };
    let workspace_windows: Vec<&Window> = event_state
        .windows
        .windows
        .iter()
        .filter(|(_, window)| window.workspace_id == Some(focused_workspace.id))
        .map(|(_, window)| window)
        .collect();

    Some(workspace_windows)
}

/// True while one of the workspace's tiled windows covers clearly more width than all the others.
///
/// niri does not report a fullscreen flag, but a fullscreened window tiles the whole output while
/// grid columns only share it, so a window much wider than the next-widest one is fullscreen.
pub fn has_fullscreen_window(socket: &mut Socket, workspace_id: u64) -> bool {
    let Ok(Ok(Response::Windows(windows))) = socket.send(Request::Windows) else {
        return false;
    };
    let mut widths: Vec<f64> = windows
        .iter()
        .filter(|window| window.workspace_id == Some(workspace_id) && !window.is_floating)
        .filter_map(|window| window.layout.pos_in_scrolling_layout.map(|_| window.layout.tile_size.0))
        .collect();
    widths.sort_by(|a, b| b.total_cmp(a));
    match widths.split_first() {
        // a lone window cannot have drifted into a wrong arrangement worth fixing
        None => false,
        Some((widest, rest)) => rest.first().is_none_or(|second| *widest > 1.5 * *second),
    }
}

pub fn get_focused_window_id(action_socket: &mut Socket) -> Option<u64> {
    let reply = action_socket.send(Request::FocusedWindow).ok()?;
    let response = reply.ok()?;
    match response {
        Response::FocusedWindow(Some(window)) => Some(window.id),
        _ => None,
    }
}

/// True while niri's focused window is gone (the workspace it was on has no windows left) or
/// still sits on the given workspace. Used to check that focus was not grabbed somewhere else
/// before following a moved window with a focus action.
pub fn focus_is_unset_or_on_workspace(socket: &mut Socket, workspace_id: u64) -> bool {
    let Ok(Ok(Response::Windows(windows))) = socket.send(Request::Windows) else {
        return false;
    };
    windows
        .iter()
        .find(|window| window.is_focused)
        .is_none_or(|focused| focused.workspace_id == Some(workspace_id))
}

pub fn get_output(socket: &mut Socket, name: &str) -> Option<Output> {
    let Ok(Ok(Response::Outputs(mut outputs))) = socket.send(Request::Outputs) else {
        return None;
    };
    outputs.remove(name).or_else(|| {
        outputs
            .into_iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, output)| output)
    })
}

pub fn send_action(socket: &mut Socket, action: Action) {
    if let Err(message) = socket.send(Request::Action(action)).expect("lost connection to niri") {
        panic!("Action failed to send: {}", message);
    }
}
