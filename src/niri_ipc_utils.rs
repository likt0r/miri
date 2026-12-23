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

/// True while one of the workspace's tiled windows covers clearly more width than all the others
/// (or nearly the full output width when multiple tiled windows exist).
///
/// niri does not report a fullscreen flag, but a fullscreened window tiles the whole output while
/// grid columns only share it, so a window much wider than the next-widest one (or covering >= 92%
/// of the output while sharing the workspace with other tiled windows) is fullscreen.
pub fn windows_have_fullscreen(windows: &[Window], workspace_id: u64, output_width: Option<f64>) -> bool {
    let mut widths: Vec<f64> = windows
        .iter()
        .filter(|window| window.workspace_id == Some(workspace_id) && !window.is_floating)
        .filter_map(|window| window.layout.pos_in_scrolling_layout.map(|_| window.layout.tile_size.0))
        .collect();
    widths.sort_by(|a, b| b.total_cmp(a));
    match widths.split_first() {
        // a lone window cannot have drifted into a wrong arrangement worth fixing
        None => false,
        Some((widest, rest)) => {
            if rest.is_empty() {
                return true;
            }
            if let Some(out_w) = output_width
                && out_w > 0.0
                && *widest >= 0.92 * out_w
            {
                return true;
            }
            *widest > 1.5 * rest[0]
        }
    }
}

pub fn event_state_has_fullscreen_window(
    event_state: &EventStreamState,
    workspace_id: u64,
    output_width: Option<f64>,
) -> bool {
    let windows: Vec<Window> = event_state.windows.windows.values().cloned().collect();
    windows_have_fullscreen(&windows, workspace_id, output_width)
}

pub fn has_fullscreen_window(socket: &mut Socket, workspace_id: u64, output_width: Option<f64>) -> bool {
    let Ok(Ok(Response::Windows(windows))) = socket.send(Request::Windows) else {
        return false;
    };
    windows_have_fullscreen(&windows, workspace_id, output_width)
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

#[cfg(test)]
mod tests {
    use niri_ipc::WindowLayout;

    use super::*;

    fn tiled_window(id: u64, width: f64) -> Window {
        Window {
            id,
            title: None,
            app_id: None,
            pid: None,
            workspace_id: Some(1),
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            layout: WindowLayout {
                pos_in_scrolling_layout: Some((1, 1)),
                tile_size: (width, 700.0),
                window_size: (width as i32, 700),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: None,
        }
    }

    #[test]
    fn windows_have_fullscreen_detects_ratio_and_output_width() {
        let normal = vec![tiled_window(1, 1270.0), tiled_window(2, 1270.0)];
        assert!(!windows_have_fullscreen(&normal, 1, Some(2560.0)));

        // Fullscreen window alongside a 70% column: ratio 1.43 < 1.5, but output width catches it
        let fs_near_output = vec![tiled_window(1, 2560.0), tiled_window(2, 1800.0)];
        assert!(!windows_have_fullscreen(&fs_near_output, 1, None));
        assert!(windows_have_fullscreen(&fs_near_output, 1, Some(2560.0)));

        // Fallback ratio still works without output width
        let fs_ratio = vec![tiled_window(1, 2560.0), tiled_window(2, 1270.0)];
        assert!(windows_have_fullscreen(&fs_ratio, 1, None));
    }
}
