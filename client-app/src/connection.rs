use crate::command;
use crate::protocol::{self, DataKind, GamePlan, ItemReply, Message, PlanItem, PlanResponse};
use crate::session::{self, Heartbeat, Job, Report};
use crate::transfer::{self, BackupStore, DataSource};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_PORT: u16 = 7878;
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const TAILSCALE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long to keep trying to reach the laptop.
pub const CONNECT_LIMIT: Duration = Duration::from_secs(45);
const CONFIG_JSON: &str = include_str!("config.json");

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

    /// Paths used by every game other than this one.
    fn other_paths(&self, file_id: &str) -> Vec<PathBuf> {
        self.saves
            .iter()
            .filter(|save| save.file_id != file_id)
            .flat_map(|save| {
                let single = save.store_url.iter().filter(|_| save.files.is_empty());
                save.files.values().chain(single).map(PathBuf::from)
            })
            .collect()
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        self.validate()?;
        let data = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        transfer::write_atomic(path, &data)
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

pub fn tailscale(bin: &str, arg: &str) -> Result<(), String> {
    let output = command::run(bin, &[arg], TAILSCALE_TIMEOUT)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command::output_text(&output))
    }
}

/// Keep trying to connect, because the network may need a moment after Tailscale starts.
pub fn connect_with_retry(target: &str, limit: Duration) -> Result<TcpStream, String> {
    let deadline = Instant::now() + limit;
    loop {
        match connect(target) {
            Ok(stream) => return Ok(stream),
            Err(error) if Instant::now() + RETRY_DELAY >= deadline => return Err(error),
            Err(_) => thread::sleep(RETRY_DELAY),
        }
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
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|e| e.to_string())?;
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
    /// Which file of the game this is, and how many there are to choose.
    pub position: (usize, usize),
    pub client_sends: bool,
    pub kind: Option<DataKind>,
    /// Suggested file or folder name.
    pub name: Option<String>,
    /// Suggested folder to start browsing in.
    pub start: Option<PathBuf>,
    /// Paths already used by other files or games.
    pub taken: Vec<PathBuf>,
}

impl From<&PlanItem> for PathRequest {
    fn from(item: &PlanItem) -> Self {
        Self {
            file_id: item.file_id.clone(),
            label: None,
            position: (1, 1),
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
    if request
        .taken
        .iter()
        .any(|taken| transfer::paths_overlap(taken, path)) {
        return Err(invalid("Path is already used by another synced file or folder"));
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
    others: Vec<PathBuf>,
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
    request.taken.extend(others);
    request.position.1 = paths.iter().filter(|path| path.is_none()).count();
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
        request.position.0 += 1;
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
    Ok(Some((DataSource::Files(files), changed)))
}

fn validate_plan(plan: &GamePlan) -> io::Result<()> {
    if plan.version != protocol::VERSION {
        return Err(invalid(
            "Unsupported sync protocol version; update Syncer on both devices",
        ));
    }
    let mut ids = HashSet::new();
    for item in &plan.items {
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
    Ok(())
}

/// Find this device's data for an item, asking for and saving any unknown paths.
/// Returns `None` if the user skips it.
fn resolve_item(
    item: &PlanItem,
    config_path: &Path,
    config: &mut ClientConfig,
    choose: &mut impl FnMut(&PathRequest) -> io::Result<Option<PathBuf>>,
) -> io::Result<Option<DataSource>> {
    let save = config.find(&item.file_id);
    let others = config.other_paths(&item.file_id);
    let resolved = if item.files.is_empty() {
        let mut request = PathRequest::from(item);
        match save.and_then(|save| save.store_url.as_ref()) {
            Some(path) => {
                let path = PathBuf::from(path);
                validate_mapping(&request, &path)
                    .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
                Some((DataSource::Path(path), false))
            }
            None => {
                request.taken = others;
                match choose(&request)? {
                    Some(path) => {
                        validate_mapping(&request, &path)?;
                        Some((DataSource::Path(path), true))
                    }
                    None => None,
                }
            }
        }
    } else {
        resolve_files(item, save, others, choose)?
    };
    let Some((source, changed)) = resolved else {
        return Ok(None);
    };
    if changed {
        config.set_mapping(config_path, &item.file_id, &source)?;
    }
    Ok(Some(source))
}

fn describe(item: &PlanItem, source: &DataSource) -> io::Result<ItemReply> {
    let digest = source.digest()?;
    if item.client_sends && digest.is_none() {
        return Err(invalid("None of its files exist on this device"));
    }
    Ok(ItemReply {
        accepted: true,
        reason: None,
        digest,
        present: source.present_labels()?,
    })
}

/// Wait for the user to start a sync on the laptop.
pub fn wait_for_plan(stream: &mut TcpStream) -> io::Result<GamePlan> {
    let Message::Plan(plan) = protocol::read_message(stream)? else {
        return Err(protocol::unexpected_message());
    };
    validate_plan(&plan)?;
    Ok(plan)
}

pub fn sync(
    stream: &mut TcpStream,
    config_path: &Path,
    config: &mut ClientConfig,
    choose: impl FnMut(&PathRequest) -> io::Result<Option<PathBuf>>,
) -> io::Result<Report> {
    let plan = wait_for_plan(stream)?;
    run_plan(stream, &plan, config_path, config, choose)
}

pub fn run_plan(
    stream: &mut TcpStream,
    plan: &GamePlan,
    config_path: &Path,
    config: &mut ClientConfig,
    mut choose: impl FnMut(&PathRequest) -> io::Result<Option<PathBuf>>,
) -> io::Result<Report> {
    config.validate()?;
    // The user may take a while to choose paths, and large folders take time to read.
    let heartbeat = Heartbeat::start(stream)?;

    // A problem with one game is reported to the server without stopping the others.
    let mut sources: Vec<Option<DataSource>> = Vec::with_capacity(plan.items.len());
    let mut replies = Vec::with_capacity(plan.items.len());
    for item in &plan.items {
        let result = resolve_item(item, config_path, config, &mut choose).and_then(|source| {
            let Some(source) = source else {
                return Ok((None, ItemReply::default()));
            };
            let clash = sources
                .iter()
                .zip(&plan.items)
                .find(|(other, _)| {
                    other
                        .as_ref()
                        .is_some_and(|other| transfer::sources_overlap(other, &source))
                })
                .map(|(_, other)| &other.file_id);
            if let Some(other) = clash {
                return Err(invalid(format!(
                    "It uses the same location on this device as {other}"
                )));
            }
            let reply = describe(item, &source)?;
            Ok((Some(source), reply))
        });
        let (source, reply) = result.unwrap_or_else(|e| {
            let reply = ItemReply {
                reason: Some(e.to_string()),
                ..Default::default()
            };
            (None, reply)
        });
        sources.push(source);
        replies.push(reply);
    }
    drop(heartbeat);
    protocol::write_message(
        stream,
        &Message::Response(PlanResponse {
            version: protocol::VERSION,
            items: replies.clone(),
        }),
    )?;
    let Message::Decision(decision) = protocol::read_message(stream)? else {
        return Err(protocol::unexpected_message());
    };
    if decision.len() != plan.items.len() {
        return Err(invalid("Invalid sync decision"));
    }

    let mut report = Report::default();
    let mut jobs = Vec::new();
    for (((item, source), reply), proceed) in
        plan.items.iter().zip(&sources).zip(&replies).zip(decision)
    {
        match source {
            Some(source) if proceed => jobs.push(Job {
                id: &item.file_id,
                sending: item.client_sends,
                source,
            }),
            Some(_) => report.skip(&item.file_id, Some("declined on the laptop")),
            None if proceed => return Err(invalid("Invalid sync decision")),
            None => report.skip(&item.file_id, reply.reason.as_deref()),
        }
    }
    let parent = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let backups = BackupStore::new(parent.join("backups"));
    let connected = session::run_jobs(
        stream,
        &jobs,
        Path::new(&config.tmp_store),
        &backups,
        &mut report,
        |_, _| {},
    );
    // Stay connected until the laptop has seen every confirmation.
    if connected && !matches!(protocol::read_message(stream), Ok(Message::Done)) {
        report
            .notes
            .push("The laptop may not have received the final confirmation".into());
    }
    Ok(report)
}
