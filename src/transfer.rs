use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const CHUNK_SIZE: usize = 4096;
const MAX_HEADER_SIZE: usize = 1024 * 1024;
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

/// Send a file or folder, beginning with a one-byte type marker.
pub fn send_data(writer: &mut impl Write, path: &Path) -> io::Result<()> {
    let kind = fs::symlink_metadata(path)?.file_type();
    if kind.is_file() {
        writer.write_all(&[0])?;
        send_file(writer, path)
    } else if kind.is_dir() {
        writer.write_all(&[1])?;
        send_folder(writer, path)
    } else {
        Err(invalid("Only regular files and directories can be sent"))
    }
}

/// Send a file header followed by exactly the advertised file bytes.
pub fn send_file(writer: &mut impl Write, path: &Path) -> io::Result<()> {
    check_regular_file(path)?;
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let header = FileHeader {
        name: file_name(path)?,
        chunks: size.div_ceil(CHUNK_SIZE as u64),
        size,
    };
    write_header(writer, &header)?;
    let mut reader = BufReader::new(file);
    let mut remaining = size;
    let mut buffer = [0; CHUNK_SIZE];
    while remaining > 0 {
        let count = remaining.min(CHUNK_SIZE as u64) as usize;
        reader.read_exact(&mut buffer[..count])?;
        writer.write_all(&buffer[..count])?;
        remaining -= count as u64;
    }
    writer.flush()
}

fn collect_files(root: &Path, dir: &Path, files: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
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

/// Send a list of relative file paths, followed by each file in list order.
pub fn send_folder(writer: &mut impl Write, path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.file_type().is_dir() {
        return Err(invalid("Not a directory"));
    }
    let mut files = Vec::new();
    collect_files(path, path, &mut files)?;
    files.sort();
    write_header(writer, &files)?;
    for file in files {
        send_file(writer, &path.join(relative_path(&file)?))?;
    }
    writer.flush()
}

struct StagingDir(PathBuf);

impl StagingDir {
    fn new(parent: &Path) -> io::Result<Self> {
        fs::create_dir_all(parent)?;
        loop {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".syncer-{}-{id}", std::process::id()));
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

fn receive_to_staging(
    reader: &mut impl Read,
    path: &Path,
    expected_name: Option<&str>,
) -> io::Result<()> {
    let header: FileHeader = read_header(reader)?;
    let name = relative_path(&header.name)?;
    if name.components().count() != 1
        || expected_name.is_some_and(|expected| header.name != expected)
        || header.chunks != header.size.div_ceil(CHUNK_SIZE as u64)
    {
        return Err(invalid("Invalid file header"));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut output = BufWriter::new(OpenOptions::new().write(true).create_new(true).open(path)?);
    let mut remaining = header.size;
    let mut buffer = [0; CHUNK_SIZE];
    while remaining > 0 {
        let count = remaining.min(CHUNK_SIZE as u64) as usize;
        reader.read_exact(&mut buffer[..count])?;
        output.write_all(&buffer[..count])?;
        remaining -= count as u64;
    }
    output.flush()
}

fn check_destination(destination: &Path) -> io::Result<()> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            Err(invalid(format!(
                "Destination is not a regular file: {}",
                destination.display()
            )))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn install_file(staged: &Path, destination: &Path) -> io::Result<()> {
    check_destination(destination)?;
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let staging = StagingDir::new(parent)?;
    let replacement = staging.0.join("file");
    fs::copy(staged, &replacement)?;
    fs::rename(replacement, destination)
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

/// Receive a file or folder into temporary storage before installing it.
pub fn receive_data(
    reader: &mut impl Read,
    destination: &Path,
    temp_store: &Path,
) -> io::Result<()> {
    let mut kind = [0];
    reader.read_exact(&mut kind)?;
    match kind[0] {
        0 => receive_file(reader, destination, temp_store),
        1 => receive_folder(reader, destination, temp_store),
        _ => Err(invalid("Invalid transfer type")),
    }
}

/// Receive a file into temporary storage, then replace the exact destination.
pub fn receive_file(
    reader: &mut impl Read,
    destination: &Path,
    temp_store: &Path,
) -> io::Result<()> {
    let staging = StagingDir::new(temp_store)?;
    let file = staging.0.join("file");
    receive_to_staging(reader, &file, None)?;
    install_file(&file, destination)
}

/// Stage the entire folder before merging its files into the destination.
pub fn receive_folder(
    reader: &mut impl Read,
    destination: &Path,
    temp_store: &Path,
) -> io::Result<()> {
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

    let staging = StagingDir::new(temp_store)?;
    for path in &paths {
        let name = file_name(path)?;
        receive_to_staging(reader, &staging.0.join(path), Some(&name))?;
    }
    if paths.is_empty() {
        ensure_folder_path(destination, Path::new(""))?;
    }
    for path in paths {
        let target = ensure_folder_path(destination, &path)?;
        install_file(&staging.0.join(&path), &target)?;
    }
    Ok(())
}

/// Local data for one game: a single file or folder, or a set of labelled files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataSource {
    Path(PathBuf),
    Files(Vec<(String, PathBuf)>),
}

impl DataSource {
    /// Send the data, returning how many listed files do not exist here.
    pub fn send(&self, writer: &mut impl Write) -> io::Result<usize> {
        match self {
            Self::Path(path) => send_data(writer, path).map(|()| 0),
            Self::Files(files) => send_files(writer, files),
        }
    }

    /// Receive the data, returning how many listed files the sender did not have.
    pub fn receive(&self, reader: &mut impl Read, temp_store: &Path) -> io::Result<usize> {
        match self {
            Self::Path(path) => receive_data(reader, path, temp_store).map(|()| 0),
            Self::Files(files) => receive_files(reader, files, temp_store),
        }
    }
}

pub fn summary(count: usize, skipped: usize, missing: usize) -> String {
    let mut message = format!("Synced {count} item(s); skipped {skipped}");
    if missing > 0 {
        message.push_str(&format!(
            "; {missing} listed file(s) did not exist on the sender"
        ));
    }
    message
}

/// Return the listed files that exist. Fails if none do, or if any is not a regular file.
pub fn existing_files(files: &[(String, PathBuf)]) -> io::Result<Vec<&(String, PathBuf)>> {
    let mut existing = Vec::with_capacity(files.len());
    for file in files {
        match check_regular_file(&file.1) {
            Ok(()) => existing.push(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    if existing.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "None of the listed files exist",
        ));
    }
    Ok(existing)
}

/// Send a type marker and the labels of the files that exist, then each file.
fn send_files(writer: &mut impl Write, files: &[(String, PathBuf)]) -> io::Result<usize> {
    let existing = existing_files(files)?;
    writer.write_all(&[2])?;
    let labels: Vec<&str> = existing.iter().map(|(label, _)| label.as_str()).collect();
    write_header(writer, &labels)?;
    for (_, path) in &existing {
        send_file(writer, path)?;
    }
    writer.flush()?;
    Ok(files.len() - existing.len())
}

/// Stage every file before installing any, using this device's path for each label.
fn receive_files(
    reader: &mut impl Read,
    files: &[(String, PathBuf)],
    temp_store: &Path,
) -> io::Result<usize> {
    let mut kind = [0];
    reader.read_exact(&mut kind)?;
    if kind[0] != 2 {
        return Err(invalid("Expected a set of files"));
    }
    let labels: Vec<String> = read_header(reader)?;
    let mut seen = HashSet::new();
    let mut destinations = Vec::with_capacity(labels.len());
    for label in &labels {
        let (_, path) = files
            .iter()
            .find(|(known, _)| known == label)
            .ok_or_else(|| invalid(format!("Unexpected file label: {label}")))?;
        if !seen.insert(label) {
            return Err(invalid(format!("Duplicate file label: {label}")));
        }
        check_destination(path)?;
        destinations.push(path);
    }
    if destinations.is_empty() {
        return Err(invalid("Sender did not provide any files"));
    }
    let staging = StagingDir::new(temp_store)?;
    let staged = |index: usize| staging.0.join(index.to_string());
    for index in 0..destinations.len() {
        receive_to_staging(reader, &staged(index), None)?;
    }
    for (index, destination) in destinations.iter().enumerate() {
        install_file(&staged(index), destination)?;
    }
    Ok(files.len() - destinations.len())
}
