use std::fs;
use std::io::{Cursor, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;
use syncer_client::connection::{self, ClientConfig, PathRequest};
use syncer_client::protocol::{
    self, DataKind, GamePlan, ItemReply, ItemResult, Message, PlanFile, PlanItem,
};
use syncer_client::transfer::{BackupStore, DataSource, TransferError};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("syncer-test-{}-{id}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn framed_json(value: &serde_json::Value) -> Vec<u8> {
    let data = serde_json::to_vec(value).unwrap();
    let mut result = (data.len() as u32).to_be_bytes().to_vec();
    result.extend_from_slice(&data);
    result
}

fn read_json(reader: &mut impl Read) -> serde_json::Value {
    let mut length = [0; 4];
    reader.read_exact(&mut length).unwrap();
    let mut data = vec![0; u32::from_be_bytes(length) as usize];
    reader.read_exact(&mut data).unwrap();
    serde_json::from_slice(&data).unwrap()
}

fn send(source: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    DataSource::Path(source.into()).send(&mut bytes).unwrap();
    bytes
}

/// Receive and install into `target`, using `dir` for temporary files and backups.
fn receive(bytes: &[u8], target: &DataSource, dir: &Path) -> Result<usize, TransferError> {
    let staged = target.receive(&mut Cursor::new(bytes), &dir.join("temp"))?;
    staged
        .install(&backups(dir), "game")
        .map_err(|e| TransferError::Item(e.to_string()))
}

fn error_kind(error: &TransferError) -> ErrorKind {
    match error {
        TransferError::Connection(e) => e.kind(),
        TransferError::Item(reason) => panic!("connection should have failed, not {reason}"),
    }
}

fn backups(dir: &Path) -> BackupStore {
    BackupStore::new(dir.join("backups"))
}

/// Contents of every file in the game's backups, oldest backup first.
fn backed_up(dir: &Path) -> Vec<Vec<u8>> {
    let Ok(entries) = fs::read_dir(backups(dir).game_dir("game")) else {
        return Vec::new();
    };
    let mut folders: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
    folders.sort();
    let mut contents = Vec::new();
    for folder in folders {
        let mut files: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap() != "backup.json")
            .collect();
        files.sort();
        contents.extend(files.iter().map(|file| fs::read(file).unwrap()));
    }
    contents
}

/// Send a plan and return the client's replies after approving everything it accepted.
fn negotiate(stream: &mut TcpStream, items: Vec<PlanItem>) -> Vec<ItemReply> {
    let plan = GamePlan {
        version: protocol::VERSION,
        items,
    };
    protocol::write_message(stream, &Message::Plan(plan)).unwrap();
    let Message::Response(response) = protocol::read_message(stream).unwrap() else {
        panic!("expected a response");
    };
    let decision = response.items.iter().map(|item| item.accepted).collect();
    protocol::write_message(stream, &Message::Decision(decision)).unwrap();
    response.items
}

fn read_result(stream: &mut TcpStream) -> ItemResult {
    match protocol::read_message(stream).unwrap() {
        Message::Result(result) => result,
        other => panic!("expected a result, got {other:?}"),
    }
}

#[test]
fn transfers_files_at_chunk_boundaries_and_to_a_different_name() {
    let dir = TestDir::new();
    let source = dir.0.join("original.sav");
    let target = dir.0.join("destination/renamed.sav");
    for size in [0, 1, 4096, 4097, 8192] {
        let content = vec![42; size];
        fs::write(&source, &content).unwrap();
        let bytes = send(&source);
        let mut wire = Cursor::new(&bytes);
        let mut kind = [0];
        wire.read_exact(&mut kind).unwrap();
        assert_eq!(kind, [0]);
        assert_eq!(
            read_json(&mut wire),
            serde_json::json!({
                "name": "original.sav",
                "chunks": size.div_ceil(4096),
                "size": size
            })
        );
        let mut payload = Vec::new();
        wire.read_to_end(&mut payload).unwrap();
        assert_eq!(payload.len(), size + 32);
        assert_eq!(payload[..size], content);
        receive(&bytes, &DataSource::Path(target.clone()), &dir.0).unwrap();
        assert_eq!(fs::read(&target).unwrap(), content);
    }
}

#[test]
fn damaged_data_is_rejected_and_replaced_data_is_backed_up() {
    let dir = TestDir::new();
    let source = dir.0.join("source.sav");
    let target = dir.0.join("target.sav");
    let destination = DataSource::Path(target.clone());
    fs::write(&source, b"new save").unwrap();
    fs::write(&target, b"old save").unwrap();
    let mut bytes = send(&source);
    let last_data_byte = bytes.len() - 33;
    bytes[last_data_byte] ^= 1;
    assert!(receive(&bytes, &destination, &dir.0).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"old save");

    // Installing the same data again must not push older backups out.
    for _ in 0..2 {
        receive(&send(&source), &destination, &dir.0).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new save");
        assert_eq!(backed_up(&dir.0), [b"old save"]);
    }

    for number in 0..12 {
        fs::write(&source, [number]).unwrap();
        receive(&send(&source), &destination, &dir.0).unwrap();
    }
    let kept = backed_up(&dir.0);
    assert_eq!(kept.len(), 10);
    assert_eq!(kept.last().unwrap(), &[10]);
}

#[test]
fn failed_set_is_rolled_back() {
    let dir = TestDir::new();
    let set = |folder: &str| {
        DataSource::Files(
            ["new", "srm", "state"]
                .map(|label| (label.to_string(), dir.0.join(folder).join(label)))
                .to_vec(),
        )
    };
    for (folder, labels) in [("a", &["new", "srm", "state"][..]), ("b", &["srm", "state"])] {
        fs::create_dir(dir.0.join(folder)).unwrap();
        for label in labels {
            fs::write(dir.0.join(folder).join(label), folder).unwrap();
        }
    }
    let mut bytes = Vec::new();
    set("a").send(&mut bytes).unwrap();

    // Hold the last file open as an emulator would, so that only its replacement fails.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(dir.0.join("b/state"))
            .unwrap();
        let error = receive(&bytes, &set("b"), &dir.0).unwrap_err();
        assert!(format!("{error:?}").contains("nothing was changed"));
        assert!(!dir.0.join("b/new").exists());
        assert_eq!(fs::read(dir.0.join("b/srm")).unwrap(), b"b");
        assert_eq!(fs::read(dir.0.join("b/state")).unwrap(), b"b");
        drop(held);
    }
    receive(&bytes, &set("b"), &dir.0).unwrap();
    for label in ["new", "srm", "state"] {
        assert_eq!(fs::read(dir.0.join("b").join(label)).unwrap(), b"a");
    }
    // No temporary folders are left behind.
    assert_eq!(fs::read_dir(dir.0.join("b")).unwrap().count(), 3);
}

#[test]
fn merges_nested_folder_and_keeps_unrelated_files() {
    let dir = TestDir::new();
    let source = dir.0.join("source");
    let target = dir.0.join("destination");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::write(source.join("first"), b"new").unwrap();
    fs::write(source.join("nested/second"), b"nested").unwrap();
    fs::write(target.join("first"), b"old").unwrap();
    fs::write(target.join("keep"), b"untouched").unwrap();
    // Left behind by an interrupted sync, so it must not be copied.
    fs::create_dir(source.join(".syncer-1-0")).unwrap();
    fs::write(source.join(".syncer-1-0/file"), b"leftover").unwrap();
    let bytes = send(&source);
    let mut wire = Cursor::new(&bytes);
    let mut kind = [0];
    wire.read_exact(&mut kind).unwrap();
    assert_eq!(kind, [1]);
    assert_eq!(
        read_json(&mut wire),
        serde_json::json!(["first", "nested/second"])
    );
    receive(&bytes, &DataSource::Path(target.clone()), &dir.0).unwrap();
    assert_eq!(fs::read(target.join("first")).unwrap(), b"new");
    assert_eq!(fs::read(target.join("nested/second")).unwrap(), b"nested");
    assert_eq!(fs::read(target.join("keep")).unwrap(), b"untouched");
}

#[test]
fn interrupted_folder_does_not_install_any_files() {
    let dir = TestDir::new();
    let source = dir.0.join("source");
    let target = dir.0.join("destination");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::write(source.join("a"), b"new a").unwrap();
    fs::write(source.join("b"), b"new b").unwrap();
    fs::write(target.join("a"), b"old a").unwrap();
    let mut bytes = send(&source);
    bytes.pop();
    let error =
        receive(&bytes, &DataSource::Path(target.clone()), &dir.0).unwrap_err();
    assert_eq!(error_kind(&error), ErrorKind::UnexpectedEof);
    assert_eq!(fs::read(target.join("a")).unwrap(), b"old a");
    assert!(!target.join("b").exists());
    assert_eq!(fs::read_dir(dir.0.join("temp")).unwrap().count(), 0);
}

#[test]
fn interrupted_file_preserves_existing_destination() {
    let dir = TestDir::new();
    let source = dir.0.join("source");
    let target = dir.0.join("target");
    fs::write(&source, b"new file").unwrap();
    fs::write(&target, b"original").unwrap();
    let mut bytes = send(&source);
    bytes.pop();
    let error =
        receive(&bytes, &DataSource::Path(target.clone()), &dir.0).unwrap_err();
    assert_eq!(error_kind(&error), ErrorKind::UnexpectedEof);
    assert_eq!(fs::read(target).unwrap(), b"original");
}

#[test]
fn transfers_an_empty_folder() {
    let dir = TestDir::new();
    let source = dir.0.join("source");
    let target = dir.0.join("target");
    fs::create_dir(&source).unwrap();
    let bytes = send(&source);
    receive(&bytes, &DataSource::Path(target.clone()), &dir.0).unwrap();
    assert!(target.is_dir());
}

#[test]
fn rejects_unsafe_folder_paths_and_invalid_headers() {
    let dir = TestDir::new();
    for entry in ["../escape", "/absolute", "sub/../../escape", "sub\\file"] {
        let mut bytes = vec![1];
        bytes.extend(framed_json(&serde_json::json!([entry])));
        let error = receive(&bytes, &DataSource::Path(dir.0.join("dest")), &dir.0)
        .unwrap_err();
        assert_eq!(error_kind(&error), ErrorKind::InvalidData, "{entry}");
    }
    let mut bytes = vec![0];
    bytes.extend(framed_json(&serde_json::json!({
        "name": "file",
        "chunks": 0,
        "size": 1
    })));
    let error = receive(&bytes, &DataSource::Path(dir.0.join("dest")), &dir.0)
    .unwrap_err();
    assert_eq!(error_kind(&error), ErrorKind::InvalidData);
    assert!(!dir.0.join("dest").exists());
}

#[cfg(unix)]
#[test]
fn rejects_symlink_folder_entries_on_both_sides() {
    use std::os::unix::fs::symlink;

    let dir = TestDir::new();
    let source = dir.0.join("source");
    let target = dir.0.join("destination");
    let outside = dir.0.join("outside");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(source.join("nested/file"), b"data").unwrap();
    let bytes = send(&source);
    symlink(&outside, target.join("nested")).unwrap();
    assert!(receive(&bytes, &DataSource::Path(target.clone()), &dir.0).is_err());
    assert!(!outside.join("file").exists());

    symlink(&outside, source.join("link")).unwrap();
    assert!(matches!(
        DataSource::Path(source).send(&mut Vec::new()),
        Err(TransferError::Item(_))
    ));
}

#[test]
fn prompts_for_unknown_ids_and_persists_accepted_mapping() {
    let dir = TestDir::new();
    let config = dir.0.join("config.json");
    let destination = dir.0.join("received.sav");
    let source = dir.0.join("source.sav");
    fs::write(&source, b"saved data").unwrap();

    for existing in [false, true] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        if !existing {
            fs::write(
                &config,
                serde_json::json!({
                    "target-ip": address.to_string(),
                    "tmp-store": dir.0.join("temp"),
                    "saves": [],
                    "custom-setting": "preserved"
                })
                .to_string(),
            )
            .unwrap();
        } else {
            let mut json: serde_json::Value =
                serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
            json["target-ip"] = address.to_string().into();
            fs::write(&config, serde_json::to_vec(&json).unwrap()).unwrap();
        }
        let server_source = source.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let replies = negotiate(
                &mut stream,
                vec![
                    PlanItem {
                        file_id: "new-id".into(),
                        client_sends: false,
                        kind: Some(DataKind::File),
                        name: Some("source.sav".into()),
                        files: vec![],
                    },
                    PlanItem {
                        file_id: "skip-id".into(),
                        client_sends: true,
                        kind: None,
                        name: None,
                        files: vec![],
                    },
                ],
            );
            assert!(replies[0].accepted && !replies[1].accepted);
            DataSource::Path(server_source).send(&mut stream).unwrap();
            assert_eq!(read_result(&mut stream).error, None);
            protocol::write_message(&mut stream, &Message::Done).unwrap();
        });
        let mut child = Command::new(env!("CARGO_BIN_EXE_client-text"))
            .env("SYNCER_CONFIG", &config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = if existing {
            "n\n".to_string()
        } else {
            format!("y\n{}\nn\n", destination.display())
        };
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        server.join().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout.contains("Unknown file ID: new-id"), !existing);
        assert!(stdout.contains("Synced 1 item(s); skipped 1"));
        assert_eq!(fs::read(&destination).unwrap(), b"saved data");
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(saved["custom-setting"], "preserved");
        assert_eq!(saved["saves"].as_array().unwrap().len(), 1);
        assert_eq!(saved["saves"][0]["file_id"], "new-id");
    }
}

#[test]
fn waits_for_a_plan_only_while_the_laptop_is_responding() {
    let dir = TestDir::new();
    let path = dir.0.join("config.json");
    fs::write(
        &path,
        serde_json::json!({"tmp-store": dir.0, "saves": []}).to_string(),
    )
    .unwrap();
    for responding in [true, false] {
        let mut config = ClientConfig::load(&path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            if responding {
                for _ in 0..15 {
                    thread::sleep(Duration::from_millis(100));
                    protocol::write_message(&mut stream, &Message::KeepAlive).unwrap();
                }
                assert!(negotiate(&mut stream, vec![]).is_empty());
                protocol::write_message(&mut stream, &Message::Done).unwrap();
            }
            stream
        });
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(600)))
            .unwrap();
        let result = connection::sync(&mut stream, &path, &mut config, |_| {
            panic!("unexpected prompt")
        });
        if responding {
            assert_eq!(result.unwrap().to_string(), "Synced 0 item(s); skipped 0");
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("stopped responding"), "{error}");
        }
        server.join().unwrap();
    }
}

#[test]
fn retries_until_the_laptop_is_listening() {
    let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = reserved.local_addr().unwrap();
    drop(reserved);
    assert!(connection::connect_with_retry(&address.to_string(), Duration::ZERO).is_err());
    let server = thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        TcpListener::bind(address).unwrap().accept().unwrap();
    });
    connection::connect_with_retry(&address.to_string(), Duration::from_secs(20)).unwrap();
    server.join().unwrap();
}

#[test]
fn rejects_unsafe_suggested_name_before_prompt_or_transfer() {
    let dir = TestDir::new();
    let path = dir.0.join("config.json");
    fs::write(
        &path,
        serde_json::json!({"tmp-store": dir.0, "saves": []}).to_string(),
    )
    .unwrap();
    let mut config = ClientConfig::load(&path).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        protocol::write_message(
            &mut stream,
            &Message::Plan(GamePlan {
                version: protocol::VERSION,
                items: vec![PlanItem {
                    file_id: "unsafe".into(),
                    client_sends: false,
                    kind: Some(DataKind::File),
                    name: Some("../escape".into()),
                    files: vec![],
                }],
            }),
        )
        .unwrap();
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).unwrap(), 0);
    });
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    assert!(
        connection::sync(&mut stream, &path, &mut config, |_| panic!(
            "unexpected prompt"
        ))
        .unwrap_err()
        .to_string()
        .contains("Invalid suggested name")
    );
    drop(stream);
    server.join().unwrap();
}

#[test]
fn rejects_legacy_plan_before_prompt_or_transfer() {
    let dir = TestDir::new();
    let path = dir.0.join("config.json");
    fs::write(
        &path,
        serde_json::json!({"tmp-store": dir.0, "saves": []}).to_string(),
    )
    .unwrap();
    let mut config = ClientConfig::load(&path).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        protocol::write_frame(&mut stream, &serde_json::json!([["old-id", false]])).unwrap();
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).unwrap(), 0);
    });
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    assert!(
        connection::sync(&mut stream, &path, &mut config, |_| panic!(
            "unexpected prompt"
        ))
        .is_err()
    );
    drop(stream);
    server.join().unwrap();
}

#[test]
fn mapping_requires_existing_source_and_matching_destination_type() {
    let dir = TestDir::new();
    let existing = dir.0.join("folder");
    fs::create_dir(&existing).unwrap();
    let mut item = PathRequest::from(&PlanItem {
        file_id: "x".into(),
        client_sends: true,
        kind: Some(DataKind::File),
        name: None,
        files: vec![],
    });
    assert!(connection::validate_mapping(&item, &existing).is_err());
    assert!(connection::validate_mapping(&item, &dir.0.join("missing")).is_err());
    item.client_sends = false;
    assert!(connection::validate_mapping(&item, &dir.0.join("new-file")).is_ok());
}

#[test]
fn rejects_oversized_manifest_before_reading_it() {
    let dir = TestDir::new();
    let mut bytes = vec![1];
    bytes
        .write_all(&(1024u32 * 1024 + 1).to_be_bytes())
        .unwrap();
    let error = receive(&bytes, &DataSource::Path(dir.0.join("dest")), &dir.0).unwrap_err();
    assert_eq!(error_kind(&error), ErrorKind::InvalidData);
}

#[test]
fn file_set_moves_files_missing_from_the_sender_to_backup() {
    let dir = TestDir::new();
    let set = |folder: &str, stem: &str| {
        DataSource::Files(
            ["srm", "state.auto", "state.auto.png"]
                .map(|label| {
                    let path = dir.0.join(folder).join(format!("{stem}.{label}"));
                    (label.to_string(), path)
                })
                .to_vec(),
        )
    };
    let source = set("laptop", "Game");
    let target = set("miyoo", "Emerald");
    fs::create_dir(dir.0.join("laptop")).unwrap();
    let mut bytes = Vec::new();
    assert!(matches!(
        source.send(&mut bytes),
        Err(TransferError::Item(_))
    ));
    // The receiver learns why, and can carry on with the next game.
    assert!(matches!(
        receive(&bytes, &target, &dir.0),
        Err(TransferError::Item(_))
    ));

    fs::write(dir.0.join("laptop/Game.srm"), b"save").unwrap();
    fs::write(dir.0.join("laptop/Game.state.auto"), vec![9; 5000]).unwrap();
    let mut bytes = Vec::new();
    assert_eq!(source.send(&mut bytes).unwrap(), 1);

    let truncated = &bytes[..bytes.len() - 1];
    assert!(receive(truncated, &target, &dir.0).is_err());
    assert!(!dir.0.join("miyoo").exists());

    assert_eq!(receive(&bytes, &target, &dir.0).unwrap(), 0);
    assert_eq!(fs::read(dir.0.join("miyoo/Emerald.srm")).unwrap(), b"save");
    assert!(!dir.0.join("miyoo/Emerald.state.auto.png").exists());

    // An old state must not stay beside a newer save.
    fs::remove_file(dir.0.join("laptop/Game.state.auto")).unwrap();
    let mut bytes = Vec::new();
    assert_eq!(source.send(&mut bytes).unwrap(), 2);
    assert_eq!(receive(&bytes, &target, &dir.0).unwrap(), 1);
    assert!(!dir.0.join("miyoo/Emerald.state.auto").exists());
    assert_eq!(backed_up(&dir.0), [vec![9; 5000]]);

    let other = DataSource::Files(vec![("other".into(), dir.0.join("other.srm"))]);
    assert!(receive(&bytes, &other, &dir.0).is_err());
    assert!(!dir.0.join("other.srm").exists());
}

#[test]
fn converts_single_file_mapping_to_a_set_with_matching_names() {
    let dir = TestDir::new();
    let path = dir.0.join("config.json");
    let old = dir.0.join("Emerald.srm");
    fs::write(
        &path,
        serde_json::json!({
            "tmp-store": dir.0.join("temp"),
            "saves": [{"file_id": "game", "store_url": old}]
        })
        .to_string(),
    )
    .unwrap();
    for prompts in [2, 0] {
        let mut config = ClientConfig::load(&path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let source = dir.0.join("Game.srm");
        fs::write(&source, b"save").unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let file = |label: &str| PlanFile {
                label: label.into(),
                name: format!("Game.{label}"),
            };
            let item = PlanItem {
                file_id: "game".into(),
                client_sends: false,
                kind: Some(DataKind::Files),
                name: None,
                files: vec![file("srm"), file("state.auto")],
            };
            assert!(negotiate(&mut stream, vec![item])[0].accepted);
            DataSource::Files(vec![("srm".into(), source)])
                .send(&mut stream)
                .unwrap();
            assert_eq!(read_result(&mut stream).error, None);
            protocol::write_message(&mut stream, &Message::Done).unwrap();
        });
        let mut stream = TcpStream::connect(address).unwrap();
        let mut names = Vec::new();
        let report = connection::sync(&mut stream, &path, &mut config, |request| {
            assert_eq!(request.position, (names.len() + 1, 2));
            let selected = request
                .start
                .as_ref()
                .unwrap()
                .join(request.name.as_ref().unwrap());
            names.push(request.name.clone().unwrap());
            Ok(Some(selected))
        })
        .unwrap();
        server.join().unwrap();
        assert_eq!(names, ["Emerald.srm", "Emerald.state.auto"][..prompts]);
        assert_eq!((report.synced, report.missing), (1, 1), "{report}");
        assert_eq!(fs::read(&old).unwrap(), b"save");
    }
}

#[test]
fn games_cannot_share_a_location() {
    let dir = TestDir::new();
    let path = dir.0.join("Game.srm");
    let request = PathRequest {
        file_id: "game".into(),
        label: Some("state".into()),
        position: (2, 2),
        client_sends: true,
        kind: None,
        name: None,
        start: None,
        taken: vec![path.clone()],
    };
    assert!(connection::validate_mapping(&request, &path).is_err());
    // SD cards and Windows ignore case, and a folder would include the file.
    assert!(connection::validate_mapping(&request, &dir.0.join("GAME.SRM")).is_err());
    assert!(connection::validate_mapping(&request, &dir.0).is_err());
    assert!(connection::validate_mapping(&request, &dir.0.join("Game.state")).is_ok());
}

/// Regression test: the client used to report success before the laptop had stored anything.
#[test]
fn client_reports_uploads_the_laptop_could_not_store() {
    let dir = TestDir::new();
    let path = dir.0.join("config.json");
    let save = dir.0.join("save.srm");
    fs::write(&save, b"save").unwrap();
    for lose_connection in [false, true] {
        fs::write(
            &path,
            serde_json::json!({
                "tmp-store": dir.0.join("temp"),
                "saves": [{"file_id": "game", "store_url": save}]
            })
            .to_string(),
        )
        .unwrap();
        let mut config = ClientConfig::load(&path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let temp = dir.0.join("server-temp");
        let destination = DataSource::Path(dir.0.join("received"));
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let item = PlanItem {
                file_id: "game".into(),
                client_sends: true,
                kind: Some(DataKind::File),
                name: None,
                files: vec![],
            };
            negotiate(&mut stream, vec![item]);
            destination.receive(&mut stream, &temp).unwrap();
            if !lose_connection {
                let result = ItemResult {
                    error: Some("disk full".into()),
                    digest: None,
                    moved: 0,
                };
                protocol::write_message(&mut stream, &Message::Result(result)).unwrap();
                protocol::write_message(&mut stream, &Message::Done).unwrap();
            }
        });
        let mut stream = TcpStream::connect(address).unwrap();
        let report = connection::sync(&mut stream, &path, &mut config, |_| Ok(None)).unwrap();
        server.join().unwrap();
        assert_eq!((report.synced, report.failed), (0, 1));
        let expected = if lose_connection {
            "not confirmed"
        } else {
            "disk full"
        };
        assert!(report.to_string().contains(expected), "{report}");
    }
}
