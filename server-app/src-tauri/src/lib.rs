mod filedata;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use serde::{Deserialize, Serialize};
use tauri::Manager;
use std::time::{Duration, Instant};

const PORT: u16 = 7878;
const CHUNK_SIZE: usize = 4096;
const WAIT_FOR_CLIENT: Duration = Duration::from_secs(120);
const IO_TIMEOUT: Duration = Duration::from_secs(15);

fn syncfile() -> String {
    // Default is relative to src-tauri/ (the cwd under `tauri dev`).
    std::env::var("SYNCER_FILE").unwrap_or_else(|_| "../../server/data.test".into())
}

fn tailscale(arg: &str) -> Result<(), String> {
    let bin = std::env::var("TAILSCALE").unwrap_or_else(|_| "tailscale".into());
    let out = Command::new(&bin)
        .arg(arg)
        .output()
        .map_err(|e| format!("cannot run {bin}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn accept_one() -> Result<TcpStream, String> {
    let listener = TcpListener::bind(("0.0.0.0", PORT)).map_err(|e| format!("bind failed: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).map_err(|e| e.to_string())?;
                stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
                stream.set_write_timeout(Some(IO_TIMEOUT)).ok();
                return Ok(stream);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if start.elapsed() > WAIT_FOR_CLIENT {
                    return Err("Timed out waiting for client".into());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn send_file(stream: &mut TcpStream, path: &str) -> std::io::Result<String> {
    stream.write_all(&[0])?;
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    stream.write_all(&size.div_ceil(CHUNK_SIZE as u64).to_be_bytes())?;
    stream.write_all(&size.to_be_bytes())?;
    let mut reader = BufReader::new(file);
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        stream.write_all(&buf[..n])?;
    }
    stream.flush()?;
    Ok(format!("Sent {size} bytes to client"))
}

fn receive_file(stream: &mut TcpStream, path: &str) -> std::io::Result<String> {
    stream.write_all(&[1])?;
    let mut b = [0u8; 8];
    stream.read_exact(&mut b)?;
    let num_chunks = u64::from_be_bytes(b);
    stream.read_exact(&mut b)?;
    let size = u64::from_be_bytes(b);

    if let Some(dir) = std::path::Path::new(path).parent() {
        fs::create_dir_all(dir)?;
    }
    let mut writer = BufWriter::new(File::create(path)?);
    let mut remaining = size;
    let mut buf = vec![0u8; CHUNK_SIZE];
    for _ in 0..num_chunks {
        let n = remaining.min(CHUNK_SIZE as u64) as usize;
        stream.read_exact(&mut buf[..n])?;
        writer.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    writer.flush()?;
    Ok(format!("Received {size} bytes from client"))
}

fn handle_client(mut stream: TcpStream, path: &str) -> std::io::Result<String> {
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let theirs = filedata::deserialize(&line).map_err(std::io::Error::other)?;
    let ours = filedata::get_file_metadata(path)?;

    if ours.hash == theirs.hash {
        // Closing without a reply tells the client nothing needs to move.
        return Ok("Already up to date".into());
    }
    let server_sends = if ours.hash == "0" {
        false
    } else if theirs.hash == "0" {
        true
    } else {
        ours.modified_time >= theirs.modified_time
    };
    if server_sends {
        send_file(&mut stream, path)
    } else {
        receive_file(&mut stream, path)
    }
}

fn run_sync() -> Result<String, String> {
    tailscale("up").map_err(|e| format!("Tailscale up failed: {e}"))?;
    let result = accept_one().and_then(|s| handle_client(s, &syncfile()).map_err(|e| format!("Transfer failed: {e}")));
    let down = tailscale("down");
    match (result, down) {
        (Ok(msg), Ok(())) => Ok(msg),
        (Ok(msg), Err(e)) => Ok(format!("{msg} (Tailscale down failed: {e})")),
        (Err(e), _) => Err(e),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Game {
    name: String,
    data_path: String,
}

fn games_file(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("games.json"))
}

#[tauri::command]
fn load_games(app: tauri::AppHandle) -> Result<Vec<Game>, String> {
    match fs::read_to_string(games_file(&app)?) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
fn save_games(app: tauri::AppHandle, games: Vec<Game>) -> Result<(), String> {
    let json = serde_json::to_string_pretty(&games).map_err(|e| e.to_string())?;
    fs::write(games_file(&app)?, json).map_err(|e| e.to_string())
}

#[tauri::command]
async fn connect_and_sync() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(run_sync)
        .await
        .map_err(|e| e.to_string())?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![connect_and_sync, load_games, save_games])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
