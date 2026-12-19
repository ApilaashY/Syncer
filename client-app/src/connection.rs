use crate::protocol::{self, DataKind, GamePlan, PlanItem, PlanResponse};
use crate::transfer;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const DEFAULT_PORT: u16 = 7878;
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const CONFIG_JSON: &str = include_str!("config.json");
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize, Serialize)]
pub struct ClientConfig {
    #[serde(rename = "tmp-store")]
    tmp_store: String,
    saves: Vec<Save>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize, Serialize)]
struct Save {
    file_id: String,
    store_url: String,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

impl ClientConfig {
    pub fn load(path: &Path) -> io::Result<Self> {
        Self::parse(&fs::read_to_string(path)?)
    }

    pub fn load_or_embedded(path: &Path) -> io::Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => CONFIG_JSON.to_string(),
            Err(error) => return Err(error),
        };
        Self::parse(&text)
    }

    fn parse(text: &str) -> io::Result<Self> {
        let config: Self = serde_json::from_str(&text)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        config.validate()?;
        Ok(config)
    }

    pub fn target(&self) -> io::Result<&str> {
        self.extra
            .get("target-ip")
            .and_then(serde_json::Value::as_str)
            .filter(|target| !target.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Missing target-ip"))
    }

    fn validate(&self) -> io::Result<()> {
        if self.tmp_store.is_empty() {
            return Err(invalid("tmp-store cannot be empty"));
        }
        let mut ids = HashSet::new();
        for save in &self.saves {
            if save.file_id.is_empty() || save.store_url.is_empty() || !ids.insert(&save.file_id) {
                return Err(invalid(
                    "File IDs must be unique and paths must be nonempty",
                ));
            }
        }
        Ok(())
    }

    fn add_mapping(&mut self, config_path: &Path, file_id: &str, path: &Path) -> io::Result<()> {
        let path = path
            .to_str()
            .ok_or_else(|| invalid("Path must be valid UTF-8"))?;
        self.saves.push(Save {
            file_id: file_id.to_string(),
            store_url: path.to_string(),
            extra: BTreeMap::new(),
        });
        if let Err(error) = self.save(config_path) {
            self.saves.pop();
            return Err(error);
        }
        Ok(())
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        self.validate()?;
        let data = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let (temporary, mut file) = loop {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let temporary = parent.join(format!(".syncer-config-{}-{id}.tmp", std::process::id()));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
            {
                Ok(file) => break (temporary, file),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        let result = (|| {
            file.write_all(&data)?;
            file.flush()?;
            drop(file);
            fs::rename(&temporary, path)
        })();
        if let Err(error) = result {
            if let Err(cleanup) = fs::remove_file(&temporary) {
                eprintln!("Failed to remove {}: {cleanup}", temporary.display());
            }
            return Err(error);
        }
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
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

pub fn validate_mapping(item: &PlanItem, path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Err(invalid("Path cannot be empty"));
    }
    let kind = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Some(DataKind::File),
        Ok(metadata) if metadata.file_type().is_dir() => Some(DataKind::Folder),
        Ok(_) => {
            return Err(invalid(
                "Path must be a regular file or directory, not a symlink",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound && !item.client_sends => None,
        Err(error) => return Err(error),
    };
    if let (Some(expected), Some(actual)) = (item.kind, kind) {
        if expected != actual {
            return Err(invalid(
                "File or folder type does not match the other device",
            ));
        }
    }
    Ok(())
}

pub fn sync(
    stream: &mut TcpStream,
    config_path: &Path,
    config: &mut ClientConfig,
    mut choose: impl FnMut(&PlanItem) -> io::Result<Option<PathBuf>>,
) -> io::Result<String> {
    let timeout = stream.read_timeout()?;
    stream.set_read_timeout(None)?;
    let result: io::Result<GamePlan> = protocol::read_frame(stream);
    stream.set_read_timeout(timeout)?;
    let game_plan = result?;
    if game_plan.version != protocol::VERSION {
        return Err(invalid("Unsupported sync protocol version"));
    }
    config.validate()?;
    let mut ids = HashSet::new();
    for item in &game_plan.items {
        if item.file_id.is_empty() || !ids.insert(&item.file_id) {
            return Err(invalid("Game plan contains invalid or duplicate IDs"));
        }
        if !item.client_sends && (item.kind.is_none() || item.name.is_none()) {
            return Err(invalid("Incoming item is missing its type or name"));
        }
        if let Some(name) = &item.name {
            let mut components = Path::new(name).components();
            if name.contains(['/', '\\'])
                || !matches!(components.next(), Some(Component::Normal(_)))
                || components.next().is_some()
            {
                return Err(invalid("Invalid suggested name"));
            }
        }
    }

    let mut paths = Vec::with_capacity(game_plan.items.len());
    for item in &game_plan.items {
        let path = match config
            .saves
            .iter()
            .find(|save| save.file_id == item.file_id)
        {
            Some(save) => {
                let path = PathBuf::from(&save.store_url);
                validate_mapping(item, &path)?;
                Some(path)
            }
            None => {
                let path = choose(item)?;
                if let Some(path) = &path {
                    validate_mapping(item, path)?;
                    config.add_mapping(config_path, &item.file_id, path)?;
                }
                path
            }
        };
        paths.push(path);
    }
    let accepted: Vec<bool> = paths.iter().map(Option::is_some).collect();
    protocol::write_frame(
        stream,
        &PlanResponse {
            version: protocol::VERSION,
            accepted,
        },
    )?;
    let mut count = 0;
    for (item, path) in game_plan.items.iter().zip(paths) {
        if let Some(path) = path {
            if item.client_sends {
                transfer::send_data(stream, &path)?;
            } else {
                transfer::receive_data(stream, &path, Path::new(&config.tmp_store))?;
            }
            count += 1;
        }
    }
    Ok(format!(
        "Synced {count} item(s); skipped {}",
        game_plan.items.len() - count
    ))
}
