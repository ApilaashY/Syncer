use std::fs;
use std::io::{Cursor, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;
use syncer_client::connection::{self, ClientConfig};
use syncer_client::protocol::{self, DataKind, GamePlan, PlanItem, PlanResponse};
use syncer_client::transfer;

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

#[test]
fn transfers_files_at_chunk_boundaries_and_to_a_different_name() {
    let dir = TestDir::new();
    let source = dir.0.join("original.sav");
    let target = dir.0.join("destination/renamed.sav");
    for size in [0, 1, 4096, 4097, 8192] {
        let content = vec![42; size];
        fs::write(&source, &content).unwrap();
        let mut bytes = Vec::new();
        transfer::send_data(&mut bytes, &source).unwrap();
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
        assert_eq!(payload, content);
        transfer::receive_data(&mut Cursor::new(bytes), &target, &dir.0.join("temp")).unwrap();
        assert_eq!(fs::read(&target).unwrap(), content);
    }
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
    let mut bytes = Vec::new();
    transfer::send_data(&mut bytes, &source).unwrap();
    let mut wire = Cursor::new(&bytes);
    let mut kind = [0];
    wire.read_exact(&mut kind).unwrap();
    assert_eq!(kind, [1]);
    assert_eq!(
        read_json(&mut wire),
        serde_json::json!(["first", "nested/second"])
    );
    transfer::receive_data(&mut Cursor::new(bytes), &target, &dir.0.join("temp")).unwrap();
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
    let mut bytes = Vec::new();
    transfer::send_data(&mut bytes, &source).unwrap();
    bytes.pop();
    let error =
        transfer::receive_data(&mut Cursor::new(bytes), &target, &dir.0.join("temp")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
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
    let mut bytes = Vec::new();
    transfer::send_data(&mut bytes, &source).unwrap();
    bytes.pop();
    let error =
        transfer::receive_data(&mut Cursor::new(bytes), &target, &dir.0.join("temp")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
    assert_eq!(fs::read(target).unwrap(), b"original");
}

#[test]
fn transfers_an_empty_folder() {
    let dir = TestDir::new();
    let source = dir.0.join("source");
    let target = dir.0.join("target");
    fs::create_dir(&source).unwrap();
    let mut bytes = Vec::new();
    transfer::send_data(&mut bytes, &source).unwrap();
    transfer::receive_data(&mut Cursor::new(bytes), &target, &dir.0.join("temp")).unwrap();
    assert!(target.is_dir());
}

#[test]
fn rejects_unsafe_folder_paths_and_invalid_headers() {
    let dir = TestDir::new();
    for entry in ["../escape", "/absolute", "sub/../../escape", "sub\\file"] {
        let mut bytes = vec![1];
        bytes.extend(framed_json(&serde_json::json!([entry])));
        let error = transfer::receive_data(
            &mut Cursor::new(bytes),
            &dir.0.join("dest"),
            &dir.0.join("temp"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{entry}");
    }
    let mut bytes = vec![0];
    bytes.extend(framed_json(&serde_json::json!({
        "name": "file",
        "chunks": 0,
        "size": 1
    })));
    let error = transfer::receive_data(
        &mut Cursor::new(bytes),
        &dir.0.join("dest"),
        &dir.0.join("temp"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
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
    let mut bytes = Vec::new();
    transfer::send_data(&mut bytes, &source).unwrap();
    symlink(&outside, target.join("nested")).unwrap();
    assert!(transfer::receive_data(&mut Cursor::new(bytes), &target, &dir.0.join("temp")).is_err());
    assert!(!outside.join("file").exists());

    symlink(&outside, source.join("link")).unwrap();
    assert!(transfer::send_data(&mut Vec::new(), &source).is_err());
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
            let plan = GamePlan {
                version: protocol::VERSION,
                items: vec![
                    PlanItem {
                        file_id: "new-id".into(),
                        client_sends: false,
                        kind: Some(DataKind::File),
                        name: Some("source.sav".into()),
                    },
                    PlanItem {
                        file_id: "skip-id".into(),
                        client_sends: true,
                        kind: None,
                        name: None,
                    },
                ],
            };
            protocol::write_frame(&mut stream, &plan).unwrap();
            let response: PlanResponse = protocol::read_frame(&mut stream).unwrap();
            assert_eq!(response.accepted, [true, false]);
            transfer::send_data(&mut stream, &server_source).unwrap();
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
fn waits_for_game_plan_beyond_read_timeout() {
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
        thread::sleep(Duration::from_millis(150));
        protocol::write_frame(
            &mut stream,
            &GamePlan {
                version: protocol::VERSION,
                items: vec![],
            },
        )
        .unwrap();
        let response: PlanResponse = protocol::read_frame(&mut stream).unwrap();
        assert!(response.accepted.is_empty());
    });
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(25)))
        .unwrap();
    assert_eq!(
        connection::sync(&mut stream, &path, &mut config, |_| panic!(
            "unexpected prompt"
        ))
        .unwrap(),
        "Synced 0 item(s); skipped 0"
    );
    assert_eq!(
        stream.read_timeout().unwrap(),
        Some(Duration::from_millis(25))
    );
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
        protocol::write_frame(
            &mut stream,
            &GamePlan {
                version: protocol::VERSION,
                items: vec![PlanItem {
                    file_id: "unsafe".into(),
                    client_sends: false,
                    kind: Some(DataKind::File),
                    name: Some("../escape".into()),
                }],
            },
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
    let mut item = PlanItem {
        file_id: "x".into(),
        client_sends: true,
        kind: Some(DataKind::File),
        name: None,
    };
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
    let error = transfer::receive_data(
        &mut Cursor::new(bytes),
        &dir.0.join("dest"),
        &dir.0.join("temp"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
}
