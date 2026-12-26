use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CHUNK_SIZE: usize = 4096;
const MAX_HEADER_SIZE: usize = 1024 * 1024;
const TEMP_PREFIX: &str = ".syncer-";
const BACKUPS_PER_GAME: usize = 10;
const KIND_FILE: u8 = 0;
const KIND_FOLDER: u8 = 1;
const KIND_FILES: u8 = 2;
const KIND_FAILED: u8 = 255;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize, Deserialize)]
struct FileHeader {
    name: String,
    chunks: u64,
    size: u64,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn write_header(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let data = serde_json::to_vec(value).map_err(io::Error::other)?;
    if data.len() > MAX_HEADER_SIZE {
        return Err(invalid("Transfer header too large"));
    }
    writer.write_all(&(data.len() as u32).to_be_bytes())?;
    writer.write_all(&data)
}

fn read_header<T: for<'de> Deserialize<'de>>(reader: &mut impl Read) -> io::Result<T> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_HEADER_SIZE {
        return Err(invalid("Transfer header too large"));
    }
    let mut data = vec![0; length];
    reader.read_exact(&mut data)?;
    serde_json::from_slice(&data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn relative_path(value: &str) -> io::Result<PathBuf> {
    if value.is_empty() || value.contains('\\') {
        return Err(invalid("Invalid relative file path"));
    }
    let path = Path::new(value);
    if !path
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        || !path.components().any(|c| matches!(c, Component::Normal(_)))
    {
        return Err(invalid("Invalid relative file path"));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        if let Component::Normal(part) = component {
            normalized.push(part);
        }
    }
    Ok(normalized)
}

fn file_name(path: &Path) -> io::Result<String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| invalid("File name must be valid UTF-8"))?;
    if relative_path(&name)?.components().count() != 1 {
        return Err(invalid("Invalid file name"));
    }
    Ok(name)
}

fn check_regular_file(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(invalid(format!("Not a regular file: {}", path.display())));
    }
    Ok(())
}

/// A failed transfer. After `Item` the connection is still usable for other items.
#[derive(Debug)]
pub enum TransferError {
    Item(String),
    Connection(io::Error),
}

impl From<io::Error> for TransferError {
    fn from(error: io::Error) -> Self {
        Self::Connection(error)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hash_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 16 * CHUNK_SIZE];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(hasher.finalize().into());
        }
        hasher.update(&buffer[..count]);
    }
}

/// Copy to a new file and force its contents to disk.
fn copy_synced(from: &Path, to: &Path) -> io::Result<()> {
    let mut output = OpenOptions::new().write(true).create_new(true).open(to)?;
    io::copy(&mut File::open(from)?, &mut output)?;
    output.sync_all()
}

/// Force renames and removals in a directory to disk where the system supports it.
fn sync_dir(path: &Path) {
    #[cfg(unix)]
    if let Err(e) = File::open(path).and_then(|dir| dir.sync_all()) {
        eprintln!("Could not flush directory {}: {e}", path.display());
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Replace a file so that it holds either its old or its new contents, never part of them.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = parent_dir(path);
    let staging = StagingDir::new(parent)?;
    let temporary = staging.0.join("file");
    let mut file = File::create(&temporary)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)?;
    sync_dir(parent);
    Ok(())
}

/// Send a file header, exactly the advertised bytes, then their SHA-256 hash.
fn send_file(writer: &mut impl Write, path: &Path) -> io::Result<()> {
    check_regular_file(path)?;
    let file = File::open(path)?;
    let before = file.metadata()?;
    let size = before.len();
    let header = FileHeader {
        name: file_name(path)?,
        chunks: size.div_ceil(CHUNK_SIZE as u64),
        size,
    };
    write_header(writer, &header)?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut remaining = size;
    let mut buffer = [0; CHUNK_SIZE];
    while remaining > 0 {
        let count = remaining.min(CHUNK_SIZE as u64) as usize;
        reader.read_exact(&mut buffer[..count])?;
        hasher.update(&buffer[..count]);
        writer.write_all(&buffer[..count])?;
        remaining -= count as u64;
    }
    let after = fs::metadata(path)?;
    if after.len() != size || after.modified()? != before.modified()? {
        return Err(io::Error::other(format!(
            "{} changed while it was being sent; close the emulator and try again",
            path.display()
        )));
    }
    writer.write_all(&hasher.finalize())
}

fn collect_files(root: &Path, dir: &Path, files: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // Skip files left behind if Syncer was interrupted.
        if entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_files(root, &path, files)?;
        } else if kind.is_file() {
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            let parts = relative
                .components()
                .map(|part| {
                    part.as_os_str()
                        .to_str()
                        .ok_or_else(|| invalid("File path must be valid UTF-8"))
                })
                .collect::<io::Result<Vec<_>>>()?;
            let name = parts.join("/");
            relative_path(&name)?;
            files.push(name);
        } else {
            return Err(invalid(format!(
                "Unsupported folder entry: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

#[derive(Debug)]
struct StagingDir(PathBuf);

impl StagingDir {
    fn new(parent: &Path) -> io::Result<Self> {
        fs::create_dir_all(parent)?;
        loop {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("{TEMP_PREFIX}{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!(
                "Failed to remove staging directory {}: {e}",
                self.0.display()
            );
        }
    }
}

/// Store one incoming file and return its verified hash.
fn receive_to_staging(
    reader: &mut impl Read,
    path: &Path,
    expected_name: Option<&str>,
) -> io::Result<[u8; 32]> {
    let header: FileHeader = read_header(reader)?;
    let name = relative_path(&header.name)?;
    if name.components().count() != 1
        || expected_name.is_some_and(|expected| header.name != expected)
        || header.chunks != header.size.div_ceil(CHUNK_SIZE as u64)
    {
        return Err(invalid("Invalid file header"));
    }
    let mut output = BufWriter::new(OpenOptions::new().write(true).create_new(true).open(path)?);
    let mut hasher = Sha256::new();
    let mut remaining = header.size;
    let mut buffer = [0; CHUNK_SIZE];
    while remaining > 0 {
        let count = remaining.min(CHUNK_SIZE as u64) as usize;
        reader.read_exact(&mut buffer[..count])?;
        hasher.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
        remaining -= count as u64;
    }
    output.flush()?;
    let mut expected = [0; 32];
    reader.read_exact(&mut expected)?;
    let actual: [u8; 32] = hasher.finalize().into();
    if actual != expected {
        return Err(invalid(format!("{} was damaged in transit", header.name)));
    }
    Ok(actual)
}

/// Whether a destination exists. Fails if it is anything but a regular file.
fn destination_exists(destination: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if !metadata.file_type().is_file() => Err(invalid(format!(
            "Destination is not a regular file: {}",
            destination.display()
        ))),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn ensure_folder_path(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    let mut current = root.to_path_buf();
    match fs::symlink_metadata(&current) {
        Ok(metadata) if !metadata.file_type().is_dir() => {
            return Err(invalid("Destination folder is not a directory"));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(&current)?,
        Err(e) => return Err(e),
    }
    if let Some(parent) = relative.parent() {
        for component in parent.components() {
            current.push(component.as_os_str());
            match fs::symlink_metadata(&current) {
                Ok(metadata) if !metadata.file_type().is_dir() => {
                    return Err(invalid("Destination path is not a directory"));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&current)?,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(root.join(relative))
}

/// Keeps copies of files that a sync replaces or removes.
#[derive(Clone, Debug)]
pub struct BackupStore {
    root: PathBuf,
}

#[derive(Serialize)]
struct BackupEntry {
    file: String,
    original: String,
}

impl BackupStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Folder holding the numbered backups of a game.
    pub fn game_dir(&self, id: &str) -> PathBuf {
        let name: String = id
            .chars()
            .take(40)
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let hash = hex(&Sha256::digest(id.as_bytes())[..4]);
        self.root.join(format!("{name}-{hash}"))
    }

    /// Existing backups, oldest first. They are numbered because a handheld's clock may be wrong.
    fn list(&self, id: &str) -> io::Result<Vec<(u64, PathBuf)>> {
        let mut backups = Vec::new();
        match fs::read_dir(self.game_dir(id)) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let number = name.split_once('-').and_then(|(n, _)| n.parse().ok());
                    if let Some(number) = number.filter(|_| entry.path().is_dir()) {
                        backups.push((number, entry.path()));
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        backups.sort();
        Ok(backups)
    }

    /// Copy the files into a new backup and return the path of each copy.
    fn save(&self, id: &str, files: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let number = self.list(id)?.last().map_or(1, |(number, _)| number + 1);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        let dir = self.game_dir(id).join(format!("{number:06}-{time}"));
        fs::create_dir_all(&dir)?;
        let mut copies = Vec::with_capacity(files.len());
        let mut manifest = Vec::with_capacity(files.len());
        for (index, path) in files.iter().enumerate() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let name = format!("{index}-{name}");
            let copy = dir.join(&name);
            copy_synced(path, &copy)?;
            manifest.push(BackupEntry {
                file: name,
                original: path.display().to_string(),
            });
            copies.push(copy);
        }
        let manifest = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
        write_atomic(&dir.join("backup.json"), &manifest)?;
        sync_dir(&self.game_dir(id));
        Ok(copies)
    }

    fn prune(&self, id: &str) -> io::Result<()> {
        let backups = self.list(id)?;
        for (_, path) in &backups[..backups.len().saturating_sub(BACKUPS_PER_GAME)] {
            fs::remove_dir_all(path)?;
        }
        Ok(())
    }
}

/// Local data for one game: a single file or folder, or a set of labelled files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataSource {
    Path(PathBuf),
    Files(Vec<(String, PathBuf)>),
}

impl DataSource {
    pub fn paths(&self) -> Vec<&Path> {
        match self {
            Self::Path(path) => vec![path],
            Self::Files(files) => files.iter().map(|(_, path)| path.as_path()).collect(),
        }
    }

    /// The files that exist now, by label or relative path, or `None` if there is no data.
    fn entries(&self) -> io::Result<Option<(u8, Vec<(String, PathBuf)>)>> {
        match self {
            Self::Path(path) => {
                let kind = match fs::symlink_metadata(path) {
                    Ok(metadata) => metadata.file_type(),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(e) => return Err(e),
                };
                if kind.is_file() {
                    Ok(Some((KIND_FILE, vec![(String::new(), path.clone())])))
                } else if kind.is_dir() {
                    let mut names = Vec::new();
                    collect_files(path, path, &mut names)?;
                    names.sort();
                    let mut files = Vec::with_capacity(names.len());
                    for name in names {
                        let file = path.join(relative_path(&name)?);
                        files.push((name, file));
                    }
                    Ok(Some((KIND_FOLDER, files)))
                } else {
                    Err(invalid(format!(
                        "Not a regular file or directory: {}",
                        path.display()
                    )))
                }
            }
            Self::Files(files) => {
                let mut existing = Vec::with_capacity(files.len());
                for file in files {
                    if destination_exists(&file.1)? {
                        existing.push(file.clone());
                    }
                }
                Ok((!existing.is_empty()).then_some((KIND_FILES, existing)))
            }
        }
    }

    /// Labels that exist now when this is a set of files.
    pub fn present_labels(&self) -> io::Result<Vec<String>> {
        Ok(match self.entries()? {
            Some((KIND_FILES, files)) => files.into_iter().map(|(label, _)| label).collect(),
            _ => Vec::new(),
        })
    }

    /// Fingerprint of the current contents, or `None` if there is no data.
    pub fn digest(&self) -> io::Result<Option<String>> {
        let Some((kind, files)) = self.entries()? else {
            return Ok(None);
        };
        let mut hasher = Sha256::new();
        hasher.update([kind]);
        for (name, path) in files {
            hasher.update((name.len() as u64).to_be_bytes());
            hasher.update(name.as_bytes());
            hasher.update(hash_file(&path)?);
        }
        Ok(Some(hex(&hasher.finalize())))
    }

    /// Send the data, returning how many listed files do not exist here.
    pub fn send(&self, writer: &mut impl Write) -> Result<usize, TransferError> {
        let entries = self
            .entries()
            .and_then(|entries| entries.ok_or_else(|| invalid("There is nothing to send")));
        let (kind, files) = match entries {
            Ok(entries) => entries,
            Err(e) => {
                let reason = e.to_string();
                writer.write_all(&[KIND_FAILED])?;
                write_header(writer, &reason)?;
                writer.flush()?;
                return Err(TransferError::Item(reason));
            }
        };
        writer.write_all(&[kind])?;
        if kind != KIND_FILE {
            let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
            write_header(writer, &names)?;
        }
        for (_, path) in &files {
            send_file(writer, path)?;
        }
        writer.flush()?;
        Ok(match self {
            Self::Path(_) => 0,
            Self::Files(listed) => listed.len() - files.len(),
        })
    }

    /// Receive and verify the data in temporary storage without changing any destination.
    pub fn receive(
        &self,
        reader: &mut impl Read,
        temp_store: &Path,
    ) -> Result<StagedData, TransferError> {
        let mut kind = [0];
        reader.read_exact(&mut kind)?;
        let mut staged = StagedData {
            dir: StagingDir::new(temp_store)?,
            files: Vec::new(),
            folder: None,
            absent: Vec::new(),
        };
        match (kind[0], self) {
            (KIND_FAILED, _) => return Err(TransferError::Item(read_header(reader)?)),
            (KIND_FILE, Self::Path(path)) => staged.receive_file(reader, path.clone(), None)?,
            (KIND_FOLDER, Self::Path(root)) => {
                let relative = read_folder_entries(reader)?;
                for path in &relative {
                    let name = file_name(path)?;
                    staged.receive_file(reader, root.join(path), Some(&name))?;
                }
                staged.folder = Some((root.clone(), relative));
            }
            (KIND_FILES, Self::Files(files)) => {
                let labels: Vec<String> = read_header(reader)?;
                let mut seen = HashSet::new();
                for label in &labels {
                    if !files.iter().any(|(known, _)| known == label) {
                        return Err(invalid(format!("Unexpected file label: {label}")).into());
                    }
                    if !seen.insert(label) {
                        return Err(invalid(format!("Duplicate file label: {label}")).into());
                    }
                }
                if labels.is_empty() {
                    return Err(invalid("Sender did not provide any files").into());
                }
                for label in &labels {
                    for (_, path) in files.iter().filter(|(known, _)| known == label) {
                        staged.receive_file(reader, path.clone(), None)?;
                    }
                }
                staged.absent = files
                    .iter()
                    .filter(|(label, _)| !seen.contains(label))
                    .map(|(_, path)| path.clone())
                    .collect();
            }
            _ => return Err(invalid("Invalid transfer type").into()),
        }
        Ok(staged)
    }
}

fn read_folder_entries(reader: &mut impl Read) -> io::Result<Vec<PathBuf>> {
    let entries: Vec<String> = read_header(reader)?;
    let mut seen = HashSet::new();
    let mut paths = Vec::with_capacity(entries.len());
    for entry in entries {
        let path = relative_path(&entry)?;
        if !seen.insert(path.clone()) {
            return Err(invalid("Duplicate folder entry"));
        }
        paths.push(path);
    }
    for path in &paths {
        if path
            .ancestors()
            .skip(1)
            .any(|ancestor| seen.contains(ancestor))
        {
            return Err(invalid("Folder entries conflict"));
        }
    }
    Ok(paths)
}

#[derive(Debug)]
struct StagedFile {
    path: PathBuf,
    destination: PathBuf,
    hash: [u8; 32],
}

/// Verified data in temporary storage, ready to install.
#[derive(Debug)]
pub struct StagedData {
    dir: StagingDir,
    files: Vec<StagedFile>,
    /// Destination folder and the relative paths within it.
    folder: Option<(PathBuf, Vec<PathBuf>)>,
    /// Destinations of listed files that the sender does not have.
    absent: Vec<PathBuf>,
}

impl StagedData {
    /// How many listed files the sender did not have.
    pub fn missing(&self) -> usize {
        self.absent.len()
    }

    fn receive_file(
        &mut self,
        reader: &mut impl Read,
        destination: PathBuf,
        expected_name: Option<&str>,
    ) -> io::Result<()> {
        let path = self.dir.0.join(self.files.len().to_string());
        let hash = receive_to_staging(reader, &path, expected_name)?;
        self.files.push(StagedFile {
            path,
            destination,
            hash,
        });
        Ok(())
    }

    /// Back up and replace the destinations, undoing every change if any of them fails.
    /// Files the sender does not have are moved to the backup, so that an old save state
    /// cannot be loaded over a newer save. Returns how many were moved.
    pub fn install(self, backups: &BackupStore, id: &str) -> io::Result<usize> {
        if let Some((root, relative)) = &self.folder {
            if relative.is_empty() {
                ensure_folder_path(root, Path::new(""))?;
            }
            for path in relative {
                ensure_folder_path(root, path)?;
            }
        }
        // Every step that is likely to fail happens before the first change.
        let mut old = Vec::new();
        let mut replacements = Vec::new();
        for file in &self.files {
            let exists = destination_exists(&file.destination)?;
            if exists && hash_file(&file.destination)? == file.hash {
                continue;
            }
            if exists {
                old.push(file.destination.clone());
            }
            let parent = parent_dir(&file.destination);
            fs::create_dir_all(parent)?;
            let staging = StagingDir::new(parent)?;
            copy_synced(&file.path, &staging.0.join("file"))?;
            replacements.push((staging, file.destination.clone()));
        }
        let mut removals = Vec::new();
        for path in &self.absent {
            if destination_exists(path)? {
                old.push(path.clone());
                removals.push(path.clone());
            }
        }
        let copies = backups.save(id, &old)?;

        let mut changed: Vec<&Path> = Vec::new();
        let result = (|| {
            for (staging, destination) in &replacements {
                fs::rename(staging.0.join("file"), destination)
                    .map_err(|e| explain_in_use(e, destination))?;
                changed.push(destination);
            }
            for path in &removals {
                fs::remove_file(path).map_err(|e| explain_in_use(e, path))?;
                changed.push(path);
            }
            Ok(())
        })();
        let mut error: Option<io::Error> = result.err();
        if let Some(cause) = &error {
            let mut message = format!("Could not replace files, so nothing was changed: {cause}");
            for path in &changed {
                let copy = old.iter().position(|o| o == path).map(|i| &copies[i]);
                let undone = match copy {
                    Some(copy) => restore(copy, path),
                    None => fs::remove_file(path),
                };
                if let Err(e) = undone {
                    message = format!(
                        "Could not replace files ({cause}) or restore {} ({e}); backups are in {}",
                        path.display(),
                        backups.game_dir(id).display()
                    );
                }
            }
            error = Some(io::Error::new(cause.kind(), message));
        }
        for path in &changed {
            sync_dir(parent_dir(path));
        }
        if let Some(error) = error {
            return Err(error);
        }
        if let Err(e) = backups.prune(id) {
            eprintln!("Could not remove old backups of {id}: {e}");
        }
        Ok(removals.len())
    }
}

/// Windows does not allow replacing a file that another program has open, and reports it
/// as "Access is denied" or a sharing violation.
fn explain_in_use(error: io::Error, path: &Path) -> io::Error {
    if !cfg!(windows) || !matches!(error.raw_os_error(), Some(5 | 32)) {
        return error;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    io::Error::new(
        error.kind(),
        format!(
            "{name} is probably open in another program. Close the emulator and sync again ({error})"
        ),
    )
}

fn restore(copy: &Path, destination: &Path) -> io::Result<()> {
    let staging = StagingDir::new(parent_dir(destination))?;
    let temporary = staging.0.join("file");
    copy_synced(copy, &temporary)?;
    fs::rename(temporary, destination)
}

/// A comparable form of a path that may not exist yet. Ignores case, as SD cards and Windows do.
fn path_key(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved = absolute
        .ancestors()
        .find_map(|ancestor| {
            let base = fs::canonicalize(ancestor).ok()?;
            Some(match absolute.strip_prefix(ancestor) {
                Ok(rest) if !rest.as_os_str().is_empty() => base.join(rest),
                _ => base,
            })
        })
        .unwrap_or(absolute);
    PathBuf::from(resolved.to_string_lossy().to_lowercase())
}

/// Whether two paths are the same, or one is a folder containing the other.
pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    let (a, b) = (path_key(a), path_key(b));
    a.starts_with(&b) || b.starts_with(&a)
}

pub fn sources_overlap(a: &DataSource, b: &DataSource) -> bool {
    a.paths()
        .iter()
        .any(|a| b.paths().iter().any(|b| paths_overlap(a, b)))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn a_file_open_in_an_emulator_is_kept_and_explained() {
        let dir = std::env::temp_dir().join(format!("syncer-in-use-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (new, save) = (dir.join("new.sav"), dir.join("game.sav"));
        fs::write(&new, "new").unwrap();
        fs::write(&save, "old").unwrap();
        let mut data = Vec::new();
        DataSource::Path(new).send(&mut data).unwrap();
        let install = || {
            DataSource::Path(save.clone())
                .receive(&mut data.as_slice(), &dir.join("temp"))
                .unwrap()
                .install(&BackupStore::new(dir.join("backups")), "game")
        };

        // Share reading and writing, but not deleting, as most programs do.
        let emulator = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&save)
            .unwrap();
        let error = install().unwrap_err().to_string();
        assert!(error.contains("game.sav is probably open"), "{error}");
        assert_eq!(fs::read(&save).unwrap(), b"old");

        drop(emulator);
        install().unwrap();
        assert_eq!(fs::read(&save).unwrap(), b"new");
        fs::remove_dir_all(&dir).unwrap();
    }
}
