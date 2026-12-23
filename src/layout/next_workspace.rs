//! Moving a window away from a full grid, for `when_full = "next-workspace"`.
//!
//! The grid holds at most `capacity` tiled windows on screen. A window that does not fit any more goes to the
//! next workspace on the same output that still has room, and focus follows it there.

use niri_ipc::{Action, Request, Response, Window, Workspace, WorkspaceReferenceArg, socket::Socket};

use crate::niri_ipc_utils::send_action;

/// Tiled windows on a workspace: floating windows do not take up grid slots.
fn tiled_count(windows: &[Window], workspace_id: u64) -> usize {
    windows
        .iter()
        .filter(|window| window.workspace_id == Some(workspace_id) && !window.is_floating)
        .count()
}

/// The first workspace after `from_workspace` on the same output that holds fewer than `capacity` tiled windows.
///
/// Candidates are the workspaces with the same output and a larger `idx`, checked in `idx` order, so the closest
/// workspace with room wins regardless of how niri ordered the slice. None when there is no such workspace.
pub fn next_workspace_with_room(
    workspaces: &[Workspace],
    windows: &[Window],
    from_workspace: u64,
    capacity: usize,
) -> Option<u64> {
    let from = workspaces.iter().find(|workspace| workspace.id == from_workspace)?;
    let output = from.output.as_ref()?;
    let mut candidates: Vec<&Workspace> = workspaces
        .iter()
        .filter(|workspace| workspace.output.as_deref() == Some(output.as_str()) && workspace.idx > from.idx)
        .collect();
    candidates.sort_by_key(|workspace| workspace.idx);
    candidates
        .into_iter()
        .find(|candidate| tiled_count(windows, candidate.id) < capacity)
        .map(|workspace| workspace.id)
}

/// Moves `window_id` to the next workspace with room when `workspace_id` holds more than `capacity` tiled windows.
///
/// Returns true when it moved the window.
pub fn move_to_next_workspace_if_full(socket: &mut Socket, workspace_id: u64, window_id: u64, capacity: usize) -> bool {
    let Ok(Ok(Response::Workspaces(workspaces))) = socket.send(Request::Workspaces) else {
        eprintln!("[grid]: could not get workspaces from niri");
        return false;
    };
    let Ok(Ok(Response::Windows(windows))) = socket.send(Request::Windows) else {
        eprintln!("[grid]: could not get windows from niri");
        return false;
    };

    if tiled_count(&windows, workspace_id) <= capacity {
        return false;
    }
    let Some(target) = next_workspace_with_room(&workspaces, &windows, workspace_id, capacity) else {
        return false;
    };

    send_action(
        socket,
        Action::MoveWindowToWorkspace {
            window_id: Some(window_id),
            reference: WorkspaceReferenceArg::Id(target),
            focus: false,
        },
    );
    println!(
        "[grid]: workspace {} is full, moved window {} to workspace {}",
        workspace_id, window_id, target
    );
    true
}

#[cfg(test)]
mod tests {
    use niri_ipc::WindowLayout;

    use super::*;

    fn workspace(id: u64, idx: u8, output: Option<&str>) -> Workspace {
        Workspace {
            id,
            idx,
            name: None,
            output: output.map(str::to_string),
            is_urgent: false,
            is_active: false,
            is_focused: false,
            active_window_id: None,
        }
    }

    fn window(id: u64, workspace_id: u64, is_floating: bool) -> Window {
        Window {
            id,
            title: None,
            app_id: None,
            pid: None,
            workspace_id: Some(workspace_id),
            is_focused: false,
            is_floating,
            is_urgent: false,
            layout: WindowLayout {
                pos_in_scrolling_layout: None,
                tile_size: (100.0, 100.0),
                window_size: (100, 100),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: None,
        }
    }

    #[test]
    fn picks_the_next_workspace_when_it_has_room() {
        let workspaces = [
            workspace(1, 0, Some("eDP-1")),
            workspace(2, 1, Some("eDP-1")),
            workspace(3, 2, Some("eDP-1")),
        ];
        let windows = [window(10, 1, false), window(11, 2, false)];
        assert_eq!(next_workspace_with_room(&workspaces, &windows, 1, 3), Some(2));
    }

    #[test]
    fn skips_a_full_workspace_and_takes_the_one_after() {
        let workspaces = [
            workspace(1, 0, Some("eDP-1")),
            workspace(2, 1, Some("eDP-1")),
            workspace(3, 2, Some("eDP-1")),
            workspace(4, 3, Some("eDP-1")),
        ];
        let windows = [
            window(10, 1, false),
            window(11, 1, false),
            window(12, 2, false),
            window(13, 2, false),
            window(14, 3, false),
        ];
        // workspaces 1 and 2 are full at capacity 2, workspace 3 has one window left
        assert_eq!(next_workspace_with_room(&workspaces, &windows, 1, 2), Some(3));
    }

    #[test]
    fn ignores_other_outputs_and_smaller_indices() {
        let workspaces = [
            workspace(10, 1, Some("DP-1")),
            workspace(11, 0, Some("eDP-1")),
            workspace(12, 3, Some("eDP-1")),
        ];
        let windows: Vec<Window> = Vec::new();
        // 10 has room but is on another output, 11 has room but comes before 12
        assert_eq!(next_workspace_with_room(&workspaces, &windows, 12, 1), None);
        assert_eq!(next_workspace_with_room(&workspaces, &windows, 11, 1), Some(12));
    }

    #[test]
    fn floating_windows_do_not_count() {
        let workspaces = [workspace(1, 0, Some("eDP-1")), workspace(2, 1, Some("eDP-1"))];
        let windows = [window(10, 2, false), window(11, 2, true), window(12, 2, true)];
        // only window 10 is tiled, so workspace 2 still has room at capacity 2
        assert_eq!(next_workspace_with_room(&workspaces, &windows, 1, 2), Some(2));
    }

    #[test]
    fn none_when_no_later_workspace_has_room() {
        let workspaces = [
            workspace(1, 0, Some("eDP-1")),
            workspace(2, 1, Some("eDP-1")),
            workspace(3, 2, Some("eDP-1")),
        ];
        let windows = [
            window(10, 2, false),
            window(11, 2, false),
            window(12, 3, false),
            window(13, 3, false),
        ];
        assert_eq!(next_workspace_with_room(&workspaces, &windows, 1, 2), None);
    }

    #[test]
    fn none_for_an_unknown_workspace_or_one_without_an_output() {
        let workspaces = [
            workspace(1, 0, Some("eDP-1")),
            workspace(2, 1, None),
            workspace(3, 2, Some("eDP-1")),
        ];
        let windows: Vec<Window> = Vec::new();
        assert_eq!(next_workspace_with_room(&workspaces, &windows, 99, 1), None);
        assert_eq!(next_workspace_with_room(&workspaces, &windows, 2, 1), None);
    }

    #[test]
    fn candidates_are_ordered_by_idx_not_by_slice_position() {
        let workspaces = [
            workspace(10, 2, Some("eDP-1")),
            workspace(11, 1, Some("eDP-1")),
            workspace(12, 0, Some("eDP-1")),
        ];
        let windows: Vec<Window> = Vec::new();
        // 11 has the smaller idx, though 10 sits before it in the slice and would win by position
        assert_eq!(next_workspace_with_room(&workspaces, &windows, 12, 1), Some(11));
    }
}
