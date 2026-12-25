use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use syncer_client::connection::{self, PathRequest};
use syncer_client::protocol::DataKind;

const ROOT: &str = "/mnt/SDCARD";
const SYSTEM: &str = "/mnt/SDCARD/.tmp_update";
static NEXT_MENU: AtomicU64 = AtomicU64::new(0);

struct MenuDir(PathBuf);

impl MenuDir {
    fn new() -> io::Result<Self> {
        loop {
            let id = NEXT_MENU.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("syncer-menu-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for MenuDir {
    fn drop(&mut self) {
        for name in ["choices", "result"] {
            if let Err(error) = fs::remove_file(self.0.join(name)) {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("Could not clean up menu file: {error}");
                }
            }
        }
        if let Err(error) = fs::remove_dir(&self.0) {
            eprintln!("Could not clean up menu directory: {error}");
        }
    }
}

fn menu(title: &str, labels: &[String]) -> io::Result<Option<usize>> {
    let dir = MenuDir::new()?;
    let choices = dir.0.join("choices");
    let result = dir.0.join("result");
    let lines: Vec<String> = labels
        .iter()
        .enumerate()
        .map(|(index, label)| format!("{}: {}", index + 1, label.escape_default()))
        .collect();
    fs::write(&choices, lines.join("\n"))?;
    let status = Command::new(Path::new(SYSTEM).join("bin/st"))
        .current_dir(SYSTEM)
        .args([
            "-q",
            "-e",
            "/bin/sh",
            "-c",
            "/bin/sh \"$1\" -t \"$2\" -b 'A: select, START: cancel' < \"$3\" > \"$4\"",
            "syncer",
        ])
        .arg(Path::new(SYSTEM).join("script/shellect.sh"))
        .arg(title.escape_default().to_string())
        .arg(&choices)
        .arg(&result)
        .status()?;
    #[cfg(unix)]
    let killed = {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(9)
    };
    #[cfg(not(unix))]
    let killed = false;
    if status.code() == Some(137) || killed {
        return Ok(None);
    }
    if !status.success() {
        return Err(io::Error::other(format!("OnionOS menu failed: {status}")));
    }
    let selected = fs::read_to_string(result)?;
    if selected.is_empty() {
        return Ok(None);
    }
    lines
        .iter()
        .position(|line| line == &selected)
        .map(Some)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid OnionOS menu selection"))
}

enum Choice {
    Parent,
    Directory(PathBuf),
    Select(PathBuf),
    Skip,
}

pub fn choose(item: &PathRequest) -> io::Result<Option<PathBuf>> {
    choose_with(item, Path::new(ROOT), menu)
}

fn choose_with(
    item: &PathRequest,
    root: &Path,
    mut menu: impl FnMut(&str, &[String]) -> io::Result<Option<usize>>,
) -> io::Result<Option<PathBuf>> {
    if item.first {
        let labels = vec!["Add file ID".to_string(), "Skip".to_string()];
        if menu(&format!("Unknown ID: {}", item.file_id), &labels)? != Some(0) {
            return Ok(None);
        }
    }
    let root = root.to_path_buf();
    let mut current = item
        .start
        .clone()
        .filter(|start| start.starts_with(&root) && start.is_dir())
        .unwrap_or_else(|| root.clone());
    let prompt = match &item.label {
        Some(label) => format!("Choose {label} file"),
        None => "Choose path".to_string(),
    };
    loop {
        let mut labels = Vec::new();
        let mut choices = Vec::new();
        if current != root {
            labels.push(".. (parent folder)".into());
            choices.push(Choice::Parent);
        }

        if item.kind != Some(DataKind::File) {
            labels.push("Use this folder".into());
            choices.push(Choice::Select(current.clone()));
        }
        if !item.client_sends || item.label.is_some() {
            if let Some(name) = &item.name {
                labels.push(format!("Use here: {name}"));
                choices.push(Choice::Select(current.join(name)));
            }
        }
        let mut entries = fs::read_dir(&current)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let kind = entry.file_type()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() {
                labels.push(format!("{name}/"));
                choices.push(Choice::Directory(entry.path()));
            } else if kind.is_file() && item.kind != Some(DataKind::Folder) {
                labels.push(name);
                choices.push(Choice::Select(entry.path()));
            }
        }
        labels.push("Skip".into());
        choices.push(Choice::Skip);
        let Some(index) = menu(&format!("{prompt}: {}", current.display()), &labels)? else {
            return Ok(None);
        };
        match choices.swap_remove(index) {
            Choice::Parent => {
                current = current.parent().unwrap_or(&root).to_path_buf();
            }
            Choice::Directory(path) => current = path,
            Choice::Skip => return Ok(None),
            Choice::Select(path) => {
                if let Err(error) = connection::validate_mapping(item, &path) {
                    menu(&format!("Invalid path: {error}"), &["Continue".into()])?;
                    continue;
                }
                if !item.client_sends && path.exists() {
                    let confirm = vec!["Overwrite or merge".into(), "Choose another path".into()];
                    if menu("Existing data may be changed", &confirm)? != Some(0) {
                        continue;
                    }
                }
                return Ok(Some(path));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syncer_client::protocol::PlanItem;
    use std::collections::VecDeque;

    #[test]
    fn selects_incoming_folder_or_existing_source() {
        let root = MenuDir::new().unwrap();
        let subfolder = root.0.join("sub");
        fs::create_dir(&subfolder).unwrap();
        let source = subfolder.join("save.sav");
        fs::write(&source, b"save").unwrap();

        let incoming = PlanItem {
            file_id: "incoming".into(),
            client_sends: false,
            kind: Some(DataKind::Folder),
            name: Some("new-folder".into()),
            files: vec![],
        };
        let mut selections = VecDeque::from([
            "Add file ID",
            "Use this folder",
            "Choose another path",
            "Use here: new-folder",
        ]);
        let selected = choose_with(&PathRequest::from(&incoming), &root.0, |_, labels| {
            let wanted = selections.pop_front().unwrap();
            Ok(labels.iter().position(|label| label == wanted))
        })
        .unwrap();
        assert_eq!(selected, Some(root.0.join("new-folder")));

        let outgoing = PlanItem {
            file_id: "outgoing".into(),
            client_sends: true,
            kind: Some(DataKind::File),
            name: None,
            files: vec![],
        };
        let mut selections = VecDeque::from(["Add file ID", "sub/", "save.sav"]);
        let selected = choose_with(&PathRequest::from(&outgoing), &root.0, |_, labels| {
            let wanted = selections.pop_front().unwrap();
            Ok(labels.iter().position(|label| label == wanted))
        })
        .unwrap();
        assert_eq!(selected, Some(source.clone()));
        fs::remove_file(source).unwrap();
        fs::remove_dir(subfolder).unwrap();
    }

    #[test]
    fn set_file_starts_in_suggested_folder_and_may_not_exist() {
        let root = MenuDir::new().unwrap();
        let subfolder = root.0.join("states");
        fs::create_dir(&subfolder).unwrap();
        let request = PathRequest {
            file_id: "game".into(),
            label: Some("png".into()),
            first: false,
            client_sends: true,
            kind: Some(DataKind::File),
            name: Some("Emerald.state.auto.png".into()),
            start: Some(subfolder.clone()),
            taken: vec![],
        };
        let selected = choose_with(&request, &root.0, |_, labels| {
            Ok(labels
                .iter()
                .position(|label| label == "Use here: Emerald.state.auto.png"))
        })
        .unwrap();
        assert_eq!(selected, Some(subfolder.join("Emerald.state.auto.png")));
        fs::remove_dir(subfolder).unwrap();
    }

    #[test]
    fn declining_returns_no_mapping() {
        let root = MenuDir::new().unwrap();
        let item = PlanItem {
            file_id: "skip".into(),
            client_sends: true,
            kind: None,
            name: None,
            files: vec![],
        };
        assert!(
            choose_with(&PathRequest::from(&item), &root.0, |_, _| Ok(Some(1)))
                .unwrap()
                .is_none()
        );
    }
}
