use niri_ipc::Event;
use niri_ipc::state::{EventStreamState, EventStreamStatePart};
use niri_ipc::{Request, socket::Socket};

use tokio::io::{AsyncWriteExt, WriteHalf};
use tokio::net::UnixStream;
use tokio::sync::mpsc::{Sender, UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::config::MiriConfig;
use crate::ipc::{Command, IPCMessage, IPCMessageContainer, MiriAction, MiriGet};
use crate::layout::{Arrival, WorkspaceLayout};
use crate::miri_overrides::handle_override;
use crate::miri_socket::{MiriListener, MiriSocket};
use crate::niri_ipc_utils::{get_windows_on_focused_workspace, warn_if_version_mismatch};
use crate::niri_socket::NiriSocket;
use crate::service_state::{ServiceState, copy_event_state_to_layout};
trait CliRunner {
    fn run(
        &self,
        action_socket: &mut Socket,
        event_state: &EventStreamState,
        service_state: &mut ServiceState,
        reply: Option<UnboundedSender<String>>,
    );
}

impl CliRunner for Command {
    fn run(
        &self,
        action_socket: &mut Socket,
        event_state: &EventStreamState,
        service_state: &mut ServiceState,
        reply: Option<UnboundedSender<String>>,
    ) {
        match self {
            Command::Service { service_command: _ } => {}
            Command::Action { action } => action.run(action_socket, event_state, service_state, reply),
            Command::Get { get } => get.run(action_socket, event_state, service_state, reply),
            Command::Override { override_action } => {
                handle_override(override_action.clone(), action_socket, service_state)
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
    ) {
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
            return;
        };
        let Some(workspace_windows) = get_windows_on_focused_workspace(event_state) else {
            eprintln!("Could not get workspace windows");
            return;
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
        focused_workspace.force_mode(workspace_windows, action_socket, &service_state.config);
    }
}

impl CliRunner for MiriGet {
    fn run(
        &self,
        _action_socket: &mut Socket,
        _event_state: &EventStreamState,
        service_state: &mut ServiceState,
        reply: Option<UnboundedSender<String>>,
    ) {
        match self {
            MiriGet::FocusedWorkspaceMode { watch } => {
                println!("[GET]: FocusedWorkspaceMode");
                let mode = focused_mode(service_state);
                let Some(reply) = reply else {
                    eprintln!("Get command did not include a reply channel");
                    return;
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

fn handle_niri_event(
    event: Event,
    event_state: &mut EventStreamState,
    service_state: &mut ServiceState,
    action_socket: &mut Socket,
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
                eprintln!("Could not find workspace {} of window {}", window_workspace_id, window.id);
                return;
            };

            let Some(previous_workspace) = service_state.previous_layout.get_window_workspace(window.id) else {
                println!("[EVENT]: window opened");
                let previous_focused_window = service_state
                    .previous_layout
                    .workspaces
                    .get(&window_workspace_id)
                    .and_then(|workspace| workspace.get_focused_window());

                current_workspace.gain_window(
                    window,
                    Arrival::Opened,
                    &service_state.config,
                    action_socket,
                    previous_focused_window,
                );
                return;
            };

            println!("[EVENT]: window changed");

            if previous_workspace.id != current_workspace.id {
                println!("[EVENT]: window moved to new workspace");
                // get the state of the workspace the window left, but on the current state
                if let Some(left_workspace_current_state) =
                    service_state.current_layout.workspaces.get(&previous_workspace.id)
                {
                    left_workspace_current_state.lose_window(
                        Some(previous_workspace),
                        &service_state.config,
                        action_socket,
                    );
                }
                current_workspace.gain_window(window, Arrival::MovedIn, &service_state.config, action_socket, None);
                return;
            }

            // handle window switching from tiling->floating and floating->tiling
            if let Some(previous_window) = previous_workspace
                .windows
                .iter()
                .find(|previous_window| previous_window.id == window.id)
            {
                match (previous_window.is_floating, window.is_floating) {
                    (true, false) => current_workspace.gain_window(
                        window,
                        Arrival::Tiled,
                        &service_state.config,
                        action_socket,
                        previous_workspace.get_focused_window(),
                    ),
                    (false, true) => current_workspace.lose_window(
                        Some(previous_workspace),
                        &service_state.config,
                        action_socket,
                    ),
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
            if let Some(current_workspace) = service_state.current_layout.workspaces.get(&previous_workspace.id) {
                current_workspace.lose_window(Some(previous_workspace), &service_state.config, action_socket);
            }
        }
        niri_ipc::Event::WindowsChanged { windows: _ } => {
            println!("[EVENT]: windows changed");
        }
        _ => {}
    }
}

pub async fn main_service() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<MiriEvent>(64);
    let mut action_socket = Socket::connect().expect("Failed to connect to niri_ipc action socket");
    let mut event_state = EventStreamState::default();
    let config = MiriConfig::load();
    let mut service_state = ServiceState::new(config);

    warn_if_version_mismatch(&mut action_socket);

    tokio::spawn(run_cli_listener(tx.clone()));
    tokio::spawn(run_niri_event_listener(tx.clone()));

    while let Some(event) = rx.recv().await {
        match event {
            MiriEvent::CliCommand(command, reply) => {
                command.run(&mut action_socket, &event_state, &mut service_state, reply);
            }
            MiriEvent::NiriEvent(event) => {
                handle_niri_event(event, &mut event_state, &mut service_state, &mut action_socket)
            }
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
