use std::collections::HashMap;

use niri_ipc::state::{EventStreamState, EventStreamStatePart};
use niri_ipc::{Action, Event};
use niri_ipc::{Request, socket::Socket};

use tokio::io::{AsyncWriteExt, WriteHalf};
use tokio::net::UnixStream;
use tokio::sync::mpsc::{Sender, UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::config::MiriConfig;
use crate::ipc::{Command, IPCMessage, IPCMessageContainer, MiriAction, MiriGet};
use crate::layout::grid::{
    Columns, GridChange, OutputDescriptor, SCROLL_SETTLE, ScrollBack, arrange_grid, columns_fit_output, columns_of,
    scroll_back_still_valid,
};
use crate::layout::{Arrival, WorkspaceLayout};
use crate::miri_overrides::handle_override;
use crate::miri_socket::{MiriListener, MiriSocket};
use crate::niri_ipc_utils::{
    event_state_has_fullscreen_window, focus_is_unset_or_on_workspace, get_output, get_windows_on_focused_workspace,
    has_fullscreen_window, send_action, warn_if_version_mismatch,
};
use crate::niri_socket::NiriSocket;
use crate::service_state::{Mode, ServiceState, copy_event_state_to_layout};
trait CliRunner {
    /// Returns a [`ScrollBack`] when running the command left a view that has to be scrolled
    /// back once niri settled, see [`ScrollBack`].
    fn run(
        &self,
        action_socket: &mut Socket,
        event_state: &EventStreamState,
        service_state: &mut ServiceState,
        reply: Option<UnboundedSender<String>>,
    ) -> Option<ScrollBack>;
}

impl CliRunner for Command {
    fn run(
        &self,
        action_socket: &mut Socket,
        event_state: &EventStreamState,
        service_state: &mut ServiceState,
        reply: Option<UnboundedSender<String>>,
    ) -> Option<ScrollBack> {
        match self {
            Command::Service { service_command: _ } => None,
            Command::Action { action } => action.run(action_socket, event_state, service_state, reply),
            Command::Get { get } => get.run(action_socket, event_state, service_state, reply),
            Command::Override { override_action } => {
                handle_override(override_action.clone(), action_socket, service_state);
                None
            }
        }
    }
}

impl CliRunner for MiriAction {
    fn run(
        &self,
        action_socket: &mut Socket,
        event_state: &EventStreamState,
        service_state: &mut ServiceState,
        _reply: Option<UnboundedSender<String>>,
    ) -> Option<ScrollBack> {
        if let MiriAction::ReloadConfig = self {
            match MiriConfig::try_load() {
                Ok(config) => {
                    service_state.config = config;
                    println!("[ACTION]: ReloadConfig");
                }
                Err(e) => {
                    eprintln!("[ACTION]: ReloadConfig failed, keeping the current config: {}", e);
                }
            }
        }

        let Some(focused_workspace) = service_state.current_layout.get_focused_workspace_mut() else {
            eprintln!("No focused workspace, ignoring action {:?}", self);
            return None;
        };
        let Some(workspace_windows) = get_windows_on_focused_workspace(event_state) else {
            eprintln!("Could not get workspace windows");
            return None;
        };

        match self {
            MiriAction::CycleFocusedWorkspaceMode => {
                println!("[ACTION]: CycleFocusedWorkspaceMode");
                focused_workspace.mode = focused_workspace.mode.next_in(&service_state.config.global.mode_cycle);
            }
            MiriAction::SetFocusedWorkspaceMode { mode } => {
                println!("[ACTION]: SetFocusedWorkspaceMode to {:?}", mode);
                focused_workspace.mode = *mode;
            }
            MiriAction::ReloadConfig => {}
        }
        focused_workspace.force_mode(workspace_windows, action_socket, &service_state.config)
    }
}

impl CliRunner for MiriGet {
    fn run(
        &self,
        _action_socket: &mut Socket,
        _event_state: &EventStreamState,
        service_state: &mut ServiceState,
        reply: Option<UnboundedSender<String>>,
    ) -> Option<ScrollBack> {
        match self {
            MiriGet::FocusedWorkspaceMode { watch } => {
                println!("[GET]: FocusedWorkspaceMode");
                let mode = focused_mode(service_state);
                let Some(reply) = reply else {
                    eprintln!("Get command did not include a reply channel");
                    return None;
                };
                if *watch {
                    if reply.send(mode.clone()).is_ok() {
                        service_state.last_watched_mode = Some(mode);
                        service_state.mode_watchers.push(reply);
                    }
                } else {
                    let _ = reply.send(mode);
                }
            }
        }
        None
    }
}

fn focused_mode(service_state: &ServiceState) -> String {
    service_state
        .current_layout
        .workspaces
        .values()
        .find(|workspace| workspace.is_focused)
        .map(|workspace| workspace.mode.as_str().to_string())
        .unwrap_or_default()
}

fn broadcast_mode_change(
    new_mode: &str,
    last_watched_mode: &mut Option<String>,
    watchers: &mut Vec<UnboundedSender<String>>,
) {
    if last_watched_mode.as_deref() == Some(new_mode) {
        return;
    }

    watchers.retain(|watcher| watcher.send(new_mode.to_string()).is_ok());
    *last_watched_mode = Some(new_mode.to_string());
}

enum MiriEvent {
    CliCommand(Command, Option<UnboundedSender<String>>),
    NiriEvent(niri_ipc::Event),
    // i can easily add other event listeners here such as mouse, keyboard, etc. these would be part of THIS process
}

async fn write_replies(mut writer: WriteHalf<UnixStream>, mut rx: UnboundedReceiver<String>) {
    while let Some(reply) = rx.recv().await {
        if let Err(e) = writer.write_all(format!("{}\n", reply).as_bytes()).await {
            eprintln!("Failed to write reply to miri socket: {}", e);
            break;
        }
        if let Err(e) = writer.flush().await {
            eprintln!("Failed to flush reply to miri socket: {}", e);
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn handle_cli_connection(mut socket: MiriSocket, tx: Sender<MiriEvent>) {
    while let Some(line) = socket.read().await {
        match serde_json::from_str::<IPCMessageContainer>(&line) {
            Ok(container) => {
                let IPCMessage::CliExecute(command) = container.message;
                let reply_tx = if matches!(&command, Command::Get { .. }) {
                    let Some(writer) = socket.take_writer() else {
                        eprintln!("Miri socket write half was already taken");
                        continue;
                    };
                    let (reply_tx, reply_rx) = unbounded_channel::<String>();
                    tokio::spawn(write_replies(writer, reply_rx));
                    Some(reply_tx)
                } else {
                    None
                };
                if let Err(e) = tx.send(MiriEvent::CliCommand(command, reply_tx)).await {
                    eprintln!("Failed to send command to main loop: {}", e);
                }
            }
            Err(e) => eprintln!("Failed to parse message '{}': {}", line.trim(), e),
        }
    }
}

async fn run_cli_listener(tx: Sender<MiriEvent>) {
    let listener = MiriListener::bind().await;

    loop {
        let socket = listener.accept().await;
        let tx = tx.clone();
        tokio::spawn(handle_cli_connection(socket, tx));
    }
}

async fn run_niri_event_listener(tx: Sender<MiriEvent>) {
    let mut socket = NiriSocket::connect().await;
    socket.send(&Request::EventStream).await;

    loop {
        // without this check, EOF (niri exited) is an endless stream of empty lines and the loop spins at 100% CPU
        let Some(line) = socket.read().await else {
            eprintln!("Lost connection to the niri event stream, exiting");
            std::process::exit(1);
        };
        if let Ok(event) = serde_json::from_str::<niri_ipc::Event>(&line) {
            tx.send(MiriEvent::NiriEvent(event)).await.unwrap();
        }
    }
}

/// How long layout changes on a workspace must stay quiet before its grid is checked for drift.
/// Short enough that fullscreen exits snap right back into the grid, long enough to span a
/// split layout/resize burst.
const RECONCILE_DEBOUNCE: tokio::time::Duration = tokio::time::Duration::from_millis(150);

/// (check deadline, workspace id, columns from before the drift, whether the burst was a
/// fullscreen cycle) of grid workspaces whose layout changes are waiting to be checked.
type PendingReconciles = Vec<(tokio::time::Instant, u64, Option<Columns>, bool)>;

/// Grid workspaces paused while a window on them is fullscreen, mapped to the columns from before
/// fullscreen began and the output's logical width. Re-checked purely on `WindowLayoutsChanged`
/// (zero polling while fullscreen).
type FullscreenPaused = HashMap<u64, (Option<Columns>, Option<f64>)>;

/// Scroll-backs waiting for resizing columns to commit their narrower `tile_size.0`, see
/// [`ScrollBack`]. Fired immediately when `WindowLayoutsChanged` shows the columns fit on screen,
/// or on the fallback deadline otherwise.
type PendingScrollBacks = Vec<(tokio::time::Instant, ScrollBack)>;

fn schedule_scroll_back(pending: &mut PendingScrollBacks, scroll_back: Option<ScrollBack>) {
    let Some(scroll_back) = scroll_back else {
        return;
    };
    // a newer arrangement supersedes the pending scroll-back of the same workspace
    pending.retain(|(_, scheduled)| scheduled.workspace_id != scroll_back.workspace_id);
    pending.push((tokio::time::Instant::now() + SCROLL_SETTLE, scroll_back));
}

fn fire_scroll_back_if_valid(action_socket: &mut Socket, scroll_back: &ScrollBack) {
    if scroll_back_still_valid(action_socket, scroll_back) {
        send_action(action_socket, Action::FocusWindow { id: scroll_back.first });
        send_action(
            action_socket,
            Action::FocusWindow {
                id: scroll_back.focused,
            },
        );
    }
}

fn flush_ready_scroll_backs(
    event_state: &EventStreamState,
    action_socket: &mut Socket,
    scroll_backs: &mut PendingScrollBacks,
) {
    if scroll_backs.is_empty() {
        return;
    }
    let windows: Vec<niri_ipc::Window> = event_state.windows.windows.values().cloned().collect();
    let mut ready = Vec::new();
    scroll_backs.retain(|(_, sb)| {
        let fits = sb
            .output_width
            .is_some_and(|out_w| columns_fit_output(&windows, &sb.target, out_w));
        if fits {
            ready.push(sb.clone());
            false
        } else {
            true
        }
    });
    for scroll_back in ready {
        fire_scroll_back_if_valid(action_socket, &scroll_back);
    }
}

fn handle_niri_event(
    event: Event,
    event_state: &mut EventStreamState,
    service_state: &mut ServiceState,
    action_socket: &mut Socket,
    pending: &mut PendingReconciles,
    fullscreen_paused: &mut FullscreenPaused,
    scroll_backs: &mut PendingScrollBacks,
) {
    std::mem::swap(&mut service_state.previous_layout, &mut service_state.current_layout);
    // TODO: find a way to not have to clone the event
    event_state.apply(event.clone());
    copy_event_state_to_layout(
        event_state,
        &service_state.previous_layout,
        &mut service_state.current_layout,
    );

    // make workspaces that already have windows default to scroll mode
    // this prevents scenarios where if miri.service crashes/restarts, the state doesnt remain broken
    // FIXME: we will obviously want this to never happen but its a good fix for now
    if !service_state.first_niri_event_received {
        // although this isn't the first event, its the first event where windows get assigned to workspaces (which is what we care about)
        if let niri_ipc::Event::WindowsChanged { .. } = event {
            service_state.first_niri_event_received = true;
            service_state.initialize_workspace_modes();
        }
    }

    match event {
        niri_ipc::Event::WindowOpenedOrChanged { ref window } => {
            let Some(window_workspace_id) = window.workspace_id else {
                // TODO: figure out how to handle this. this means its a window we are dragging (and possibly other cases)
                return;
            };

            // use the workspace the window is on, not the focused workspace. windows on other workspaces also send this event (title changes, etc)
            let Some(current_workspace) = service_state.current_layout.workspaces.get(&window_workspace_id) else {
                eprintln!(
                    "Could not find workspace {} of window {}",
                    window_workspace_id, window.id
                );
                return;
            };

            let Some(previous_workspace) = service_state.previous_layout.get_window_workspace(window.id) else {
                println!("[EVENT]: window opened");
                // a pending drift check would rebuild around columns from before this window:
                // the layout events of the gain flow schedule a fresh check
                pending.retain(|(_, id, ..)| *id != window_workspace_id);
                fullscreen_paused.remove(&window_workspace_id);
                let previous_focused_window = service_state
                    .previous_layout
                    .workspaces
                    .get(&window_workspace_id)
                    .and_then(|workspace| workspace.get_focused_window());

                let effect = current_workspace.gain_window(
                    window,
                    Arrival::Opened,
                    &service_state.config,
                    action_socket,
                    previous_focused_window,
                );
                if let Some(pending_move) = effect.pending_move_focus {
                    service_state.pending_move_focus = Some(pending_move);
                }
                schedule_scroll_back(scroll_backs, effect.scroll_back);
                return;
            };

            println!("[EVENT]: window changed");

            if previous_workspace.id != current_workspace.id {
                println!("[EVENT]: window moved to new workspace");
                pending.retain(|(_, id, ..)| *id != previous_workspace.id && *id != current_workspace.id);
                fullscreen_paused.remove(&previous_workspace.id);
                fullscreen_paused.remove(&current_workspace.id);
                // get the state of the workspace the window left, but on the current state
                if let Some(left_workspace_current_state) =
                    service_state.current_layout.workspaces.get(&previous_workspace.id)
                {
                    schedule_scroll_back(
                        scroll_backs,
                        left_workspace_current_state.lose_window(
                            Some(previous_workspace),
                            &service_state.config,
                            action_socket,
                        ),
                    );
                }
                let effect =
                    current_workspace.gain_window(window, Arrival::MovedIn, &service_state.config, action_socket, None);
                if let Some(pending_move) = effect.pending_move_focus {
                    service_state.pending_move_focus = Some(pending_move);
                }
                schedule_scroll_back(scroll_backs, effect.scroll_back);
                // A grid override (or next-workspace overflow) moved this window here without
                // following focus (focusing it mid transition is what left the view on a stale
                // scroll offset). The layout is arranged now and the window is visible where it
                // belongs, so focus it: the user follows the window without the view ever
                // scrolling. Only if focus is still on the workspace the window came from, so
                // nothing the user grabbed in the meantime is stolen back.
                if service_state
                    .pending_move_focus
                    .as_ref()
                    .is_some_and(|pending_move| pending_move.window == window.id)
                {
                    let pending_move = service_state.pending_move_focus.take().expect("just checked");
                    if focus_is_unset_or_on_workspace(action_socket, pending_move.from_workspace) {
                        send_action(action_socket, Action::FocusWindow { id: window.id });
                    }
                }
                return;
            }

            // handle window switching from tiling->floating and floating->tiling
            if let Some(previous_window) = previous_workspace
                .windows
                .iter()
                .find(|previous_window| previous_window.id == window.id)
            {
                match (previous_window.is_floating, window.is_floating) {
                    (true, false) => {
                        pending.retain(|(_, id, ..)| *id != window_workspace_id);
                        fullscreen_paused.remove(&window_workspace_id);
                        let effect = current_workspace.gain_window(
                            window,
                            Arrival::Tiled,
                            &service_state.config,
                            action_socket,
                            previous_workspace.get_focused_window(),
                        );
                        schedule_scroll_back(scroll_backs, effect.scroll_back);
                    }
                    (false, true) => {
                        pending.retain(|(_, id, ..)| *id != window_workspace_id);
                        fullscreen_paused.remove(&window_workspace_id);
                        schedule_scroll_back(
                            scroll_backs,
                            current_workspace.lose_window(
                                Some(previous_workspace),
                                &service_state.config,
                                action_socket,
                            ),
                        )
                    }
                    _ => {}
                }
            };
        }
        niri_ipc::Event::WindowClosed { id } => {
            println!("[EVENT]: window closed");
            // the closed window is gone from the current layout, so find where it was in the previous layout
            let Some(previous_workspace) = service_state.previous_layout.get_window_workspace(id) else {
                return;
            };
            if service_state
                .pending_move_focus
                .as_ref()
                .is_some_and(|pending_move| pending_move.window == id)
            {
                service_state.pending_move_focus = None;
            }
            if let Some(current_workspace) = service_state.current_layout.workspaces.get(&previous_workspace.id) {
                pending.retain(|(_, id, ..)| *id != previous_workspace.id);
                fullscreen_paused.remove(&previous_workspace.id);
                schedule_scroll_back(
                    scroll_backs,
                    current_workspace.lose_window(Some(previous_workspace), &service_state.config, action_socket),
                );
            }
        }
        niri_ipc::Event::WindowsChanged { windows: _ } => {
            println!("[EVENT]: windows changed");
        }
        niri_ipc::Event::WindowLayoutsChanged { changes } => {
            // If any pending scroll-back was waiting for clients to commit narrower tile widths,
            // fire it immediately as soon as the live widths fit on screen.
            flush_ready_scroll_backs(event_state, action_socket, scroll_backs);

            // niri reshuffles tiled windows without an open/close/floating event too: after a
            // fullscreen round trip the window stays in a column of its own and the grid would
            // silently drift into a scroll-like arrangement. Schedule a check of the grids the
            // changes touch for after niri settled: reacting right away would fight the
            // fullscreen transition halfway through.
            let mut grid_workspaces: Vec<u64> = Vec::new();
            for (window_id, layout) in &changes {
                // floating windows are not part of the grid
                if layout.pos_in_scrolling_layout.is_none() {
                    continue;
                }
                let Some(workspace) = service_state.current_layout.get_window_workspace(*window_id) else {
                    continue;
                };
                if workspace.mode == Mode::Grid && !grid_workspaces.contains(&workspace.id) {
                    grid_workspaces.push(workspace.id);
                }
            }
            let deadline = tokio::time::Instant::now() + RECONCILE_DEBOUNCE;
            for workspace_id in grid_workspaces {
                // If this workspace was parked in fullscreen, stay parked with zero polling while
                // fullscreen is still active; once it ends, schedule a trusted reconcile with the
                // pre-fullscreen column order preserved.
                if let Some((_, paused_output_width)) = fullscreen_paused.get(&workspace_id).cloned() {
                    if event_state_has_fullscreen_window(event_state, workspace_id, paused_output_width) {
                        continue;
                    }
                    let before = fullscreen_paused.remove(&workspace_id).and_then(|(b, _)| b);
                    pending.retain(|(_, id, ..)| *id != workspace_id);
                    pending.push((deadline, workspace_id, before, true));
                    continue;
                }
                if let Some(entry) = pending.iter_mut().find(|(_, id, ..)| *id == workspace_id) {
                    entry.0 = entry.0.min(deadline);
                    continue;
                }
                // remember the columns as they were before this burst of changes: reading the
                // order from the live layout after the drift would scramble the fill order
                let before = service_state
                    .previous_layout
                    .workspaces
                    .get(&workspace_id)
                    .map(columns_of);
                // not trusted yet: a fullscreen cycle earns trust once the guard sees it
                pending.push((deadline, workspace_id, before, false));
            }
        }
        _ => {}
    }
}

/// Pull a grid workspace back into its grid once its layout has gone quiet: after a fullscreen
/// round trip niri leaves the window in a column of its own, which looks like scroll mode.
/// Does nothing while a window on the workspace is fullscreen, parking the workspace until
/// `WindowLayoutsChanged` signals fullscreen ended (no 100ms polling).
fn reconcile_workspace(
    workspace_id: u64,
    before: Option<&Columns>,
    trust_before: bool,
    service_state: &ServiceState,
    action_socket: &mut Socket,
    fullscreen_paused: &mut FullscreenPaused,
) -> Option<ScrollBack> {
    let workspace = service_state.current_layout.workspaces.get(&workspace_id)?;
    if workspace.mode != Mode::Grid {
        return None;
    }
    let output_width = workspace
        .output
        .as_deref()
        .and_then(|name| get_output(action_socket, name))
        .and_then(|info| OutputDescriptor::from_niri_output(&info).logical_size)
        .map(|(w, _)| f64::from(w));
    if has_fullscreen_window(action_socket, workspace_id, output_width) {
        // Still fullscreen: park without any timer; the next WindowLayoutsChanged on this
        // workspace (when fullscreen exits) will schedule the trusted reconcile.
        fullscreen_paused
            .entry(workspace_id)
            .or_insert_with(|| (before.cloned(), output_width));
        return None;
    }
    arrange_grid(
        workspace_id,
        workspace.output.as_deref(),
        GridChange::Reconcile { before, trust_before },
        &service_state.config.grid,
        action_socket,
    )
}

pub async fn main_service() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<MiriEvent>(64);
    let mut action_socket = Socket::connect().expect("Failed to connect to niri_ipc action socket");
    let mut event_state = EventStreamState::default();
    let config = MiriConfig::load();
    let mut service_state = ServiceState::new(config);
    // grids whose layout changes are waiting to be checked, see PendingReconciles
    let mut pending: PendingReconciles = Vec::new();
    // grids paused while a window is fullscreen (no polling), see FullscreenPaused
    let mut fullscreen_paused: FullscreenPaused = HashMap::new();
    // views waiting for resizing columns to commit narrower widths, see PendingScrollBacks
    let mut scroll_backs: PendingScrollBacks = Vec::new();

    warn_if_version_mismatch(&mut action_socket);

    tokio::spawn(run_cli_listener(tx.clone()));
    tokio::spawn(run_niri_event_listener(tx.clone()));

    loop {
        let now = tokio::time::Instant::now();

        // grids whose layout changes have gone quiet are checked for drift
        let due: Vec<(u64, Option<Columns>, bool)> = pending
            .iter()
            .filter(|(at, ..)| *at <= now)
            .map(|(_, id, before, trust)| (*id, before.clone(), *trust))
            .collect();
        pending.retain(|(at, ..)| *at > now);
        for (workspace_id, before, trust_before) in due {
            schedule_scroll_back(
                &mut scroll_backs,
                reconcile_workspace(
                    workspace_id,
                    before.as_ref(),
                    trust_before,
                    &service_state,
                    &mut action_socket,
                    &mut fullscreen_paused,
                ),
            );
        }

        // Fallback fire for any scroll-back whose resize event didn't already trigger it
        let due: Vec<ScrollBack> = scroll_backs
            .iter()
            .filter(|(at, ..)| *at <= now)
            .map(|(_, scroll_back)| scroll_back.clone())
            .collect();
        scroll_backs.retain(|(at, ..)| *at > now);
        for scroll_back in due {
            fire_scroll_back_if_valid(&mut action_socket, &scroll_back);
        }

        let wake = pending
            .iter()
            .map(|(at, ..)| *at)
            .chain(scroll_backs.iter().map(|(at, ..)| *at))
            .min();
        let event = match wake {
            Some(deadline) => tokio::select! {
                event = rx.recv() => event,
                // a deadline passed and the reconciles above ran on the next pass
                _ = tokio::time::sleep_until(deadline) => continue,
            },
            None => rx.recv().await,
        };
        let Some(event) = event else {
            // the command channel closed, nothing left to do
            break;
        };
        match event {
            MiriEvent::CliCommand(command, reply) => {
                schedule_scroll_back(
                    &mut scroll_backs,
                    command.run(&mut action_socket, &event_state, &mut service_state, reply),
                );
            }
            MiriEvent::NiriEvent(event) => handle_niri_event(
                event,
                &mut event_state,
                &mut service_state,
                &mut action_socket,
                &mut pending,
                &mut fullscreen_paused,
                &mut scroll_backs,
            ),
        }

        let mode = focused_mode(&service_state);
        broadcast_mode_change(
            &mode,
            &mut service_state.last_watched_mode,
            &mut service_state.mode_watchers,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcasts_mode_changes_without_duplicates() {
        let (tx1, mut rx1) = unbounded_channel();
        let (tx2, mut rx2) = unbounded_channel();
        let mut watchers = vec![tx1, tx2];
        let mut last_mode = None;

        broadcast_mode_change("scroll", &mut last_mode, &mut watchers);

        assert_eq!(last_mode.as_deref(), Some("scroll"));
        assert_eq!(rx1.try_recv(), Ok("scroll".to_string()));
        assert_eq!(rx2.try_recv(), Ok("scroll".to_string()));

        broadcast_mode_change("scroll", &mut last_mode, &mut watchers);

        assert!(rx1.try_recv().is_err());
        assert!(rx2.try_recv().is_err());
    }

    #[test]
    fn removes_closed_watchers() {
        let (tx1, rx1) = unbounded_channel();
        let (tx2, mut rx2) = unbounded_channel();
        drop(rx1);
        let mut watchers = vec![tx1, tx2];
        let mut last_mode = Some("scroll".to_string());

        broadcast_mode_change("master", &mut last_mode, &mut watchers);

        assert_eq!(watchers.len(), 1);
        assert_eq!(rx2.try_recv(), Ok("master".to_string()));
        assert_eq!(last_mode.as_deref(), Some("master"));
    }
}
