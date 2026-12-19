use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

const PORT: u16 = 7878;
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const STATUS_INTERVAL: Duration = Duration::from_secs(3);
const MAX_PLAN_SIZE: usize = 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TailscaleStatus {
    pub checked: bool,
    pub running: bool,
    pub address: Option<String>,
    pub error: Option<String>,
}

#[derive(Default)]
struct Inner {
    tailscale: TailscaleStatus,
    listener_error: Option<String>,
    waiting: Option<TcpStream>,
    active: Option<TcpStream>,
    syncing: bool,
}

#[derive(Clone, Default)]
pub struct ServerState {
    inner: Arc<Mutex<Inner>>,
    pub games_lock: Arc<Mutex<()>>,
    tailscale_lock: Arc<Mutex<()>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StatusOutput {
    backend_state: String,
    #[serde(rename = "Self")]
    this_device: Option<DeviceStatus>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DeviceStatus {
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Vec<String>,
}

fn tailscale_executable() -> String {
    std::env::var("TAILSCALE").unwrap_or_else(|_| "tailscale".into())
}

fn command_error(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    match (stderr.trim(), stdout.trim()) {
        ("", "") => format!("command exited with {}", output.status),
        ("", stdout) => stdout.to_string(),
        (stderr, "") => stderr.to_string(),
        (stderr, stdout) => format!("{stderr}\n{stdout}"),
    }
}

fn status_output() -> io::Result<std::process::Output> {
    Command::new(tailscale_executable())
        .args(["status", "--json"])
        .output()
}

fn parse_status(data: &[u8]) -> Result<TailscaleStatus, String> {
    let status: StatusOutput = serde_json::from_slice(data).map_err(|e| e.to_string())?;
    if status.backend_state != "Running" {
        return Ok(TailscaleStatus {
            checked: true,
            ..Default::default()
        });
    }
    let address = status
        .this_device
        .into_iter()
        .flat_map(|device| device.tailscale_ips)
        .filter_map(|address| address.parse::<Ipv4Addr>().ok())
        .find(|address| !address.is_unspecified() && !address.is_loopback());
    match address {
        Some(address) => Ok(TailscaleStatus {
            checked: true,
            running: true,
            address: Some(address.to_string()),
            error: None,
        }),
        _ => Ok(TailscaleStatus {
            checked: true,
            running: false,
            address: None,
            error: Some("Tailscale is running but has no usable IPv4 address".into()),
        }),
    }
}

fn query_tailscale() -> TailscaleStatus {
    let result = status_output()
        .map_err(|e| format!("Could not check Tailscale: {e}"))
        .and_then(|output| {
            if output.status.success() {
                parse_status(&output.stdout)
            } else {
                // Tailscale may still provide structured status while stopped.
                parse_status(&output.stdout).or_else(|_| Err(command_error(&output)))
            }
        });
    result.unwrap_or_else(|error| TailscaleStatus {
        checked: true,
        error: Some(error),
        ..Default::default()
    })
}

fn emit(app: &AppHandle, event: &str, value: impl Serialize + Clone) {
    if let Err(error) = app.emit(event, value) {
        eprintln!("Failed to emit {event}: {error}");
    }
}

fn set_listener_error(
    app: &AppHandle,
    state: &ServerState,
    error: Option<String>,
) -> Result<(), String> {
    let mut inner = state.inner.lock().map_err(|e| e.to_string())?;
    if inner.listener_error != error {
        inner.listener_error = error.clone();
        emit(app, "syncer://server-error", error);
    }
    Ok(())
}

fn disconnect(app: &AppHandle, state: &ServerState) -> Result<(), String> {
    let mut inner = state.inner.lock().map_err(|e| e.to_string())?;
    let waiting = inner.waiting.take();
    let active = inner.active.take();
    let connected = waiting.is_some() || active.is_some();
    if connected {
        emit(app, "syncer://connection-status", false);
    }
    drop(inner);
    for stream in waiting.into_iter().chain(active) {
        if let Err(error) = stream.shutdown(Shutdown::Both) {
            eprintln!("Failed to close client connection: {error}");
        }
    }
    Ok(())
}

fn check_waiting_client(state: &ServerState, notify: impl FnOnce()) -> Result<(), String> {
    let mut inner = state.inner.lock().map_err(|e| e.to_string())?;
    let disconnected = match inner.waiting.as_ref() {
        Some(stream) => match stream.peek(&mut [0]) {
            Ok(0) => true,
            Ok(_) => {
                eprintln!("Client sent data before receiving a game plan");
                true
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
            Err(error) => {
                eprintln!("Client connection failed: {error}");
                true
            }
        },
        None => false,
    };
    if disconnected {
        inner.waiting.take();
        notify();
    }
    Ok(())
}

fn accept_client(
    state: &ServerState,
    listener: &TcpListener,
    notify: impl FnOnce(),
) -> Result<(), String> {
    match listener.accept() {
        Ok((stream, _)) => {
            stream.set_nonblocking(true).map_err(|e| e.to_string())?;
            let mut inner = state.inner.lock().map_err(|e| e.to_string())?;
            if inner.waiting.is_some() || inner.syncing {
                if let Err(error) = stream.shutdown(Shutdown::Both) {
                    eprintln!("Failed to close additional client connection: {error}");
                }
                return Ok(());
            }
            inner.waiting = Some(stream);
            notify();
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Err(error) => Err(format!("Accept failed: {error}")),
    }
}

pub fn start_monitor(app: AppHandle, state: ServerState) {
    thread::spawn(move || {
        if let Err(error) = monitor(&app, &state) {
            eprintln!("Connection monitor stopped: {error}");
            emit(&app, "syncer://server-error", Some(error));
            if let Err(error) = disconnect(&app, &state) {
                eprintln!("Failed to disconnect client: {error}");
            }
        }
    });
}

fn monitor(app: &AppHandle, state: &ServerState) -> Result<(), String> {
    let mut listener: Option<TcpListener> = None;
    let mut bound_address: Option<String> = None;
    let mut next_status = Instant::now();
    loop {
        if Instant::now() >= next_status {
            let status = query_tailscale();
            next_status = Instant::now() + STATUS_INTERVAL;
            {
                let mut inner = state.inner.lock().map_err(|e| e.to_string())?;
                if inner.tailscale != status {
                    inner.tailscale = status.clone();
                    drop(inner);
                    emit(app, "syncer://tailscale-status", status.clone());
                }
            }
            if status.address != bound_address {
                disconnect(app, state)?;
                listener = None;
                bound_address = None;
            }
            if let Some(address) = status.address.as_ref() {
                if listener.is_none() {
                    match TcpListener::bind((address.as_str(), PORT)) {
                        Ok(socket) => {
                            socket.set_nonblocking(true).map_err(|e| e.to_string())?;
                            listener = Some(socket);
                            bound_address = Some(address.clone());
                            set_listener_error(app, state, None)?;
                        }
                        Err(error) => set_listener_error(
                            app,
                            state,
                            Some(format!("Could not listen on {address}:{PORT}: {error}")),
                        )?,
                    }
                }
            } else {
                set_listener_error(app, state, None)?;
            }
        }
        if let Some(socket) = listener.as_ref() {
            check_waiting_client(state, || {
                emit(app, "syncer://connection-status", false);
            })?;
            if let Err(error) = accept_client(state, socket, || {
                emit(app, "syncer://connection-status", true);
            }) {
                set_listener_error(app, state, Some(error))?;
                disconnect(app, state)?;
                listener = None;
                bound_address = None;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub fn status(state: &ServerState) -> Result<TailscaleStatus, String> {
    Ok(state
        .inner
        .lock()
        .map_err(|e| e.to_string())?
        .tailscale
        .clone())
}

pub fn connected(state: &ServerState) -> Result<bool, String> {
    let inner = state.inner.lock().map_err(|e| e.to_string())?;
    if let Some(error) = &inner.listener_error {
        return Err(error.clone());
    }
    Ok(inner.waiting.is_some() || inner.active.is_some())
}

pub fn start_tailscale(state: &ServerState) -> Result<(), String> {
    let _guard = state.tailscale_lock.try_lock().map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    {
        let output = status_output().map_err(|e| format!("Could not check Tailscale: {e}"))?;
        if !output.status.success() && parse_status(&output.stdout).is_err() {
            let launch = Command::new("/usr/bin/open")
                .args(["-a", "Tailscale"])
                .output()
                .map_err(|e| format!("Could not open Tailscale: {e}"))?;
            if !launch.status.success() {
                return Err(format!(
                    "Could not open Tailscale: {}",
                    command_error(&launch)
                ));
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let output =
                    status_output().map_err(|e| format!("Could not check Tailscale: {e}"))?;
                if output.status.success() || parse_status(&output.stdout).is_ok() {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "Tailscale service did not start: {}",
                        command_error(&output)
                    ));
                }
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
    let output = Command::new(tailscale_executable())
        .args(["up", "--timeout=20s"])
        .output()
        .map_err(|e| format!("Could not start Tailscale: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "Could not start Tailscale: {}",
            command_error(&output)
        ))
    }
}

pub fn take_connection(state: &ServerState) -> Result<TcpStream, String> {
    let mut inner = state.inner.lock().map_err(|e| e.to_string())?;
    if inner.syncing {
        return Err("A sync is already running".into());
    }
    let stream = inner.waiting.take().ok_or("No Miyoo is connected")?;
    match stream.try_clone() {
        Ok(clone) => {
            inner.active = Some(clone);
            inner.syncing = true;
        }
        Err(error) => {
            inner.waiting = Some(stream);
            return Err(format!("Could not prepare client connection: {error}"));
        }
    }
    Ok(stream)
}

pub fn finish_connection(app: &AppHandle, state: &ServerState) {
    match state.inner.lock() {
        Ok(mut inner) => {
            let active = inner.active.take();
            inner.syncing = false;
            if active.is_some() {
                emit(app, "syncer://connection-status", false);
            }
        }
        Err(error) => eprintln!("Could not release client connection: {error}"),
    }
}

pub fn encode_plan(plan: &[(String, bool)]) -> Result<Vec<u8>, String> {
    let data = serde_json::to_vec(plan).map_err(|e| e.to_string())?;
    if data.len() > MAX_PLAN_SIZE {
        return Err("Game plan is too large".into());
    }
    Ok(data)
}

pub fn transfer(
    stream: &mut TcpStream,
    data: &[u8],
    paths: &[(bool, PathBuf)],
    temp_store: &Path,
) -> Result<(), String> {
    stream.set_nonblocking(false).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(&(data.len() as u32).to_be_bytes())
        .map_err(|e| e.to_string())?;
    stream.write_all(&data).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;
    for (client_sends, path) in paths {
        if *client_sends {
            syncer_client::transfer::receive_data(stream, path, temp_store)
        } else {
            syncer_client::transfer::send_data(stream, path)
        }
        .map_err(|e| format!("Transfer for {} failed: {e}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("syncer-server-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn parses_tailscale_status_and_requires_an_ipv4_address() {
        let running =
            br#"{"BackendState":"Running","Self":{"TailscaleIPs":["fd7a::1","100.90.80.70"]}}"#;
        let status = parse_status(running).unwrap();
        assert!(status.running);
        assert_eq!(status.address.as_deref(), Some("100.90.80.70"));
        let stopped = parse_status(br#"{"BackendState":"Stopped","Self":null}"#).unwrap();
        assert!(!stopped.running);
        assert!(stopped.error.is_none());
        let no_ipv4 =
            parse_status(br#"{"BackendState":"Running","Self":{"TailscaleIPs":["fd7a::1"]}}"#)
                .unwrap();
        assert!(!no_ipv4.running);
        assert!(no_ipv4.error.is_some());
        assert!(parse_status(b"invalid").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn starts_tailscale_only_when_requested() {
        use std::os::unix::fs::PermissionsExt;

        if std::env::var_os("SYNCER_FAKE_TAILSCALE_CHILD").is_some() {
            let status = query_tailscale();
            assert!(!status.running);
            let log = std::env::var_os("SYNCER_FAKE_TAILSCALE_LOG").unwrap();
            assert_eq!(fs::read_to_string(&log).unwrap().trim(), "status --json");
            start_tailscale(&ServerState::default()).unwrap();
            return;
        }

        let dir = TestDir::new();
        let executable = dir.0.join("tailscale");
        let log = dir.0.join("calls");
        fs::write(
            &executable,
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$SYNCER_FAKE_TAILSCALE_LOG"
if [ "$1" = "status" ]; then
  printf '%s\n' '{"BackendState":"Stopped","Self":null}'
  exit 0
fi
if [ "$1" = "up" ]; then exit 0; fi
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "network::tests::starts_tailscale_only_when_requested",
            ])
            .env("TAILSCALE", &executable)
            .env("SYNCER_FAKE_TAILSCALE_CHILD", "1")
            .env("SYNCER_FAKE_TAILSCALE_LOG", &log)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let calls = fs::read_to_string(log).unwrap();
        assert_eq!(
            calls.lines().filter(|line| line.starts_with("up ")).count(),
            1
        );
        assert!(calls.lines().any(|line| line == "up --timeout=20s"));
    }

    #[test]
    fn exchanges_game_plan_and_files_in_both_directions() {
        let dir = TestDir::new();
        let server_send = dir.0.join("server-send");
        let server_receive = dir.0.join("server-receive");
        let client_send = dir.0.join("client-send");
        let client_receive = dir.0.join("client-receive");
        fs::write(&server_send, vec![7; 5000]).unwrap();
        fs::write(&client_send, b"client save").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let temp = dir.0.join("server-temp");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let plan = vec![("upload".into(), true), ("download".into(), false)];
            let paths = vec![(true, server_receive.clone()), (false, server_send)];
            transfer(&mut stream, &encode_plan(&plan).unwrap(), &paths, &temp).unwrap();
            assert_eq!(fs::read(server_receive).unwrap(), b"client save");
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let mut header = [0; 4];
        client.read_exact(&mut header).unwrap();
        let mut data = vec![0; u32::from_be_bytes(header) as usize];
        client.read_exact(&mut data).unwrap();
        let plan: Vec<(String, bool)> = serde_json::from_slice(&data).unwrap();
        assert_eq!(
            plan,
            vec![("upload".into(), true), ("download".into(), false)]
        );
        syncer_client::transfer::send_data(&mut client, &client_send).unwrap();
        syncer_client::transfer::receive_data(
            &mut client,
            &client_receive,
            &dir.0.join("client-temp"),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(client_receive).unwrap(), vec![7; 5000]);
    }

    #[test]
    fn prevents_a_second_sync_while_a_connection_is_active() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let state = ServerState::default();
        state.inner.lock().unwrap().waiting = Some(stream);
        let _stream = take_connection(&state).unwrap();
        assert!(
            take_connection(&state)
                .unwrap_err()
                .contains("already running")
        );
        let mut inner = state.inner.lock().unwrap();
        inner.active.take();
        assert!(inner.syncing);
        drop(inner);
        assert!(
            take_connection(&state)
                .unwrap_err()
                .contains("already running")
        );
    }

    #[test]
    fn tracks_client_arrival_disconnect_and_rejects_an_extra_client() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let state = ServerState::default();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut accepted = false;
        accept_client(&state, &listener, || accepted = true).unwrap();
        assert!(accepted);
        assert!(connected(&state).unwrap());
        let _extra = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        accepted = false;
        accept_client(&state, &listener, || accepted = true).unwrap();
        assert!(!accepted);
        assert!(connected(&state).unwrap());
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut disconnected = false;
        while !disconnected {
            check_waiting_client(&state, || disconnected = true).unwrap();
            if disconnected {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "client disconnect was not detected"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!connected(&state).unwrap());
    }
}
