use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

const MAX_FRAME_SIZE: usize = 1024 * 1024;
pub const VERSION: u8 = 4;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DataKind {
    File,
    Folder,
    /// Several labelled files, each mapped to its own path on each device.
    Files,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PlanFile {
    pub label: String,
    /// File name on the server, used to suggest a name on the client.
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PlanItem {
    pub file_id: String,
    pub client_sends: bool,
    pub kind: Option<DataKind>,
    pub name: Option<String>,
    /// Nonempty only when `kind` is `Files`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<PlanFile>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GamePlan {
    pub version: u8,
    pub items: Vec<PlanItem>,
}

/// The client's answer for one planned item, describing its current data.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ItemReply {
    pub accepted: bool,
    /// Why the item cannot be synced. `None` if the user chose to skip it.
    pub reason: Option<String>,
    /// Fingerprint of the client's data, or `None` if it does not exist.
    pub digest: Option<String>,
    /// Labels that exist on the client when the item is a set of files.
    #[serde(default)]
    pub present: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PlanResponse {
    pub version: u8,
    pub items: Vec<ItemReply>,
}

/// Sent by the receiver once an item is safely stored, or could not be.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ItemResult {
    pub error: Option<String>,
    /// Fingerprint of the receiver's data after installing.
    pub digest: Option<String>,
    /// Old files moved to the backup because the sender does not have them.
    pub moved: usize,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Message {
    Plan(GamePlan),
    Response(PlanResponse),
    /// Whether to transfer each planned item, sent once conflicts are resolved.
    Decision(Vec<bool>),
    Result(ItemResult),
    /// The server has seen every result, so the client may disconnect.
    Done,
    /// Ignored by the reader. Shows that a busy peer is still alive.
    KeepAlive,
}

pub fn write_message(writer: &mut impl Write, message: &Message) -> io::Result<()> {
    write_frame(writer, message)
}

/// Read the next message other than `KeepAlive`.
pub fn read_message(reader: &mut impl Read) -> io::Result<Message> {
    loop {
        match read_frame(reader) {
            Ok(Message::KeepAlive) => {}
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("Unexpected message; update Syncer on both devices ({e})"),
                ));
            }
            Err(e) => return Err(explain_connection_error(e)),
            result => return result,
        }
    }
}

/// Replace unhelpful system messages for a lost connection, keeping the kind of error.
pub fn explain_connection_error(error: io::Error) -> io::Error {
    let message = match error.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe => "The other device closed the connection",
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            "The other device stopped responding"
        }
        _ => return error,
    };
    io::Error::new(error.kind(), message)
}

pub fn unexpected_message() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Unexpected message order")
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
