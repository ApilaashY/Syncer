use crate::protocol::{self, DataKind, GamePlan, PlanItem, PlanResponse};
use crate::transfer::{self, DataSource};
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

#[derive(Clone, Deserialize, Serialize)]
struct Save {
    file_id: String,
    /// Path used when the server syncs this ID as a single file or folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store_url: Option<String>,
    /// Path of each label when the server syncs this ID as a set of files.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    files: BTreeMap<String, String>,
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
            if save.file_id.is_empty()
                || (save.store_url.is_none() && save.files.is_empty())
                || save.store_url.as_ref().is_some_and(String::is_empty)
                || save.files.iter().any(|(k, v)| k.is_empty() || v.is_empty())
                || !ids.insert(&save.file_id)
            {
                return Err(invalid(
                    "File IDs must be unique and paths must be nonempty",
                ));
            }
        }
        Ok(())
    }

    fn find(&self, file_id: &str) -> Option<&Save> {
        self.saves.iter().find(|save| save.file_id == file_id)
    }

    fn set_mapping(
        &mut self,
        config_path: &Path,
        file_id: &str,
        source: &DataSource,
    ) -> io::Result<()> {
        let text = |path: &Path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid("Path must be valid UTF-8"))
        };
        let previous = self.saves.clone();
        let index = match self.saves.iter().position(|save| save.file_id == file_id) {
            Some(index) => index,
            None => {
                self.saves.push(Save {
                    file_id: file_id.to_string(),
                    store_url: None,
                    files: BTreeMap::new(),
                    extra: BTreeMap::new(),
                });
                self.saves.len() - 1
            }
        };
        let result = (|| {
            let save = &mut self.saves[index];
            match source {
                DataSource::Path(path) => save.store_url = Some(text(path)?),
                DataSource::Files(files) => {
                    save.files = files
                        .iter()
                        .map(|(label, path)| Ok((label.clone(), text(path)?)))
                        .collect::<io::Result<_>>()?;
                }
            }
            self.save(config_path)
        })();
        if result.is_err() {
            self.saves = previous;
        }
        result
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

/// A path the user must choose for a whole item, or for one file of a set.
#[derive(Clone, Debug)]
pub struct PathRequest {
    pub file_id: String,
    /// Label of the file when the item is a set of files.
    pub label: Option<String>,
    /// False once the user has agreed to add this item.
    pub first: bool,
    pub client_sends: bool,
    pub kind: Option<DataKind>,
    /// Suggested file or folder name.
    pub name: Option<String>,
    /// Suggested folder to start browsing in.
    pub start: Option<PathBuf>,
    /// Paths already used by other files in the set.
    pub taken: Vec<PathBuf>,
}

impl From<&PlanItem> for PathRequest {
    fn from(item: &PlanItem) -> Self {
        Self {
            file_id: item.file_id.clone(),
            label: None,
            first: true,
            client_sends: item.client_sends,
            kind: item.kind,
            name: item.name.clone(),
            start: None,
            taken: Vec::new(),
        }
    }
}

pub fn validate_mapping(request: &PathRequest, path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Err(invalid("Path cannot be empty"));
    }
    if request.taken.iter().any(|taken| taken == path) {
        return Err(invalid("Path is already used by another file in this game"));
    }
    // Files in a set are optional, so an auto save may not exist yet.
    let may_be_missing = !request.client_sends || request.label.is_some();
    let kind = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Some(DataKind::File),
        Ok(metadata) if metadata.file_type().is_dir() => Some(DataKind::Folder),
        Ok(_) => {
            return Err(invalid(
                "Path must be a regular file or directory, not a symlink",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound && may_be_missing => None,
        Err(error) => return Err(error),
    };
    if let (Some(expected), Some(actual)) = (request.kind, kind) {
        if expected != actual {
            return Err(invalid(
                "File or folder type does not match the other device",
            ));
        }
    }
    Ok(())
}

fn validate_name(name: &str) -> io::Result<()> {
    let mut components = Path::new(name).components();
    if name.contains(['/', '\\'])
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(invalid("Invalid suggested name"));
    }
    Ok(())
}

/// Apply this device's naming to `name`. For example, if `Game.srm` is known here
/// as `Emerald.srm`, then `Game.state.auto` becomes `Emerald.state.auto`.
fn suggest_name(known: &[(String, String)], name: &str) -> String {
    for (server, client) in known {
        for (index, _) in server.match_indices('.') {
            let (stem, suffix) = server.split_at(index);
            let Some(client_stem) = client.strip_suffix(suffix) else {
                continue;
            };
            if !stem.is_empty() && !client_stem.is_empty() {
                if let Some(rest) = name.strip_prefix(stem).filter(|r| r.starts_with('.')) {
                    return format!("{client_stem}{rest}");
                }
            }
            break;
        }
    }
    name.to_string()
}

/// Find this device's path for each file in a set, asking for any that are unknown.
/// Returns the paths and whether they need saving, or `None` if the user skips the set.
fn resolve_files(
    item: &PlanItem,
    save: Option<&Save>,
    choose: &mut impl FnMut(&PathRequest) -> io::Result<Option<PathBuf>>,
) -> io::Result<Option<(DataSource, bool)>> {
    let file_name = |path: &Path| Some(path.file_name()?.to_str()?.to_owned());
    let mut request = PathRequest {
        kind: Some(DataKind::File),
        ..PathRequest::from(item)
    };
    let mut paths: Vec<Option<PathBuf>> = Vec::with_capacity(item.files.len());
    let mut known = Vec::new();
    for file in &item.files {
        let path = save
            .and_then(|save| save.files.get(&file.label))
            .map(PathBuf::from);
        if let Some(path) = &path {
            request.label = Some(file.label.clone());
            validate_mapping(&request, path)?;
            request.taken.push(path.clone());
            request.start = path.parent().map(Path::to_path_buf);
            known.extend(file_name(path).map(|name| (file.name.clone(), name)));
        }
        paths.push(path);
    }
    // A game that used to sync as one file still tells us its folder and name.
    if let Some(path) = save.and_then(|save| save.store_url.as_ref()).map(Path::new) {
        if request.start.is_none() {
            request.start = path.parent().map(Path::to_path_buf);
        }
        if let Some(name) = file_name(path) {
            known.extend(item.files.iter().map(|f| (f.name.clone(), name.clone())));
        }
    }
    let mut changed = false;
    for (file, slot) in item.files.iter().zip(&mut paths) {
        if slot.is_some() {
            continue;
        }
        request.label = Some(file.label.clone());
        request.name = Some(suggest_name(&known, &file.name));
        let Some(path) = choose(&request)? else {
            return Ok(None);
        };
        validate_mapping(&request, &path)?;
        request.first = false;
        request.taken.push(path.clone());
        request.start = path.parent().map(Path::to_path_buf);
        // Prefer the name the user just chose over older mappings.
        if let Some(name) = file_name(&path) {
            known.insert(0, (file.name.clone(), name));
        }
        *slot = Some(path);
        changed = true;
    }
    let files: Vec<_> = item
        .files
        .iter()
        .map(|file| file.label.clone())
        .zip(paths.into_iter().flatten())
        .collect();
    if item.client_sends {
        transfer::existing_files(&files)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", item.file_id)))?;
    }
    Ok(Some((DataSource::Files(files), changed)))
}

pub fn sync(
    stream: &mut TcpStream,
    config_path: &Path,
    config: &mut ClientConfig,
    mut choose: impl FnMut(&PathRequest) -> io::Result<Option<PathBuf>>,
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
        if (item.kind == Some(DataKind::Files)) == item.files.is_empty() {
            return Err(invalid("Game plan contains an invalid set of files"));
        }
        let mut labels = HashSet::new();
        for file in &item.files {
            if file.label.is_empty() || !labels.insert(&file.label) {
                return Err(invalid("Game plan contains invalid or duplicate labels"));
            }
            validate_name(&file.name)?;
        }
        if !item.client_sends
            && item.files.is_empty()
            && (item.kind.is_none() || item.name.is_none())
        {
            return Err(invalid("Incoming item is missing its type or name"));
        }
        if let Some(name) = &item.name {
            validate_name(name)?;
        }
    }

    let mut paths = Vec::with_capacity(game_plan.items.len());
    for item in &game_plan.items {
        let save = config.find(&item.file_id);
        let resolved = if item.files.is_empty() {
            let request = PathRequest::from(item);
            match save.and_then(|save| save.store_url.as_ref()) {
                Some(path) => {
                    let path = PathBuf::from(path);
                    validate_mapping(&request, &path)?;
                    Some((DataSource::Path(path), false))
                }
                None => match choose(&request)? {
                    Some(path) => {
                        validate_mapping(&request, &path)?;
                        Some((DataSource::Path(path), true))
                    }
                    None => None,
                },
            }
        } else {
            resolve_files(item, save, &mut choose)?
        };
        if let Some((source, true)) = &resolved {
            config.set_mapping(config_path, &item.file_id, source)?;
        }
        paths.push(resolved.map(|(source, _)| source));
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
    let mut missing = 0;
    for (item, path) in game_plan.items.iter().zip(paths) {
        if let Some(path) = path {
            missing += if item.client_sends {
                path.send(stream)?
            } else {
                path.receive(stream, Path::new(&config.tmp_store))?
            };
            count += 1;
        }
    }
    Ok(transfer::summary(
        count,
        game_plan.items.len() - count,
        missing,
    ))
}
