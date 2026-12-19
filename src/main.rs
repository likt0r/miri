use clap::Parser;
use miri::{
    ipc::{
        Args, Command, MiriAction, MiriGet, MiriOverride, MiriServiceCommand, query_miri_service,
        send_command_to_miri_service,
    },
    miri_overrides,
    service::main_service,
};
use niri_ipc::socket::Socket;
use std::io::{BufRead, BufReader, Write};

trait CliRunner {
    async fn run(&self, niri_ipc: Socket);
}

async fn query_miri_get(get: &MiriGet) {
    let stream = match query_miri_service(Command::Get { get: get.clone() }) {
        Ok(stream) => stream,
        Err(_) => {
            eprintln!("miri service is not running");
            std::process::exit(1);
        }
    };

    let mut reader = BufReader::new(stream);
    let mut stdout = std::io::stdout();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Err(e) = stdout.write_all(line.as_bytes()) {
                    eprintln!("Failed to write to stdout: {}", e);
                    break;
                }
                let _ = stdout.flush();
            }
            Err(e) => {
                eprintln!("Failed to read from miri service: {}", e);
                break;
            }
        }
    }
}

impl CliRunner for MiriAction {
    async fn run(&self, mut _niri_ipc: Socket) {
        match self {
            MiriAction::CycleFocusedWorkspaceMode => {
                if let Err(e) = send_command_to_miri_service(Command::Action {
                    action: MiriAction::CycleFocusedWorkspaceMode,
                }) {
                    eprintln!("Failed to send action to miri service: {:?}", e);
                }
            }
            MiriAction::SetFocusedWorkspaceMode { mode: _ } => {
                if let Err(e) = send_command_to_miri_service(Command::Action { action: self.clone() }) {
                    eprintln!("Failed to send action to miri service: {:?}", e);
                }
            }
            MiriAction::ReloadConfig => {
                if send_command_to_miri_service(Command::Action { action: self.clone() }).is_err() {
                    eprintln!("miri service is not running, nothing to reload");
                    std::process::exit(1);
                }
            }
        }
    }
}

impl CliRunner for MiriGet {
    async fn run(&self, mut _niri_ipc: Socket) {
        query_miri_get(self).await;
    }
}

impl CliRunner for MiriOverride {
    async fn run(&self, mut niri_ipc: Socket) {
        match send_command_to_miri_service(Command::Override {
            override_action: self.clone(),
        }) {
            Ok(()) => {}
            Err(_) => {
                miri_overrides::scroll_passthrough(self.clone(), &mut niri_ipc);
            }
        }
    }
}

impl CliRunner for Command {
    async fn run(&self, niri_ipc: Socket) {
        match self {
            Command::Service { service_command } => match service_command {
                MiriServiceCommand::Start => main_service().await,
            },
            Command::Action { action } => action.run(niri_ipc).await,
            Command::Get { get } => get.run(niri_ipc).await,
            Command::Override { override_action } => override_action.run(niri_ipc).await,
        }
    }
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    if let Command::Get { get } = &args.command {
        query_miri_get(get).await;
        return;
    }
    let niri_ipc_socket =
        Socket::connect().expect("Failed to connect to niri ipc. Make sure you're using this inside a niri session");
    args.command.run(niri_ipc_socket).await;
}
