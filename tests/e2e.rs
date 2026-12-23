use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output as CmdOutput, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use niri_ipc::{
    Action, Event, LogicalOutput, Mode, Output, Request, Response, SizeChange, Transform, Window, WindowLayout,
    Workspace,
};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn miri_bin() -> PathBuf {
    if let Ok(path) = std::env::var("MIRI_BIN") {
        return PathBuf::from(path);
    }
    PathBuf::from(env!("CARGO_BIN_EXE_miri"))
}

struct TempEnv {
    root: PathBuf,
    home: PathBuf,
    runtime_dir: PathBuf,
    niri_socket: PathBuf,
}

impl TempEnv {
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("miri-e2e-{}-{}-{}", name, std::process::id(), id));
        let home = root.join("home");
        let runtime_dir = root.join("run");
        fs::create_dir_all(home.join(".config").join("miri")).expect("create config dir");
        fs::create_dir_all(&runtime_dir).expect("create runtime dir");
        let niri_socket = runtime_dir.join("niri.sock");
        Self {
            root,
            home,
            runtime_dir,
            niri_socket,
        }
    }

    fn write_config(&self, toml: &str) {
        let path = self.home.join(".config").join("miri").join("config.toml");
        fs::write(path, toml).expect("write config.toml");
    }

    fn miri_socket(&self) -> PathBuf {
        self.runtime_dir.join("miri.sock")
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(miri_bin());
        cmd.args(args)
            .env("HOME", &self.home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("NIRI_SOCKET", &self.niri_socket);
        cmd
    }

    fn run_cli(&self, args: &[&str]) -> CmdOutput {
        self.cmd(args).output().expect("execute miri CLI")
    }
}

impl Drop for TempEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct MockNiriState {
    outputs: HashMap<String, Output>,
    workspaces: Vec<Workspace>,
    windows: Vec<Window>,
    actions: Vec<Action>,
    event_clients: Vec<UnixStream>,
    event_stream_connected: bool,
    shutdown: bool,
}

impl MockNiriState {
    fn new() -> Self {
        Self {
            outputs: HashMap::new(),
            workspaces: Vec::new(),
            windows: Vec::new(),
            actions: Vec::new(),
            event_clients: Vec::new(),
            event_stream_connected: false,
            shutdown: false,
        }
    }

    /// Simulates niri's consume-or-expel and focus actions on the mock window list so miri's
    /// grid arranger observes real column transitions and converges cleanly.
    fn apply_action(&mut self, action: &Action) {
        self.actions.push(action.clone());
        match action {
            Action::ConsumeOrExpelWindowLeft { id: Some(target_id) } => {
                self.simulate_consume_or_expel(*target_id, true);
            }
            Action::ConsumeOrExpelWindowRight { id: Some(target_id) } => {
                self.simulate_consume_or_expel(*target_id, false);
            }
            Action::FocusWindow { id } => {
                let target_ws = self.windows.iter().find(|w| w.id == *id).and_then(|w| w.workspace_id);
                for w in &mut self.windows {
                    w.is_focused = w.id == *id;
                }
                if let Some(ws_id) = target_ws {
                    for ws in &mut self.workspaces {
                        ws.is_focused = ws.id == ws_id;
                    }
                }
            }
            _ => {}
        }
    }

    fn simulate_consume_or_expel(&mut self, target_id: u64, left: bool) {
        let Some(ws_id) = self
            .windows
            .iter()
            .find(|w| w.id == target_id && !w.is_floating)
            .and_then(|w| w.workspace_id)
        else {
            return;
        };

        let mut positioned: Vec<((usize, usize), u64)> = self
            .windows
            .iter()
            .filter(|w| w.workspace_id == Some(ws_id) && !w.is_floating)
            .filter_map(|w| w.layout.pos_in_scrolling_layout.map(|pos| (pos, w.id)))
            .collect();
        positioned.sort();

        let mut columns: Vec<Vec<u64>> = Vec::new();
        let mut last_col = None;
        for ((col, _), id) in positioned {
            if last_col != Some(col) {
                columns.push(Vec::new());
                last_col = Some(col);
            }
            columns.last_mut().expect("column").push(id);
        }

        let Some((col_idx, row_idx)) = columns
            .iter()
            .enumerate()
            .find_map(|(c, ids)| ids.iter().position(|id| *id == target_id).map(|r| (c, r)))
        else {
            return;
        };

        let alone = columns[col_idx].len() == 1;
        match (left, alone) {
            (true, true) if col_idx > 0 => {
                columns.remove(col_idx);
                columns[col_idx - 1].push(target_id);
            }
            (false, true) if col_idx + 1 < columns.len() => {
                columns.remove(col_idx);
                columns[col_idx].push(target_id);
            }
            (_, true) => {}
            (true, false) => {
                columns[col_idx].remove(row_idx);
                columns.insert(col_idx, vec![target_id]);
            }
            (false, false) => {
                columns[col_idx].remove(row_idx);
                columns.insert(col_idx + 1, vec![target_id]);
            }
        }

        for (c_idx, col) in columns.iter().enumerate() {
            for (r_idx, id) in col.iter().enumerate() {
                if let Some(win) = self.windows.iter_mut().find(|w| w.id == *id) {
                    win.layout.pos_in_scrolling_layout = Some((c_idx + 1, r_idx + 1));
                }
            }
        }
    }
}

struct MockNiriServer {
    socket_path: PathBuf,
    shared: Arc<(Mutex<MockNiriState>, Condvar)>,
    accept_thread: Option<thread::JoinHandle<()>>,
}

impl MockNiriServer {
    fn start(socket_path: &Path) -> Self {
        let _ = fs::remove_file(socket_path);
        let listener = UnixListener::bind(socket_path).expect("bind mock niri socket");
        let shared = Arc::new((Mutex::new(MockNiriState::new()), Condvar::new()));
        let accept_shared = Arc::clone(&shared);

        let accept_thread = thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else {
                    break;
                };
                {
                    let state = accept_shared.0.lock().expect("lock state");
                    if state.shutdown {
                        break;
                    }
                }
                let conn_shared = Arc::clone(&accept_shared);
                thread::spawn(move || handle_mock_client(stream, conn_shared));
            }
        });

        Self {
            socket_path: socket_path.to_path_buf(),
            shared,
            accept_thread: Some(accept_thread),
        }
    }

    fn set_outputs(&self, outputs: Vec<Output>) {
        let mut state = self.shared.0.lock().expect("lock");
        state.outputs = outputs.into_iter().map(|o| (o.name.clone(), o)).collect();
    }

    fn set_workspaces(&self, workspaces: Vec<Workspace>) {
        let mut state = self.shared.0.lock().expect("lock");
        state.workspaces = workspaces;
    }

    fn set_windows(&self, windows: Vec<Window>) {
        let mut state = self.shared.0.lock().expect("lock");
        state.windows = windows;
    }

    fn upsert_window(&self, window: Window) {
        let mut state = self.shared.0.lock().expect("lock");
        if window.is_focused {
            for w in &mut state.windows {
                w.is_focused = false;
            }
        }
        if let Some(existing) = state.windows.iter_mut().find(|w| w.id == window.id) {
            *existing = window;
        } else {
            state.windows.push(window);
        }
    }

    fn remove_window(&self, id: u64) {
        let mut state = self.shared.0.lock().expect("lock");
        state.windows.retain(|w| w.id != id);
    }

    fn emit_event(&self, event: &Event) {
        let line = format!("{}\n", serde_json::to_string(event).expect("serialize event"));
        let mut state = self.shared.0.lock().expect("lock");
        state
            .event_clients
            .retain_mut(|client| client.write_all(line.as_bytes()).is_ok() && client.flush().is_ok());
    }

    fn close_event_streams(&self) {
        let mut state = self.shared.0.lock().expect("lock");
        for client in state.event_clients.drain(..) {
            let _ = client.shutdown(std::net::Shutdown::Both);
        }
    }

    fn wait_for_event_stream(&self, timeout: Duration) {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().expect("lock");
        let deadline = Instant::now() + timeout;
        while !state.event_stream_connected {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for miri event stream connection"
            );
            let (guard, _) = cvar.wait_timeout(state, remaining).expect("condvar wait");
            state = guard;
        }
    }

    fn wait_for_actions<F>(&self, timeout: Duration, predicate: F) -> Vec<Action>
    where
        F: Fn(&[Action]) -> bool,
    {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().expect("lock");
        let deadline = Instant::now() + timeout;
        while !predicate(&state.actions) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for expected niri actions; observed: {:?}",
                state.actions
            );
            let (guard, _) = cvar.wait_timeout(state, remaining).expect("condvar wait");
            state = guard;
        }
        state.actions.clone()
    }

    fn clear_actions(&self) {
        let mut state = self.shared.0.lock().expect("lock");
        state.actions.clear();
    }

    fn window_columns(&self, workspace_id: u64) -> Vec<Vec<u64>> {
        let state = self.shared.0.lock().expect("lock");
        let mut positioned: Vec<((usize, usize), u64)> = state
            .windows
            .iter()
            .filter(|w| w.workspace_id == Some(workspace_id) && !w.is_floating)
            .filter_map(|w| w.layout.pos_in_scrolling_layout.map(|pos| (pos, w.id)))
            .collect();
        positioned.sort();
        let mut columns: Vec<Vec<u64>> = Vec::new();
        let mut last = None;
        for ((col, _), id) in positioned {
            if last != Some(col) {
                columns.push(Vec::new());
                last = Some(col);
            }
            columns.last_mut().expect("col").push(id);
        }
        columns
    }
}

impl Drop for MockNiriServer {
    fn drop(&mut self) {
        {
            let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            state.event_clients.clear();
        }
        // Wake blocking accept() loop.
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

fn handle_mock_client(mut stream: UnixStream, shared: Arc<(Mutex<MockNiriState>, Condvar)>) {
    let reader_stream = stream.try_clone().expect("clone stream");
    let mut reader = BufReader::new(reader_stream);
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(request) = serde_json::from_str::<Request>(line.trim()) else {
            continue;
        };

        if matches!(request, Request::EventStream) {
            let reply: Result<Response, String> = Ok(Response::Handled);
            let payload = format!("{}\n", serde_json::to_string(&reply).expect("serialize"));
            if stream.write_all(payload.as_bytes()).is_ok() && stream.flush().is_ok() {
                let (lock, cvar) = &*shared;
                let mut state = lock.lock().expect("lock");
                state.event_clients.push(stream);
                state.event_stream_connected = true;
                cvar.notify_all();
            }
            return;
        }

        let response: Result<Response, String> = {
            let (lock, cvar) = &*shared;
            let mut state = lock.lock().expect("lock");
            match request {
                Request::Version => Ok(Response::Version("26.04 (mock)".to_string())),
                Request::Outputs => Ok(Response::Outputs(state.outputs.clone())),
                Request::Workspaces => Ok(Response::Workspaces(state.workspaces.clone())),
                Request::Windows => Ok(Response::Windows(state.windows.clone())),
                Request::FocusedWindow => Ok(Response::FocusedWindow(
                    state.windows.iter().find(|w| w.is_focused).cloned(),
                )),
                Request::Action(action) => {
                    state.apply_action(&action);
                    cvar.notify_all();
                    Ok(Response::Handled)
                }
                _ => Ok(Response::Handled),
            }
        };

        let payload = format!("{}\n", serde_json::to_string(&response).expect("serialize"));
        if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
            break;
        }
    }
}

struct MiriServiceGuard {
    child: Child,
}

impl MiriServiceGuard {
    fn spawn(env: &TempEnv, server: &MockNiriServer) -> Self {
        let child = env
            .cmd(&["service", "start"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn miri service");
        server.wait_for_event_stream(Duration::from_secs(5));
        wait_until(Duration::from_secs(5), || env.miri_socket().exists());
        Self { child }
    }
}

impl Drop for MiriServiceGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_until<F>(timeout: Duration, mut condition: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while !condition() {
        assert!(Instant::now() < deadline, "condition timed out");
        thread::sleep(Duration::from_millis(10));
    }
}

fn make_output(
    name: &str,
    make: &str,
    model: &str,
    serial: Option<&str>,
    logical_size: (u32, u32),
    physical_mm: (u32, u32),
) -> Output {
    Output {
        name: name.to_string(),
        make: make.to_string(),
        model: model.to_string(),
        serial: serial.map(str::to_string),
        physical_size: Some(physical_mm),
        modes: vec![Mode {
            width: logical_size.0 as u16,
            height: logical_size.1 as u16,
            refresh_rate: 60_000,
            is_preferred: true,
        }],
        current_mode: Some(0),
        is_custom_mode: false,
        vrr_supported: false,
        vrr_enabled: false,
        logical: Some(LogicalOutput {
            x: 0,
            y: 0,
            width: logical_size.0,
            height: logical_size.1,
            scale: 1.0,
            transform: Transform::Normal,
        }),
    }
}

fn make_workspace(id: u64, idx: u8, output: &str, is_focused: bool) -> Workspace {
    Workspace {
        id,
        idx,
        name: None,
        output: Some(output.to_string()),
        is_urgent: false,
        is_active: is_focused,
        is_focused,
        active_window_id: None,
    }
}

fn make_window(id: u64, workspace_id: u64, pos: (usize, usize), is_focused: bool) -> Window {
    Window {
        id,
        title: Some(format!("win-{id}")),
        app_id: Some("test.app".to_string()),
        pid: Some(1000 + id as i32),
        workspace_id: Some(workspace_id),
        is_focused,
        is_floating: false,
        is_urgent: false,
        layout: WindowLayout {
            pos_in_scrolling_layout: Some(pos),
            tile_size: (500.0, 500.0),
            window_size: (500, 500),
            tile_pos_in_workspace_view: None,
            window_offset_in_tile: (0.0, 0.0),
        },
        focus_timestamp: None,
    }
}

fn query_mode(env: &TempEnv) -> String {
    let out = env.run_cli(&["get", "focused-workspace-mode"]);
    assert!(
        out.status.success(),
        "get focused-workspace-mode failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn wait_for_mode(env: &TempEnv, expected: &str) {
    wait_until(Duration::from_secs(5), || query_mode(env) == expected);
}

#[test]
fn smoke_cli_help_version_and_error_handling() {
    let env = TempEnv::new("smoke-cli");

    let help = env.run_cli(&["--help"]);
    assert!(help.status.success());
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(help_stdout.contains("service"));
    assert!(help_stdout.contains("action"));
    assert!(help_stdout.contains("get"));
    assert!(help_stdout.contains("override"));

    let version = env.run_cli(&["--version"]);
    assert!(version.status.success());
    let version_stdout = String::from_utf8_lossy(&version.stdout);
    assert!(
        version_stdout.trim().starts_with("miri "),
        "unexpected --version output: {version_stdout:?}"
    );

    let invalid = env.run_cli(&["does-not-exist"]);
    assert!(!invalid.status.success());

    // Without a running service, `get` exits non-zero cleanly without needing NIRI_SOCKET.
    let no_service = env.run_cli(&["get", "focused-workspace-mode"]);
    assert!(!no_service.status.success());
}

#[test]
fn smoke_service_lifecycle_mode_queries_and_eof_exit() {
    let env = TempEnv::new("smoke-lifecycle");
    env.write_config(
        r#"
[global]
default_workspace_mode = "grid"
mode_cycle = ["grid", "scroll", "master"]
"#,
    );

    let server = MockNiriServer::start(&env.niri_socket);
    let workspaces = vec![
        make_workspace(1, 1, "eDP-1", true),
        make_workspace(2, 2, "eDP-1", false),
    ];
    server.set_workspaces(workspaces.clone());

    let mut service = MiriServiceGuard::spawn(&env, &server);

    server.emit_event(&Event::WorkspacesChanged { workspaces });
    server.emit_event(&Event::WindowsChanged { windows: vec![] });

    wait_for_mode(&env, "grid");

    // Cycle grid -> scroll -> master
    assert!(
        env.run_cli(&["action", "cycle-focused-workspace-mode"])
            .status
            .success()
    );
    wait_for_mode(&env, "scroll");

    assert!(
        env.run_cli(&["action", "cycle-focused-workspace-mode"])
            .status
            .success()
    );
    wait_for_mode(&env, "master");

    // Explicit mode set persists across subsequent workspace events.
    assert!(
        env.run_cli(&["action", "set-focused-workspace-mode", "grid"])
            .status
            .success()
    );
    wait_for_mode(&env, "grid");
    server.emit_event(&Event::WindowLayoutsChanged { changes: vec![] });
    assert_eq!(query_mode(&env), "grid");

    // Closing niri's event stream must make miri exit instead of spinning.
    server.close_event_streams();
    wait_until(Duration::from_secs(5), || {
        service.child.try_wait().expect("try_wait").is_some()
    });
    let status = service.child.wait().expect("wait");
    assert_eq!(status.code(), Some(1));
}

#[test]
fn e2e_watch_mode_streams_live_changes() {
    let env = TempEnv::new("watch");
    env.write_config(
        r#"
[global]
default_workspace_mode = "grid"
mode_cycle = ["grid", "scroll"]
"#,
    );

    let server = MockNiriServer::start(&env.niri_socket);
    let workspaces = vec![
        make_workspace(1, 1, "eDP-1", true),
        make_workspace(2, 2, "eDP-1", false),
    ];
    server.set_workspaces(workspaces.clone());
    let _service = MiriServiceGuard::spawn(&env, &server);

    server.emit_event(&Event::WorkspacesChanged { workspaces });
    server.emit_event(&Event::WindowsChanged { windows: vec![] });
    wait_for_mode(&env, "grid");

    let mut watcher = env
        .cmd(&["get", "focused-workspace-mode", "--watch"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn watcher");

    let stdout = watcher.stdout.take().expect("watcher stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    let reader_thread = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            let _ = tx.send(line.trim().to_string());
            line.clear();
        }
    });

    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).expect("initial mode"), "grid");

    assert!(
        env.run_cli(&["action", "cycle-focused-workspace-mode"])
            .status
            .success()
    );
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).expect("cycled mode"), "scroll");

    // Switching focus to workspace 2 (still in default grid mode) emits "grid".
    let ws2_focused = vec![
        make_workspace(1, 1, "eDP-1", false),
        make_workspace(2, 2, "eDP-1", true),
    ];
    server.set_workspaces(ws2_focused.clone());
    server.emit_event(&Event::WorkspacesChanged {
        workspaces: ws2_focused,
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).expect("workspace switch mode"),
        "grid"
    );

    let _ = watcher.kill();
    let _ = watcher.wait();
    let _ = reader_thread.join();
}

#[test]
fn e2e_grid_hardware_id_and_size_rules() {
    let env = TempEnv::new("output-rules");
    env.write_config(
        r#"
[global]
default_workspace_mode = "grid"

[grid]
max_rows = 2
max_columns = 3
fill = "columns"

[[grid.output_rules]]
output = "Acer Technologies XB323U TKWEE0018521"
max_columns = 4

[[grid.output_rules]]
max_width = 1920
max_diagonal = 16.0
max_columns = 2
"#,
    );

    let server = MockNiriServer::start(&env.niri_socket);
    // Acer monitor is plugged into DP-9 (a different port than DP-7); must still match by EDID.
    server.set_outputs(vec![
        make_output(
            "DP-9",
            "Acer Technologies",
            "XB323U",
            Some("TKWEE0018521"),
            (2560, 1440),
            (710, 400),
        ),
        make_output(
            "eDP-1",
            "Lenovo Group Limited",
            "0x403A",
            None,
            (1920, 1200),
            (300, 190),
        ),
    ]);

    let workspaces = vec![make_workspace(1, 1, "eDP-1", true), make_workspace(2, 1, "DP-9", false)];
    server.set_workspaces(workspaces.clone());
    let _service = MiriServiceGuard::spawn(&env, &server);

    server.emit_event(&Event::WorkspacesChanged { workspaces });
    server.emit_event(&Event::WindowsChanged { windows: vec![] });
    wait_for_mode(&env, "grid");

    // 1. Open 3 windows on eDP-1 (matched by max_width=1920 & max_diagonal=16.0 -> max_columns=2):
    //    target columns with fill="columns" are [[10, 12], [11]] at 50% width each.
    for (i, id) in [10u64, 11, 12].into_iter().enumerate() {
        let win = make_window(id, 1, (i + 1, 1), true);
        server.upsert_window(win.clone());
        server.emit_event(&Event::WindowOpenedOrChanged { window: win });
        server.wait_for_actions(Duration::from_secs(5), |actions| {
            actions
                .iter()
                .any(|a| matches!(a, Action::ResetWindowHeight { id: Some(wid) } if *wid == id))
        });
    }

    assert_eq!(server.window_columns(1), vec![vec![10, 12], vec![11]]);

    // 2. Open 4 windows on DP-9 (matched by EDID serial -> max_columns=4):
    //    all 4 sit side by side in 4 columns at 25% width each.
    for (i, id) in [20u64, 21, 22, 23].into_iter().enumerate() {
        server.clear_actions();
        let win = make_window(id, 2, (i + 1, 1), false);
        server.upsert_window(win.clone());
        server.emit_event(&Event::WindowOpenedOrChanged { window: win });
        server.wait_for_actions(Duration::from_secs(5), |actions| {
            actions
                .iter()
                .any(|a| matches!(a, Action::ResetWindowHeight { id: Some(wid) } if *wid == id))
        });
    }

    let actions = server.wait_for_actions(Duration::from_secs(5), |actions| {
        [20u64, 21, 22, 23].iter().all(|wid| {
            actions.iter().any(|a| {
                matches!(
                    a,
                    Action::SetWindowWidth {
                        id: Some(id),
                        change: SizeChange::SetProportion(p),
                    } if id == wid && (*p - 25.0).abs() < 0.01
                )
            })
        })
    });
    assert!(!actions.is_empty());
    assert_eq!(server.window_columns(2), vec![vec![20], vec![21], vec![22], vec![23]]);
}

#[test]
fn e2e_reload_config_updates_running_daemon() {
    let env = TempEnv::new("reload-config");
    env.write_config(
        r#"
[global]
default_workspace_mode = "grid"
mode_cycle = ["grid", "scroll"]
"#,
    );

    let server = MockNiriServer::start(&env.niri_socket);
    let workspaces = vec![make_workspace(1, 1, "eDP-1", true)];
    server.set_workspaces(workspaces.clone());
    let _service = MiriServiceGuard::spawn(&env, &server);

    server.emit_event(&Event::WorkspacesChanged { workspaces });
    server.emit_event(&Event::WindowsChanged { windows: vec![] });
    wait_for_mode(&env, "grid");

    // Update mode_cycle on disk and reload without restarting the daemon.
    env.write_config(
        r#"
[global]
default_workspace_mode = "grid"
mode_cycle = ["grid", "master"]
"#,
    );
    let reload = env.run_cli(&["action", "reload-config"]);
    assert!(
        reload.status.success(),
        "reload-config failed: {}",
        String::from_utf8_lossy(&reload.stderr)
    );

    assert!(
        env.run_cli(&["action", "cycle-focused-workspace-mode"])
            .status
            .success()
    );
    wait_for_mode(&env, "master");
}

#[test]
fn e2e_override_passthrough_and_grid_unfocused_move() {
    let env = TempEnv::new("override");
    env.write_config(
        r#"
[global]
default_workspace_mode = "grid"
"#,
    );

    let server = MockNiriServer::start(&env.niri_socket);

    // 1. With no miri service running, overrides pass straight through to niri.
    let passthrough = env.run_cli(&["override", "move-column-left"]);
    assert!(passthrough.status.success());
    server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions.iter().any(|a| matches!(a, Action::MoveColumnLeft {}))
    });

    // 2. With miri running in Grid mode, workspace moves go unfocused so miri can arrange first.
    server.clear_actions();
    let workspaces = vec![
        make_workspace(1, 1, "eDP-1", true),
        make_workspace(2, 2, "eDP-1", false),
    ];
    let win = make_window(42, 1, (1, 1), true);
    server.set_workspaces(workspaces.clone());
    server.set_windows(vec![win.clone()]);
    let _service = MiriServiceGuard::spawn(&env, &server);

    server.emit_event(&Event::WorkspacesChanged { workspaces });
    server.emit_event(&Event::WindowsChanged { windows: vec![] });
    wait_for_mode(&env, "grid");

    server.emit_event(&Event::WindowOpenedOrChanged { window: win });
    server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions
            .iter()
            .any(|a| matches!(a, Action::ResetWindowHeight { id: Some(42) }))
    });
    server.clear_actions();

    let move_down = env.run_cli(&["override", "move-column-to-workspace-down"]);
    assert!(move_down.status.success());
    server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions
            .iter()
            .any(|a| matches!(a, Action::MoveWindowToWorkspaceDown { focus: false }))
    });
}

#[test]
fn e2e_master_layout_gain_and_lose_window() {
    let env = TempEnv::new("master");
    env.write_config(
        r#"
[global]
default_workspace_mode = "master"

[master]
column_width_percentage = 60.0
maximize_single_window = true
"#,
    );

    let server = MockNiriServer::start(&env.niri_socket);
    let workspaces = vec![make_workspace(1, 1, "eDP-1", true)];
    server.set_workspaces(workspaces.clone());
    let _service = MiriServiceGuard::spawn(&env, &server);

    server.emit_event(&Event::WorkspacesChanged { workspaces });
    server.emit_event(&Event::WindowsChanged { windows: vec![] });
    wait_for_mode(&env, "master");

    // First window maximizes to 100%.
    let win1 = make_window(1, 1, (1, 1), true);
    server.upsert_window(win1.clone());
    server.emit_event(&Event::WindowOpenedOrChanged { window: win1 });
    server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions.iter().any(|a| {
            matches!(
                a,
                Action::SetWindowWidth {
                    id: Some(1),
                    change: SizeChange::SetProportion(p),
                } if (*p - 100.0).abs() < 0.01
            )
        })
    });

    // Second window splits 60/40.
    server.clear_actions();
    let win2 = make_window(2, 1, (2, 1), true);
    server.upsert_window(win2.clone());
    server.emit_event(&Event::WindowOpenedOrChanged { window: win2 });
    let actions = server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions.iter().any(|a| {
            matches!(
                a,
                Action::SetWindowWidth {
                    id: Some(1),
                    change: SizeChange::SetProportion(p),
                } if (*p - 60.0).abs() < 0.01
            )
        })
    });
    assert!(actions.iter().any(|a| {
        matches!(
            a,
            Action::SetWindowWidth {
                id: Some(2),
                change: SizeChange::SetProportion(p),
            } if (*p - 40.0).abs() < 0.01
        )
    }));

    // Closing window 2 maximizes window 1 back to 100%.
    server.clear_actions();
    server.remove_window(2);
    server.emit_event(&Event::WindowClosed { id: 2 });
    server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions.iter().any(|a| {
            matches!(
                a,
                Action::SetWindowWidth {
                    id: Some(1),
                    change: SizeChange::SetProportion(p),
                } if (*p - 100.0).abs() < 0.01
            )
        })
    });
}

#[test]
fn e2e_snake_2x2_close_third_window_moves_fourth_right_and_scrolls_back_immediately() {
    let env = TempEnv::new("snake-close");
    env.write_config(
        r#"
[global]
default_workspace_mode = "grid"

[grid]
max_rows = 2
max_columns = 2
fill = "snake"
"#,
    );

    let server = MockNiriServer::start(&env.niri_socket);
    server.set_outputs(vec![make_output(
        "DP-7",
        "Acer Technologies",
        "XB323U",
        Some("TKWEE0018521"),
        (2560, 1440),
        (710, 400),
    )]);
    let workspaces = vec![make_workspace(1, 1, "DP-7", true)];
    server.set_workspaces(workspaces.clone());

    let mut w1 = make_window(1, 1, (1, 1), false);
    w1.layout.tile_size = (1270.0, 696.0);
    let mut w4 = make_window(4, 1, (1, 2), false);
    w4.layout.tile_size = (1270.0, 696.0);
    let mut w2 = make_window(2, 1, (2, 1), false);
    w2.layout.tile_size = (1270.0, 696.0);
    let mut w3 = make_window(3, 1, (2, 2), true);
    w3.layout.tile_size = (1270.0, 696.0);

    let initial_windows = vec![w1.clone(), w4.clone(), w2.clone(), w3.clone()];
    server.set_windows(initial_windows.clone());

    let _service = MiriServiceGuard::spawn(&env, &server);
    server.emit_event(&Event::WorkspacesChanged { workspaces });
    server.emit_event(&Event::WindowsChanged {
        windows: initial_windows,
    });
    // Existing windows start in scroll; switch workspace 1 to grid cleanly.
    wait_for_mode(&env, "scroll");
    assert!(
        env.run_cli(&["action", "set-focused-workspace-mode", "grid"])
            .status
            .success()
    );
    wait_for_mode(&env, "grid");

    // Close window 3 (bottom-right) and move focus to window 2 (column 2):
    // window 4 (bottom-left) must slide into slot 3 (bottom-right) in 2 right-moves,
    // and immediate scroll-back (FocusWindow(1) -> FocusWindow(2)) fires without waiting 350ms.
    server.clear_actions();
    server.remove_window(3);
    w2.is_focused = true;
    server.upsert_window(w2.clone());
    let start = Instant::now();
    server.emit_event(&Event::WindowClosed { id: 3 });

    let actions = server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions
            .windows(2)
            .any(|pair| matches!(pair, [Action::FocusWindow { id: 1 }, Action::FocusWindow { id: 2 }]))
    });
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(200),
        "expected immediate scroll-back when columns already fit, took {:?}",
        elapsed
    );
    assert_eq!(server.window_columns(1), vec![vec![1], vec![2, 4]]);
    let consume_actions: Vec<(&str, Option<u64>)> = actions
        .iter()
        .filter_map(|a| match a {
            Action::ConsumeOrExpelWindowLeft { id } => Some(("left", *id)),
            Action::ConsumeOrExpelWindowRight { id } => Some(("right", *id)),
            _ => None,
        })
        .collect();
    assert_eq!(consume_actions, vec![("right", Some(4)), ("right", Some(4))]);
}

#[test]
fn e2e_scroll_back_fires_on_resize_event_before_timeout() {
    let env = TempEnv::new("scroll-resize-event");
    env.write_config(
        r#"
[global]
default_workspace_mode = "grid"

[grid]
max_rows = 2
max_columns = 3
fill = "columns"
"#,
    );

    let server = MockNiriServer::start(&env.niri_socket);
    server.set_outputs(vec![make_output(
        "DP-7",
        "Acer Technologies",
        "XB323U",
        Some("TKWEE0018521"),
        (2560, 1440),
        (710, 400),
    )]);
    let workspaces = vec![make_workspace(1, 1, "DP-7", true)];
    server.set_workspaces(workspaces.clone());

    let _service = MiriServiceGuard::spawn(&env, &server);
    server.emit_event(&Event::WorkspacesChanged { workspaces });
    server.emit_event(&Event::WindowsChanged { windows: vec![] });
    wait_for_mode(&env, "grid");

    // Open windows 1 and 2 at 50% width (1270px each). Window 2 fits immediately (2540 <= 2560),
    // so wait for its immediate scroll-back to finish before testing window 3.
    let mut w1 = make_window(1, 1, (1, 1), false);
    w1.layout.tile_size = (1270.0, 1396.0);
    server.upsert_window(w1.clone());
    server.emit_event(&Event::WindowOpenedOrChanged { window: w1 });
    server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions
            .iter()
            .any(|a| matches!(a, Action::ResetWindowHeight { id: Some(1) }))
    });

    let mut w2 = make_window(2, 1, (2, 1), true);
    w2.layout.tile_size = (1270.0, 1396.0);
    server.upsert_window(w2.clone());
    server.emit_event(&Event::WindowOpenedOrChanged { window: w2 });
    server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions
            .windows(2)
            .any(|pair| matches!(pair, [Action::FocusWindow { id: 1 }, Action::FocusWindow { id: 2 }]))
    });

    // Open window 3 at old 50% width (3 * 1270 = 3810 > 2560): scroll-back waits for resize commit.
    server.clear_actions();
    let mut w3 = make_window(3, 1, (3, 1), true);
    w3.layout.tile_size = (1270.0, 1396.0);
    server.upsert_window(w3.clone());
    server.emit_event(&Event::WindowOpenedOrChanged { window: w3.clone() });
    let arrange_actions = server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions
            .iter()
            .any(|a| matches!(a, Action::ResetWindowHeight { id: Some(3) }))
    });
    assert!(
        !arrange_actions
            .iter()
            .any(|a| matches!(a, Action::FocusWindow { id: 1 })),
        "scroll-back must wait while columns still exceed output width"
    );

    // Clients commit their new 33.3% widths (845px each -> 2535 <= 2560): scroll-back fires immediately.
    let mut shrunk_changes = Vec::new();
    for (col, id) in [(1, 1u64), (2, 2), (3, 3)] {
        let mut w = make_window(id, 1, (col, 1), id == 3);
        w.layout.tile_size = (845.0, 1396.0);
        server.upsert_window(w.clone());
        shrunk_changes.push((id, w.layout));
    }
    let start = Instant::now();
    server.emit_event(&Event::WindowLayoutsChanged {
        changes: shrunk_changes,
    });
    server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions
            .windows(2)
            .any(|pair| matches!(pair, [Action::FocusWindow { id: 1 }, Action::FocusWindow { id: 3 }]))
    });
    assert!(
        start.elapsed() < Duration::from_millis(200),
        "scroll-back should fire right on WindowLayoutsChanged instead of waiting 350ms"
    );
}

#[test]
fn e2e_next_workspace_overflow_moves_unfocused_then_focuses_after_arrange() {
    let env = TempEnv::new("next-ws-unfocused");
    env.write_config(
        r#"
[global]
default_workspace_mode = "grid"

[grid]
max_rows = 1
max_columns = 2
when_full = "next-workspace"
"#,
    );

    let server = MockNiriServer::start(&env.niri_socket);
    let workspaces = vec![
        make_workspace(1, 1, "eDP-1", true),
        make_workspace(2, 2, "eDP-1", false),
    ];
    server.set_workspaces(workspaces.clone());

    let _service = MiriServiceGuard::spawn(&env, &server);
    server.emit_event(&Event::WorkspacesChanged { workspaces });
    server.emit_event(&Event::WindowsChanged { windows: vec![] });
    wait_for_mode(&env, "grid");

    // Fill workspace 1 to capacity (2 windows).
    for (col, id) in [(1, 10u64), (2, 11)] {
        let w = make_window(id, 1, (col, 1), id == 11);
        server.upsert_window(w.clone());
        server.emit_event(&Event::WindowOpenedOrChanged { window: w });
        server.wait_for_actions(Duration::from_secs(5), |actions| {
            actions
                .iter()
                .any(|a| matches!(a, Action::ResetWindowHeight { id: Some(wid) } if *wid == id))
        });
    }

    // Opening window 12 overflows to workspace 2 with focus: false.
    server.clear_actions();
    let w12_ws1 = make_window(12, 1, (3, 1), true);
    server.upsert_window(w12_ws1.clone());
    server.emit_event(&Event::WindowOpenedOrChanged { window: w12_ws1 });
    server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions.iter().any(|a| {
            matches!(
                a,
                Action::MoveWindowToWorkspace {
                    window_id: Some(12),
                    reference: niri_ipc::WorkspaceReferenceArg::Id(2),
                    focus: false,
                }
            )
        })
    });

    // Window 12 lands on workspace 2 while focus is still on workspace 1 (window 11):
    // miri arranges workspace 2 first, then focuses window 12.
    server.clear_actions();
    let w11_focused = make_window(11, 1, (2, 1), true);
    server.upsert_window(w11_focused);
    let w12_ws2 = make_window(12, 2, (1, 1), false);
    server.upsert_window(w12_ws2.clone());
    server.emit_event(&Event::WindowOpenedOrChanged { window: w12_ws2 });
    let actions = server.wait_for_actions(Duration::from_secs(5), |actions| {
        actions.iter().any(|a| matches!(a, Action::FocusWindow { id: 12 }))
    });
    let reset_pos = actions
        .iter()
        .position(|a| matches!(a, Action::ResetWindowHeight { id: Some(12) }))
        .expect("target workspace arranged before focus");
    let focus_pos = actions
        .iter()
        .position(|a| matches!(a, Action::FocusWindow { id: 12 }))
        .expect("moved window focused after arrange");
    assert!(reset_pos < focus_pos);
}
