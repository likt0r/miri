use niri_ipc::{Window, socket::Socket};
pub mod grid;
pub mod master;
pub mod next_workspace;
pub mod scroll;

use crate::{
    config::MiriConfig,
    layout::{
        grid::{GridChange, arrange_grid, columns_of},
        master::{force_master_layout, handle_master_gain_window, handle_master_lose_window},
        scroll::force_scroll_layout,
    },
    service_state::{MiriWindow, MiriWorkspace, Mode},
};

pub trait WorkspaceLayout {
    fn gain_window(
        &self,
        new_window: &Window,
        config: &MiriConfig,
        action_socket: &mut Socket,
        previous_focused_window: Option<&MiriWindow>,
    );
    /// `before` is this workspace as it was before it lost the window (layouts that care about the old order)
    fn lose_window(&self, before: Option<&MiriWorkspace>, config: &MiriConfig, action_socket: &mut Socket);
    fn force_mode(&self, windows: Vec<&Window>, socket: &mut Socket, config: &MiriConfig);
}

impl WorkspaceLayout for MiriWorkspace {
    fn gain_window(
        &self,
        new_window: &Window,
        config: &MiriConfig,
        action_socket: &mut Socket,
        previous_focused_window: Option<&MiriWindow>,
    ) {
        if new_window.is_floating {
            return;
        }

        match self.mode {
            Mode::Master => {
                handle_master_gain_window(self, new_window, config, action_socket, previous_focused_window);
            }
            Mode::Grid => {
                arrange_grid(
                    self.id,
                    Some(&self.output),
                    GridChange::Gained {
                        window: new_window.id,
                        focused_before: previous_focused_window.map(|w| w.id),
                    },
                    &config.grid,
                    action_socket,
                );
            }
            Mode::Scroll => {}
        }
    }

    fn lose_window(&self, before: Option<&MiriWorkspace>, config: &MiriConfig, action_socket: &mut Socket) {
        match self.mode {
            Mode::Master => {
                handle_master_lose_window(self, config, action_socket);
            }
            Mode::Grid => {
                // niri closes the gap by moving the windows below up, which scrambles a row-wise fill order;
                // the order from before is the one to keep
                let before = before
                    .filter(|before| before.id == self.id)
                    .map(columns_of);
                arrange_grid(
                    self.id,
                    Some(&self.output),
                    GridChange::Lost {
                        before: before.as_ref(),
                    },
                    &config.grid,
                    action_socket,
                )
            }
            Mode::Scroll => {}
        }
    }
    fn force_mode(&self, windows: Vec<&Window>, socket: &mut Socket, config: &MiriConfig) {
        match self.mode {
            Mode::Master => force_master_layout(windows, socket, config),
            Mode::Grid => arrange_grid(self.id, Some(&self.output), GridChange::Rearrange, &config.grid, socket),
            Mode::Scroll => {
                if config.scroll.spread_windows_on_enter {
                    force_scroll_layout(windows, socket, config.scroll.column_width_percentage);
                }
            }
        }
    }
}
