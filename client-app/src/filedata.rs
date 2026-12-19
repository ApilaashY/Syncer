use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::fs;
use std::time::{SystemTime};
use std::fmt::Write;
use serde::{Serialize, Deserialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct FileMetadata {
    pub name: String,
    pub hash: String,
    pub modified_time: u64, // Unix timestamp in seconds
}


fn get_file_hash(path: &str) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192]; // 8 KB buffer

    loop {
        let bytes_read = file.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }

    let result = hasher.finalize();
    let mut hex_string = String::with_capacity(result.len() * 2);
    for byte in result {
        write!(&mut hex_string, "{:02x}", byte).unwrap();
    }
    Ok(hex_string)
}

fn get_modified_time(path: &str) -> io::Result<SystemTime> {
    let metadata = fs::metadata(path)?;
    metadata.modified()
}

pub fn get_file_metadata(path: &str) -> io::Result<FileMetadata> {
    let name = path.to_string();
    let hash = match get_file_hash(path) {
        Ok(h) => h,
        Err(_) => "0".to_string(),
    };
    let modified_time = match get_modified_time(path) {
        Ok(t) => t,
        Err(_) => SystemTime::UNIX_EPOCH,
    };
    let modified_time: Result<std::time::Duration, std::time::SystemTimeError> = modified_time.duration_since(SystemTime::UNIX_EPOCH);
    let modified_time = match modified_time {
        Ok(duration) => duration.as_secs(),
        Err(_) => 0,
    };

    Ok(FileMetadata {
        name,
        hash,
        modified_time,
    })
}

pub fn serialize(data: &FileMetadata) -> serde_json::Result<String> {
    // Echo the data back
    let mut payload = match serde_json::to_string(data) {
        Ok(json) => json,
        Err(e) => {
            eprintln!("JSON serialization error: {e}");
            return Err(e);
        }
    };
    payload.push('\n');
    Ok(payload)
}

pub fn _deserialize(data: &str) -> serde_json::Result<FileMetadata> {
    serde_json::from_str(data)
}
