use crate::transfer;
use serde::Deserialize;
use std::io::{self, Read};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const DEFAULT_PORT: u16 = 7878;
const IO_TIMEOUT: Duration = Duration::from_secs(15);

const CONFIG_JSON: &str = include_str!("config.json");

#[derive(Deserialize)]
struct Config {
    #[serde(rename = "tmp-store")]
    tmp_store: String,
    saves: Vec<Save>,
}

#[derive(Deserialize)]
struct Save {
    file_id: String,
    store_url: String,
}

fn load_config() -> Result<Config, serde_json::Error> {
    serde_json::from_str(CONFIG_JSON)
}

pub fn tailscale(bin: &str, arg: &str) -> Result<(), String> {
    let out = Command::new(bin)
        .arg(arg)
        .output()
        .map_err(|e| format!("cannot run {bin}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

pub fn connect(target: &str) -> Result<TcpStream, String> {
    let target = if target.contains(':') {
        target.to_string()
    } else {
        format!("{target}:{DEFAULT_PORT}")
    };
    let addr = target
        .to_socket_addrs()
        .map_err(|e| format!("bad TARGET: {e}"))?
        .next()
        .ok_or("TARGET did not resolve")?;
    let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    Ok(stream)
}

/// This function is responsible for the whole handshake among the client and server.
/// The sync first waits until the server sends an action plan containing a list of file-ids and a bool indicating whether each file is a send or receive.
/// True means that the client should send the file to server. False means that the client should receive the file from the server.
/// Structure of the initial game plan should be: [(file_id: String, send: bool), ...]
///
/// Each file ID is resolved to the exact local path configured for that item.
pub fn sync(stream: &mut TcpStream) -> io::Result<String> {
    let config = load_config().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    sync_with_config(stream, &config)
}

fn sync_with_config(stream: &mut TcpStream, config: &Config) -> io::Result<String> {
    let timeout = stream.read_timeout()?;
    stream.set_read_timeout(None)?;
    let result = read_game_plan(stream);
    stream.set_read_timeout(timeout)?;
    let game_plan = result?;

    if config.tmp_store.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tmp-store cannot be empty",
        ));
    }
    let mut plan = Vec::with_capacity(game_plan.len());
    for (file_id, send) in game_plan {
        let mut matches = config.saves.iter().filter(|save| save.file_id == file_id);
        let save = matches.next().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unknown file ID: {file_id}"),
            )
        })?;
        if matches.next().is_some() || save.store_url.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid configuration for file ID: {file_id}"),
            ));
        }
        plan.push((Path::new(&save.store_url), send));
    }
    let count = plan.len();
    for (path, send) in plan {
        if send {
            transfer::send_data(stream, path)?;
        } else {
            transfer::receive_data(stream, path, Path::new(&config.tmp_store))?;
        }
    }
    Ok(format!("Synced {count} item(s)"))
}

fn read_game_plan(stream: &mut TcpStream) -> io::Result<Vec<(String, bool)>> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header)?;
    let length = u32::from_be_bytes(header) as usize;
    if length > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Game plan too large",
        ));
    }

    let mut data = vec![0u8; length];
    stream.read_exact(&mut data)?;
    serde_json::from_slice(&data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new() -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("syncer-plan-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn write_plan(stream: &mut TcpStream, plan: &[(String, bool)]) {
        let data = serde_json::to_vec(plan).unwrap();
        stream
            .write_all(&(data.len() as u32).to_be_bytes())
            .unwrap();
        stream.write_all(&data).unwrap();
    }

    #[test]
    fn resolves_ids_and_transfers_in_both_directions() {
        let dir = TestDir::new();
        let upload = dir.0.join("upload");
        let download = dir.0.join("download");
        let server_upload = dir.0.join("server-upload");
        let server_download = dir.0.join("server-download");
        fs::write(&upload, b"from client").unwrap();
        fs::write(&server_download, b"from server").unwrap();
        let config = Config {
            tmp_store: dir.0.join("temp").to_str().unwrap().into(),
            saves: vec![
                Save {
                    file_id: "upload".into(),
                    store_url: upload.to_str().unwrap().into(),
                },
                Save {
                    file_id: "download".into(),
                    store_url: download.to_str().unwrap().into(),
                },
            ],
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let temp = dir.0.join("server-temp");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            write_plan(
                &mut stream,
                &[("upload".into(), true), ("download".into(), false)],
            );
            transfer::receive_data(&mut stream, &server_upload, &temp).unwrap();
            assert_eq!(fs::read(server_upload).unwrap(), b"from client");
            transfer::send_data(&mut stream, &server_download).unwrap();
        });
        let mut stream = TcpStream::connect(address).unwrap();
        assert_eq!(
            sync_with_config(&mut stream, &config).unwrap(),
            "Synced 2 item(s)"
        );
        server.join().unwrap();
        assert_eq!(fs::read(download).unwrap(), b"from server");
    }

    #[test]
    fn rejects_unknown_ids_before_starting_any_transfer() {
        let dir = TestDir::new();
        let source = dir.0.join("source");
        fs::write(&source, b"data").unwrap();
        let config = Config {
            tmp_store: dir.0.to_str().unwrap().into(),
            saves: vec![Save {
                file_id: "known".into(),
                store_url: source.to_str().unwrap().into(),
            }],
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            write_plan(
                &mut stream,
                &[("known".into(), true), ("missing".into(), false)],
            );
            let mut byte = [0];
            assert_eq!(stream.read(&mut byte).unwrap(), 0);
        });
        let mut stream = TcpStream::connect(address).unwrap();
        let error = sync_with_config(&mut stream, &config).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        drop(stream);
        server.join().unwrap();
    }

    #[test]
    fn waits_for_game_plan_beyond_the_transfer_timeout() {
        let config = Config {
            tmp_store: ".".into(),
            saves: vec![],
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(150));
            write_plan(&mut stream, &[]);
        });
        let mut stream = TcpStream::connect(address).unwrap();
        let timeout = Duration::from_millis(25);
        stream.set_read_timeout(Some(timeout)).unwrap();
        assert_eq!(
            sync_with_config(&mut stream, &config).unwrap(),
            "Synced 0 item(s)"
        );
        assert_eq!(stream.read_timeout().unwrap(), Some(timeout));
        server.join().unwrap();
    }
}
