use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

const MAX_FRAME_SIZE: usize = 1024 * 1024;
pub const VERSION: u8 = 2;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DataKind {
    File,
    Folder,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PlanItem {
    pub file_id: String,
    pub client_sends: bool,
    pub kind: Option<DataKind>,
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GamePlan {
    pub version: u8,
    pub items: Vec<PlanItem>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PlanResponse {
    pub version: u8,
    pub accepted: Vec<bool>,
}

pub fn write_frame(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let data = serde_json::to_vec(value).map_err(io::Error::other)?;
    if data.len() > MAX_FRAME_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Plan frame too large",
        ));
    }
    writer.write_all(&(data.len() as u32).to_be_bytes())?;
    writer.write_all(&data)?;
    writer.flush()
}

pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<T> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Plan frame too large",
        ));
    }
    let mut data = vec![0; length];
    reader.read_exact(&mut data)?;
    serde_json::from_slice(&data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
