use crate::history::{self, Conflict, History, LastSync, find_conflict};
use serde::{Deserialize, Serialize};
use std::io;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use syncer_client::command;
use syncer_client::protocol::{self, GamePlan, Message};
use syncer_client::session::{self, Heartbeat, Job, KEEP_ALIVE_INTERVAL, Report};
use syncer_client::transfer::{BackupStore, DataSource};
use tauri::{AppHandle, Emitter};

const PORT: u16 = 7878;
pub const IO_TIMEOUT: Duration = Duration::from_secs(15);
const STATUS_INTERVAL: Duration = Duration::from_secs(3);
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
/// Failed checks in a row before Tailscale is treated as disconnected.
const MAX_STATUS_FAILURES: u32 = 5;
const TAILSCALE_START_TIMEOUT: Duration = Duration::from_secs(30);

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
    cancelled: bool,
}

#[derive(Clone, Default)]
pub struct ServerState {
    inner: Arc<Mutex<Inner>>,
    pub games_lock: Arc<Mutex<()>>,
    tailscale_lock: Arc<Mutex<()>>,
    approval: Arc<Mutex<Option<Sender<Vec<String>>>>>,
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

fn status_output() -> Result<Output, String> {
    command::run(
        &tailscale_executable(),
        &["status", "--json"],
        STATUS_TIMEOUT,
    )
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
                parse_status(&output.stdout).or_else(|_| Err(command::output_text(&output)))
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
        if let Err(error) = session::close(&stream) {
            eprintln!("Failed to close client connection: {error}");
        }
    }
    Ok(())
}

/// Check the waiting client. `ping` also tells it that the laptop is still there, which
/// makes the system notice a device that has lost its network.
fn check_waiting_client(
    state: &ServerState,
    ping: bool,
    notify: impl FnOnce(),
) -> Result<(), String> {
    let mut inner = state.inner.lock().map_err(|e| e.to_string())?;
    let Some(stream) = inner.waiting.as_mut() else {
        return Ok(());
    };
    let connected = match stream.peek(&mut [0]) {
        Ok(0) => false,
        Ok(_) => {
            eprintln!("Client sent data before receiving a game plan");
            false
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            let result = if ping {
                protocol::write_message(stream, &Message::KeepAlive)
            } else {
                Ok(())
            };
            if let Err(error) = &result {
                eprintln!("Client stopped responding: {error}");
            }
            result.is_ok()
        }
        Err(error) => {
            eprintln!("Client connection failed: {error}");
            false
        }
    };
    if !connected {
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
        Ok((stream, address)) => {
            stream.set_nonblocking(true).map_err(|e| e.to_string())?;
            let mut inner = state.inner.lock().map_err(|e| e.to_string())?;
            // The same device connecting again means that it lost its old connection.
            let taken = inner.waiting.as_ref().is_some_and(|waiting| {
                waiting
                    .peer_addr()
                    .is_ok_and(|waiting| waiting.ip() != address.ip())
            });
            if taken || inner.syncing {
                if let Err(error) = session::close(&stream) {
                    eprintln!("Failed to close additional client connection: {error}");
                }
                return Ok(());
            }
            inner.waiting = Some(stream);
            notify();
            Ok(())
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::Interrupted
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(format!("Accept failed: {error}")),
    }
}

/// Ignore a few failed checks in a row, so that one of them does not stop a sync.
fn settle_status(
    current: &TailscaleStatus,
    new: TailscaleStatus,
    failures: &mut u32,
) -> TailscaleStatus {
    if new.error.is_none() {
        *failures = 0;
        return new;
    }
    *failures += 1;
    if current.running && *failures < MAX_STATUS_FAILURES {
        current.clone()
    } else {
        new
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
    // Checked on another thread, so that a slow check does not hold up the client.
    let (sender, statuses) = mpsc::channel();
    thread::spawn(move || {
        while sender.send(query_tailscale()).is_ok() {
            thread::sleep(STATUS_INTERVAL);
        }
    });
    let mut listener: Option<TcpListener> = None;
    let mut status = TailscaleStatus::default();
    let mut failures = 0;
    let mut next_ping = Instant::now();
    loop {
        if let Ok(new) = statuses.try_recv() {
            let new = settle_status(&status, new, &mut failures);
            if new != status {
                if new.address != status.address {
                    disconnect(app, state)?;
                    listener = None;
                }
                status = new;
                state.inner.lock().map_err(|e| e.to_string())?.tailscale = status.clone();
                emit(app, "syncer://tailscale-status", status.clone());
            }
            match status.address.as_ref() {
                Some(address) if listener.is_none() => {
                    let bound = TcpListener::bind((address.as_str(), PORT))
                        .and_then(|socket| socket.set_nonblocking(true).map(|()| socket));
                    match bound {
                        Ok(socket) => {
                            listener = Some(socket);
                            set_listener_error(app, state, None)?;
                        }
                        Err(error) => set_listener_error(
                            app,
                            state,
                            Some(format!("Could not listen on {address}:{PORT}: {error}")),
                        )?,
                    }
                }
                Some(_) => {}
                None => set_listener_error(app, state, None)?,
            }
        }
        let ping = Instant::now() >= next_ping;
        if ping {
            next_ping = Instant::now() + KEEP_ALIVE_INTERVAL;
        }
        check_waiting_client(state, ping, || {
            emit(app, "syncer://connection-status", false);
        })?;
        if let Some(socket) = listener.as_ref() {
            let accepted = accept_client(state, socket, || {
                emit(app, "syncer://connection-status", true);
            });
            if let Err(error) = accepted {
                // Listen again after the next status check, leaving any sync running.
                set_listener_error(app, state, Some(error))?;
                listener = None;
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

fn run_tailscale_up(executable: &str, timeout: Duration) -> Result<Output, String> {
    command::run(executable, &["up"], timeout)
        .map_err(|e| format!("Could not start Tailscale: {e}"))
}

pub fn start_tailscale(state: &ServerState) -> Result<(), String> {
    let _guard = state.tailscale_lock.try_lock().map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    {
        let output = status_output().map_err(|e| format!("Could not check Tailscale: {e}"))?;
        if !output.status.success() && parse_status(&output.stdout).is_err() {
            let launch = command::run("/usr/bin/open", &["-a", "Tailscale"], STATUS_TIMEOUT)
                .map_err(|e| format!("Could not open Tailscale: {e}"))?;
            if !launch.status.success() {
                return Err(format!(
                    "Could not open Tailscale: {}",
                    command::output_text(&launch)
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
                        command::output_text(&output)
                    ));
                }
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
    let output = run_tailscale_up(&tailscale_executable(), TAILSCALE_START_TIMEOUT)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "Could not start Tailscale: {}",
            command::output_text(&output)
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
            inner.cancelled = false;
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

/// Stop the running sync by closing its connection. Files that were not fully received
/// are discarded.
pub fn cancel(state: &ServerState) -> Result<(), String> {
    let mut inner = state.inner.lock().map_err(|e| e.to_string())?;
    if !inner.syncing {
        return Err("No sync is running".into());
    }
    inner.cancelled = true;
    if let Some(stream) = &inner.active {
        if let Err(error) = session::close(stream) {
            eprintln!("Failed to close client connection: {error}");
        }
    }
    drop(inner);
    // Dropping the sender ends any wait for the user's answer.
    state.approval.lock().map_err(|e| e.to_string())?.take();
    Ok(())
}

pub fn was_cancelled(state: &ServerState) -> bool {
    state.inner.lock().is_ok_and(|inner| inner.cancelled)
}

/// Show the conflicts to the user and wait for the games they choose to replace.
pub fn ask_approval(
    app: &AppHandle,
    state: &ServerState,
    conflicts: Vec<Conflict>,
) -> Result<Vec<String>, String> {
    let (sender, receiver) = mpsc::channel();
    *state.approval.lock().map_err(|e| e.to_string())? = Some(sender);
    if was_cancelled(state) {
        return Err("Sync cancelled".into());
    }
    app.emit("syncer://conflicts", conflicts)
        .map_err(|e| format!("Could not show conflicts: {e}"))?;
    receiver.recv().map_err(|_| "Sync cancelled".into())
}

pub fn answer_approval(state: &ServerState, approved: Vec<String>) -> Result<(), String> {
    let sender = state.approval.lock().map_err(|e| e.to_string())?.take();
    sender
        .ok_or("No sync is waiting for an answer")?
        .send(approved)
        .map_err(|e| e.to_string())
}

pub fn encode_plan(
    plan: &[(String, bool)],
    paths: &[(bool, DataSource)],
) -> Result<GamePlan, String> {
    use syncer_client::protocol::{DataKind, PlanFile, PlanItem, VERSION};
    let file_name = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty() && !name.contains('\\'))
            .map(str::to_owned)
            .ok_or_else(|| format!("Invalid filename: {}", path.display()))
    };
    if plan.len() != paths.len() {
        return Err("Game plan does not match the selected paths".into());
    }
    let mut items = Vec::with_capacity(plan.len());
    for ((id, client_sends), (path_direction, source)) in plan.iter().zip(paths) {
        if client_sends != path_direction {
            return Err("Game plan direction does not match the selected path".into());
        }
        let path = match source {
            DataSource::Path(path) => path,
            DataSource::Files(files) => {
                let files = files
                    .iter()
                    .map(|(label, path)| {
                        Ok(PlanFile {
                            label: label.clone(),
                            name: file_name(path)?,
                        })
                    })
                    .collect::<Result<_, String>>()?;
                items.push(PlanItem {
                    file_id: id.clone(),
                    client_sends: *client_sends,
                    kind: Some(DataKind::Files),
                    name: None,
                    files,
                });
                continue;
            }
        };
        let kind = match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => Some(DataKind::File),
            Ok(metadata) if metadata.file_type().is_dir() => Some(DataKind::Folder),
            Ok(_) => {
                return Err(format!(
                    "Not a regular file or directory: {}",
                    path.display()
                ));
            }
            Err(error) if *client_sends && error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("Cannot access {}: {error}", path.display())),
        };
        let name = if *client_sends {
            // Only used to suggest a match on the client.
            file_name(path).ok()
        } else {
            Some(file_name(path)?)
        };
        items.push(PlanItem {
            file_id: id.clone(),
            client_sends: *client_sends,
            kind,
            name,
            files: Vec::new(),
        });
    }
    Ok(GamePlan {
        version: VERSION,
        items,
    })
}

/// Where the desktop keeps data about its transfers.
pub struct Storage {
    pub temp: PathBuf,
    pub backups: BackupStore,
    pub history: PathBuf,
    /// How long the client may be silent before the sync fails.
    pub timeout: Duration,
}

/// Send the plan, let `approve` choose which conflicting games to replace, then transfer.
pub fn transfer(
    stream: &mut TcpStream,
    plan: GamePlan,
    paths: &[(bool, DataSource)],
    storage: &Storage,
    approve: impl FnOnce(Vec<Conflict>) -> Result<Vec<String>, String>,
) -> Result<Report, String> {
    stream.set_nonblocking(false).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(storage.timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(storage.timeout))
        .map_err(|e| e.to_string())?;
    let ids: Vec<String> = plan.items.iter().map(|i| i.file_id.clone()).collect();
    protocol::write_message(stream, &Message::Plan(plan)).map_err(|e| e.to_string())?;
    let replies = match protocol::read_message(stream) {
        Ok(Message::Response(response))
            if response.version == protocol::VERSION && response.items.len() == paths.len() =>
        {
            response.items
        }
        Ok(_) => return Err("Invalid game plan response".into()),
        Err(e) => return Err(format!("Could not receive plan response: {e}")),
    };

    // The user may take a while to answer, and large folders take time to read.
    let heartbeat = Heartbeat::start(stream).map_err(|e| e.to_string())?;
    let mut history = History::load(storage.history.clone());
    let mut report = Report::default();
    let mut conflicts = Vec::new();
    // This device's data for each item that can be synced.
    let mut local = Vec::with_capacity(paths.len());
    for ((id, reply), (client_sends, source)) in ids.iter().zip(&replies).zip(paths) {
        if !reply.accepted {
            report.skip(id, reply.reason.as_deref());
            local.push(None);
            continue;
        }
        match history::describe(source) {
            Ok(laptop) => {
                let last = history.get(id);
                conflicts.extend(find_conflict(id, *client_sends, &laptop, reply, last));
                local.push(Some(laptop));
            }
            Err(e) => {
                report.skip(id, Some(&e.to_string()));
                local.push(None);
            }
        }
    }
    let mut declined: Vec<String> = conflicts.iter().map(|c| c.file_id.clone()).collect();
    if !conflicts.is_empty() {
        let approved = approve(conflicts)?;
        declined.retain(|id| !approved.contains(id));
    }
    for (id, local) in ids.iter().zip(&mut local) {
        if local.is_some() && declined.contains(id) {
            report.skip(id, None);
            *local = None;
        }
    }
    drop(heartbeat);
    let decision = local.iter().map(Option::is_some).collect();
    protocol::write_message(stream, &Message::Decision(decision)).map_err(|e| e.to_string())?;

    let mut jobs = Vec::new();
    for ((id, local), (client_sends, source)) in ids.iter().zip(&local).zip(paths) {
        if local.is_some() {
            jobs.push(Job {
                id,
                sending: !client_sends,
                source,
            });
        }
    }
    let connected = session::run_jobs(
        stream,
        &jobs,
        &storage.temp,
        &storage.backups,
        &mut report,
        |job, received| {
            let index = ids.iter().position(|id| id == job.id);
            let Some(index) = index else { return };
            let laptop = local[index].as_ref().and_then(|l| l.digest.clone());
            let last = if job.sending {
                LastSync {
                    laptop,
                    miyoo: received,
                }
            } else {
                LastSync {
                    laptop: received,
                    miyoo: replies[index].digest.clone(),
                }
            };
            history.record(job.id, last);
        },
    );
    if connected {
        if let Err(e) = protocol::write_message(stream, &Message::Done) {
            eprintln!("Could not tell the client that the sync is complete: {e}");
        }
    }
    Ok(report)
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
if [ "$1" = "up" ] && [ "$#" -eq 1 ]; then exit 0; fi
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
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
        assert_eq!(calls.lines().filter(|line| *line == "up").count(), 1);
        assert!(!calls.lines().any(|line| line.starts_with("up ")));
    }

    #[cfg(unix)]
    #[test]
    fn tailscale_start_reports_errors_and_times_out() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new();
        let executable = dir.0.join("tailscale");
        fs::write(
            &executable,
            "#!/bin/sh\nprintf 'permission denied' >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let executable = executable.to_str().unwrap();
        let output = run_tailscale_up(executable, Duration::from_secs(2)).unwrap();
        assert!(!output.status.success());
        assert_eq!(command::output_text(&output), "permission denied");

        fs::write(executable, "#!/bin/sh\nexec sleep 30\n").unwrap();
        let started = Instant::now();
        let error = run_tailscale_up(executable, Duration::from_millis(150)).unwrap_err();
        assert!(error.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    fn storage(dir: &Path) -> Storage {
        Storage {
            temp: dir.join("server-temp"),
            backups: BackupStore::new(dir.join("server-backups")),
            history: history::history_file(dir),
            timeout: IO_TIMEOUT,
        }
    }

    /// Run the real client against the server and return both reports.
    fn run_sync(
        dir: &Path,
        plan: &[(String, bool)],
        paths: &[(bool, DataSource)],
        saves: serde_json::Value,
        approve: impl FnOnce(Vec<Conflict>) -> Result<Vec<String>, String> + Send,
    ) -> (Report, Report) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let config_path = dir.join("client/config.json");
        fs::create_dir_all(dir.join("client")).unwrap();
        fs::write(
            &config_path,
            serde_json::json!({"tmp-store": dir.join("client-temp"), "saves": saves}).to_string(),
        )
        .unwrap();
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (mut stream, _) = listener.accept().unwrap();
                let encoded = encode_plan(plan, paths).unwrap();
                transfer(&mut stream, encoded, paths, &storage(dir), approve).unwrap()
            });
            let mut stream = TcpStream::connect(address).unwrap();
            stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            let mut config =
                syncer_client::connection::ClientConfig::load(&config_path).unwrap();
            let client = syncer_client::connection::sync(
                &mut stream,
                &config_path,
                &mut config,
                |_| Ok(None),
            )
            .unwrap();
            (server.join().unwrap(), client)
        })
    }

    #[test]
    fn exchanges_files_in_both_directions_and_skips_only_bad_games() {
        let dir = TestDir::new();
        let path = |name: &str| dir.0.join(name);
        fs::write(path("laptop.srm"), vec![7; 5000]).unwrap();
        fs::write(path("miyoo.srm"), b"client save").unwrap();
        fs::write(path("Emerald.srm"), b"srm").unwrap();
        fs::create_dir(path("folder")).unwrap();
        let plan: Vec<(String, bool)> = [
            ("upload", true),
            ("download", false),
            ("declined", true),
            ("gone", true),
            ("shared", false),
            ("blocked", true),
            ("set", true),
        ]
        .map(|(id, sends)| (id.to_string(), sends))
        .to_vec();
        let set = |stem: &str| {
            DataSource::Files(
                ["srm", "state"]
                    .map(|l| (l.to_string(), path(&format!("{stem}.{l}"))))
                    .to_vec(),
            )
        };
        let paths = vec![
            (true, DataSource::Path(path("received.srm"))),
            (false, DataSource::Path(path("laptop.srm"))),
            (true, DataSource::Path(path("unused"))),
            (true, DataSource::Path(path("unused2"))),
            (false, DataSource::Path(path("laptop.srm"))),
            // The parent is a file, so this can only fail when installing.
            (true, DataSource::Path(path("Emerald.srm/blocked"))),
            (true, set("Game")),
        ];
        let saves = serde_json::json!([
            {"file_id": "upload", "store_url": path("miyoo.srm")},
            {"file_id": "download", "store_url": path("miyoo-received.srm")},
            {"file_id": "gone", "store_url": path("does-not-exist")},
            {"file_id": "shared", "store_url": path("miyoo-received.srm")},
            {"file_id": "blocked", "store_url": path("laptop.srm")},
            {"file_id": "set", "files": {
                "srm": path("Emerald.srm"), "state": path("Emerald.state")
            }},
        ]);
        let (server, client) = run_sync(&dir.0, &plan, &paths, saves, |_| {
            panic!("no data would be lost")
        });
        for report in [&server, &client] {
            assert_eq!(report.synced, 3, "{report}");
            assert_eq!(report.skipped + report.failed, 4, "{report}");
            assert_eq!(report.missing, 1, "{report}");
            let text = report.to_string();
            assert!(text.contains("gone skipped"), "{text}");
            assert!(text.contains("same location"), "{text}");
            assert!(text.contains("blocked"), "{text}");
        }
        assert_eq!(fs::read(path("received.srm")).unwrap(), b"client save");
        assert_eq!(fs::read(path("miyoo-received.srm")).unwrap(), vec![7; 5000]);
        assert_eq!(fs::read(path("Game.srm")).unwrap(), b"srm");
    }

    #[test]
    fn asks_before_discarding_unsynced_progress_and_keeps_a_backup() {
        let dir = TestDir::new();
        let laptop = dir.0.join("laptop.srm");
        let miyoo = dir.0.join("miyoo.srm");
        fs::write(&laptop, b"first").unwrap();
        let paths = vec![(false, DataSource::Path(laptop.clone()))];
        let plan = vec![("game".to_string(), false)];
        let saves = serde_json::json!([{"file_id": "game", "store_url": miyoo}]);
        let sync = |approve: fn(Vec<Conflict>) -> Result<Vec<String>, String>| {
            run_sync(&dir.0, &plan, &paths, saves.clone(), approve).0
        };
        let unexpected = |_: Vec<Conflict>| panic!("unexpected conflict");

        let report = sync(unexpected);
        assert_eq!(report.synced, 1, "{report}");
        // Normal use: only the sender changed.
        fs::write(&laptop, b"second").unwrap();
        let report = sync(unexpected);
        assert_eq!(report.synced, 1, "{report}");
        assert_eq!(fs::read(&miyoo).unwrap(), b"second");

        fs::write(&miyoo, b"played on miyoo").unwrap();
        let report = sync(|conflicts| {
            assert!(conflicts[0].reasons[0].contains("wrong direction"));
            Ok(vec![])
        });
        assert_eq!((report.synced, report.skipped), (0, 1));
        assert_eq!(fs::read(&miyoo).unwrap(), b"played on miyoo");

        let report = sync(|_| Ok(vec!["game".into()]));
        assert_eq!(report.synced, 1, "{report}");
        assert_eq!(fs::read(&miyoo).unwrap(), b"second");
        let backups = BackupStore::new(dir.0.join("client/backups")).game_dir("game");
        let saved = fs::read_dir(backups)
            .unwrap()
            .any(|b| fs::read(b.unwrap().path().join("0-miyoo.srm")).unwrap() == b"played on miyoo");
        assert!(saved);
    }

    #[test]
    fn waits_for_client_choices_only_while_it_is_responding() {
        use syncer_client::protocol::{ItemReply, PlanResponse};

        for responding in [true, false] {
            let dir = TestDir::new();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let mut storage = storage(&dir.0);
            storage.timeout = Duration::from_millis(600);
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let plan = vec![("skipped".into(), true)];
                let paths = vec![(true, DataSource::Path(PathBuf::from("unused")))];
                let plan = encode_plan(&plan, &paths).unwrap();
                transfer(&mut stream, plan, &paths, &storage, |_| panic!("no conflict"))
            });
            let mut client = TcpStream::connect(address).unwrap();
            protocol::read_message(&mut client).unwrap();
            if responding {
                for _ in 0..15 {
                    thread::sleep(Duration::from_millis(100));
                    protocol::write_message(&mut client, &Message::KeepAlive).unwrap();
                }
                protocol::write_message(
                    &mut client,
                    &Message::Response(PlanResponse {
                        version: protocol::VERSION,
                        items: vec![ItemReply::default()],
                    }),
                )
                .unwrap();
                let report = server.join().unwrap().unwrap();
                assert_eq!((report.synced, report.skipped), (0, 1));
            } else {
                let error = server.join().unwrap().unwrap_err();
                assert!(error.contains("stopped responding"), "{error}");
            }
        }
    }

    #[test]
    fn cancelling_ends_a_wait_for_the_client() {
        let dir = TestDir::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let state = ServerState::default();
        assert!(cancel(&state).is_err());
        state.inner.lock().unwrap().waiting = Some(stream);
        let mut stream = take_connection(&state).unwrap();
        let mut storage = storage(&dir.0);
        storage.timeout = Duration::from_secs(60);
        let sync = thread::spawn(move || {
            let plan = encode_plan(&[], &[]).unwrap();
            transfer(&mut stream, plan, &[], &storage, |_| Ok(vec![]))
        });
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        cancel(&state).unwrap();
        assert!(sync.join().unwrap().is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(was_cancelled(&state));
    }

    #[test]
    fn a_failed_status_check_does_not_disconnect() {
        let running = TailscaleStatus {
            checked: true,
            running: true,
            address: Some("100.1.2.3".into()),
            error: None,
        };
        let failed = TailscaleStatus {
            checked: true,
            error: Some("timed out".into()),
            ..Default::default()
        };
        let stopped = TailscaleStatus {
            checked: true,
            ..Default::default()
        };
        let mut failures = 0;
        for _ in 1..MAX_STATUS_FAILURES {
            assert_eq!(settle_status(&running, failed.clone(), &mut failures), running);
        }
        assert_eq!(settle_status(&running, failed.clone(), &mut failures), failed);
        assert_eq!(settle_status(&failed, running.clone(), &mut failures), running);
        assert_eq!(failures, 0);
        // An actual disconnection is reported immediately.
        assert_eq!(settle_status(&running, stopped.clone(), &mut failures), stopped);
    }

    #[test]
    fn rejects_invalid_plan_response_before_transferring() {
        use syncer_client::protocol::PlanResponse;

        let dir = TestDir::new();
        let source = dir.0.join("source");
        fs::write(&source, b"save").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let storage = storage(&dir.0);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let plan = vec![("game".into(), false)];
            let paths = vec![(false, DataSource::Path(source))];
            let plan = encode_plan(&plan, &paths).unwrap();
            transfer(&mut stream, plan, &paths, &storage, |_| panic!("no conflict"))
        });
        let mut client = TcpStream::connect(address).unwrap();
        protocol::read_message(&mut client).unwrap();
        protocol::write_message(
            &mut client,
            &Message::Response(PlanResponse {
                version: protocol::VERSION,
                items: vec![],
            }),
        )
        .unwrap();
        assert!(
            server
                .join()
                .unwrap()
                .unwrap_err()
                .contains("Invalid game plan response")
        );
        let mut byte = [0];
        assert_eq!(client.read(&mut byte).unwrap(), 0);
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
    fn tracks_client_arrival_and_disconnect_and_accepts_a_reconnection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let state = ServerState::default();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut accepted = false;
        accept_client(&state, &listener, || accepted = true).unwrap();
        assert!(accepted);
        assert!(connected(&state).unwrap());
        check_waiting_client(&state, true, || panic!("client is connected")).unwrap();
        let mut stale = client;
        assert!(matches!(
            protocol::read_frame(&mut stale),
            Ok(Message::KeepAlive)
        ));

        // The same device replaces its old connection.
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        accepted = false;
        accept_client(&state, &listener, || accepted = true).unwrap();
        assert!(accepted);
        assert!(connected(&state).unwrap());
        assert_eq!(stale.read(&mut [0]).unwrap(), 0);
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut disconnected = false;
        while !disconnected {
            check_waiting_client(&state, false, || disconnected = true).unwrap();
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
