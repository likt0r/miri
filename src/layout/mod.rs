use niri_ipc::{Window, socket::Socket};
pub mod grid;
pub mod master;
pub mod next_workspace;
pub mod scroll;

use crate::{
    config::{GridWhenFull, MiriConfig},
    layout::{
        grid::{GridChange, GridShape, ScrollBack, arrange_grid, columns_of},
        master::{force_master_layout, handle_master_gain_window, handle_master_lose_window},
        next_workspace::move_to_next_workspace_if_full,
        scroll::force_scroll_layout,
    },
    service_state::{MiriWindow, MiriWorkspace, Mode, PendingMoveFocus},
};

/// How a window came to a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    /// it just opened
    Opened,
    /// it was moved here from another workspace
    MovedIn,
    /// it was floating and is tiled now
    Tiled,
}

/// Follow-up work a layout arrangement hands back to the service loop.
#[derive(Default)]
pub struct LayoutEffect {
    pub scroll_back: Option<ScrollBack>,
    pub pending_move_focus: Option<PendingMoveFocus>,
}

pub trait WorkspaceLayout {
    /// Arranges a newly arrived window and returns any deferred scroll-back or unfocused move focus.
    fn gain_window(
        &self,
        new_window: &Window,
        arrival: Arrival,
        config: &MiriConfig,
        action_socket: &mut Socket,
        previous_focused_window: Option<&MiriWindow>,
    ) -> LayoutEffect;
    /// `before` is this workspace as it was before it lost the window (layouts that care about the old order)
    fn lose_window(
        &self,
        before: Option<&MiriWorkspace>,
        config: &MiriConfig,
        action_socket: &mut Socket,
    ) -> Option<ScrollBack>;
    fn force_mode(&self, windows: Vec<&Window>, socket: &mut Socket, config: &MiriConfig) -> Option<ScrollBack>;
}

impl WorkspaceLayout for MiriWorkspace {
    fn gain_window(
        &self,
        new_window: &Window,
        arrival: Arrival,
        config: &MiriConfig,
        action_socket: &mut Socket,
        previous_focused_window: Option<&MiriWindow>,
    ) -> LayoutEffect {
        if new_window.is_floating {
            return LayoutEffect::default();
        }

        match self.mode {
            Mode::Master => {
                handle_master_gain_window(self, new_window, config, action_socket, previous_focused_window);
                LayoutEffect::default()
            }
            Mode::Grid => {
                // only windows that just opened, or that were moved onto a full grid when
                // `when_full_on_move` says so, move on: a window moved onto a grid with room stays
                let shape = GridShape::for_live_output(&config.grid, self.output.as_deref(), action_socket);
                let when_full = match arrival {
                    Arrival::Opened => shape.when_full,
                    Arrival::MovedIn => shape.when_full_on_move,
                    _ => GridWhenFull::AddColumn,
                };
                if when_full == GridWhenFull::NextWorkspace
                    && move_to_next_workspace_if_full(action_socket, self.id, new_window.id, shape.capacity())
                {
                    return LayoutEffect {
                        scroll_back: None,
                        pending_move_focus: Some(PendingMoveFocus {
                            window: new_window.id,
                            from_workspace: self.id,
                        }),
                    };
                }
                LayoutEffect {
                    scroll_back: arrange_grid(
                        self.id,
                        self.output.as_deref(),
                        GridChange::Gained {
                            window: new_window.id,
                            focused_before: previous_focused_window.map(|w| w.id),
                            arrival,
                        },
                        &config.grid,
                        action_socket,
                    ),
                    pending_move_focus: None,
                }
            }
            Mode::Scroll => LayoutEffect::default(),
        }
    }

    fn lose_window(
        &self,
        before: Option<&MiriWorkspace>,
        config: &MiriConfig,
        action_socket: &mut Socket,
    ) -> Option<ScrollBack> {
        match self.mode {
            Mode::Master => {
                handle_master_lose_window(self, config, action_socket);
                None
            }
            Mode::Grid => {
                // niri closes the gap by moving the windows below up, which scrambles a row-wise fill order;
                // the order from before is the one to keep
                let before = before.filter(|before| before.id == self.id).map(columns_of);
                arrange_grid(
                    self.id,
                    self.output.as_deref(),
                    GridChange::Lost {
                        before: before.as_ref(),
                    },
                    &config.grid,
                    action_socket,
                )
            }
            Mode::Scroll => None,
        }
    }
    fn force_mode(&self, windows: Vec<&Window>, socket: &mut Socket, config: &MiriConfig) -> Option<ScrollBack> {
        match self.mode {
            Mode::Master => {
                force_master_layout(windows, socket, config);
                None
            }
            Mode::Grid => arrange_grid(
                self.id,
                self.output.as_deref(),
                GridChange::Rearrange,
                &config.grid,
                socket,
            ),
            Mode::Scroll => {
                if config.scroll.spread_windows_on_enter {
                    force_scroll_layout(windows, socket, config.scroll.column_width_percentage);
                }
                None
            }
        }
    }
}
