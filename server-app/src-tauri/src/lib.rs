mod history;
mod network;

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use syncer_client::transfer::{self, BackupStore, DataSource};
use tauri::{Manager, State};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Game {
    name: String,
    #[serde(default)]
    file_id: String,
    /// Single file or folder. Empty when `files` is used.
    #[serde(default)]
    data_path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<GameFile>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct GameFile {
    /// Identifies the file on both devices, whatever it is named on each.
    label: String,
    path: String,
}

impl Game {
    fn source(&self) -> DataSource {
        if self.files.is_empty() {
            DataSource::Path(PathBuf::from(&self.data_path))
        } else {
            DataSource::Files(
                self.files
                    .iter()
                    .map(|file| (file.label.clone(), PathBuf::from(&file.path)))
                    .collect(),
            )
        }
    }
}

fn games_file(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("games.json"))
}

fn read_games(path: &Path) -> Result<Vec<Game>, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("Invalid game list: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("Could not read games: {e}")),
    }
}

fn validate_games(games: &[Game]) -> Result<(), String> {
    let mut ids = HashSet::new();
    for game in games {
        if game.name.trim().is_empty() {
            return Err("Game names cannot be empty".into());
        }
        if game.data_path.trim().is_empty() == game.files.is_empty() {
            return Err("Each game needs either one path or a list of files".into());
        }
        let mut labels = HashSet::new();
        let mut paths = HashSet::new();
        for file in &game.files {
            if file.label.is_empty()
                || file.label.trim() != file.label
                || !labels.insert(&file.label)
            {
                return Err(format!(
                    "File labels for {} must be nonempty and unique",
                    game.name
                ));
            }
            if file.path.trim().is_empty() || !paths.insert(Path::new(&file.path)) {
                return Err(format!(
                    "File paths for {} must be nonempty and unique",
                    game.name
                ));
            }
        }
        if !game.file_id.is_empty() {
            if game.file_id.trim() != game.file_id || !ids.insert(&game.file_id) {
                return Err(
                    "File IDs must be unique and cannot have surrounding whitespace".into(),
                );
            }
        }
    }
    Ok(())
}

fn write_games(path: &Path, games: &[Game]) -> Result<(), String> {
    validate_games(games)?;
    let json = serde_json::to_vec_pretty(games).map_err(|e| e.to_string())?;
    transfer::write_atomic(path, &json).map_err(|e| format!("Could not save games: {e}"))
}

/// Reject a location that another game already syncs, since each would overwrite the other.
fn check_overlap(games: &[Game], index: usize) -> Result<(), String> {
    let source = games[index].source();
    for (other, game) in games.iter().enumerate() {
        if other != index && transfer::sources_overlap(&source, &game.source()) {
            return Err(format!(
                "{} already syncs the same file, or a folder that overlaps it",
                game.name
            ));
        }
    }
    Ok(())
}

#[tauri::command]
fn load_games(
    app: tauri::AppHandle,
    state: State<'_, network::ServerState>,
) -> Result<Vec<Game>, String> {
    let _guard = state.games_lock.lock().map_err(|e| e.to_string())?;
    read_games(&games_file(&app)?)
}

#[tauri::command]
fn add_game(
    app: tauri::AppHandle,
    state: State<'_, network::ServerState>,
    game: Game,
) -> Result<Game, String> {
    if game.file_id.is_empty() {
        return Err("File ID cannot be empty".into());
    }
    let _guard = state.games_lock.lock().map_err(|e| e.to_string())?;
    let path = games_file(&app)?;
    let mut games = read_games(&path)?;
    games.push(game.clone());
    check_overlap(&games, games.len() - 1)?;
    write_games(&path, &games)?;
    Ok(game)
}

#[tauri::command]
fn set_game_file_id(
    app: tauri::AppHandle,
    state: State<'_, network::ServerState>,
    index: usize,
    name: String,
    data_path: String,
    file_id: String,
) -> Result<Game, String> {
    if file_id.is_empty() {
        return Err("File ID cannot be empty".into());
    }
    let _guard = state.games_lock.lock().map_err(|e| e.to_string())?;
    let path = games_file(&app)?;
    let mut games = read_games(&path)?;
    let game = games.get_mut(index).ok_or("Game no longer exists")?;
    if game.name != name || game.data_path != data_path {
        return Err("Game list changed; reload before assigning the file ID".into());
    }
    if !game.file_id.is_empty() && game.file_id != file_id {
        return Err("Game already has a file ID; reload the game list".into());
    }
    game.file_id = file_id;
    let updated = game.clone();
    write_games(&path, &games)?;
    Ok(updated)
}

fn replace_sources(
    games: &mut [Game],
    index: usize,
    previous: &Game,
    data_path: String,
    files: Vec<GameFile>,
) -> Result<Game, String> {
    let game = games.get_mut(index).ok_or("Game no longer exists")?;
    if game != previous {
        return Err("Game list changed; restart Syncer before editing this game".into());
    }
    game.data_path = data_path;
    game.files = files;
    Ok(game.clone())
}

#[tauri::command]
fn set_game_sources(
    app: tauri::AppHandle,
    state: State<'_, network::ServerState>,
    index: usize,
    previous: Game,
    data_path: String,
    files: Vec<GameFile>,
) -> Result<Game, String> {
    let _guard = state.games_lock.lock().map_err(|e| e.to_string())?;
    let path = games_file(&app)?;
    let mut games = read_games(&path)?;
    let updated = replace_sources(&mut games, index, &previous, data_path, files)?;
    check_overlap(&games, index)?;
    write_games(&path, &games)?;
    Ok(updated)
}

fn take_game(games: &mut Vec<Game>, index: usize, previous: &Game) -> Result<(), String> {
    if games.get(index) != Some(previous) {
        return Err("Game list changed; restart Syncer before deleting this game".into());
    }
    games.remove(index);
    Ok(())
}

/// Remove a game from the list. Its data, backups and sync history are kept.
#[tauri::command]
fn delete_game(
    app: tauri::AppHandle,
    state: State<'_, network::ServerState>,
    index: usize,
    previous: Game,
) -> Result<(), String> {
    let _guard = state.games_lock.lock().map_err(|e| e.to_string())?;
    let path = games_file(&app)?;
    let mut games = read_games(&path)?;
    take_game(&mut games, index, &previous)?;
    write_games(&path, &games)
}

#[tauri::command]
fn tailscale_status(
    state: State<'_, network::ServerState>,
) -> Result<network::TailscaleStatus, String> {
    network::status(&state)
}

#[tauri::command]
async fn start_tailscale(state: State<'_, network::ServerState>) -> Result<(), String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || network::start_tailscale(&state))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn client_connection_status(state: State<'_, network::ServerState>) -> Result<bool, String> {
    network::connected(&state)
}

fn prepare_plan(
    plan: &[(String, bool)],
    supplied: &[Game],
    saved: &[Game],
) -> Result<Vec<(bool, DataSource)>, String> {
    validate_games(saved)?;
    let mut selected = HashMap::new();
    for game in supplied {
        if game.file_id.is_empty() || selected.insert(game.file_id.as_str(), game).is_some() {
            return Err("Selected file IDs must be nonempty and unique".into());
        }
    }
    if selected.len() != plan.len() {
        return Err("Game plan does not match the selected games".into());
    }
    let mut seen = HashSet::new();
    let mut paths: Vec<(bool, DataSource)> = Vec::with_capacity(plan.len());
    for (id, client_sends) in plan {
        if !seen.insert(id) {
            return Err(format!("Duplicate file ID in game plan: {id}"));
        }
        let submitted = selected
            .get(id.as_str())
            .ok_or_else(|| format!("Missing selected game: {id}"))?;
        let game = saved
            .iter()
            .find(|game| game.file_id == *id)
            .ok_or_else(|| format!("Unknown file ID: {id}"))?;
        if *submitted != game {
            return Err(format!("Game {id} changed; reload the game list"));
        }
        let source = game.source();
        if !client_sends {
            let digest = source
                .digest()
                .map_err(|e| format!("Cannot send {}: {e}", game.name))?;
            if digest.is_none() {
                return Err(format!("Cannot send {}: its files do not exist", game.name));
            }
        }
        if let Some((_, other)) = paths
            .iter()
            .zip(plan)
            .find(|((_, other), _)| transfer::sources_overlap(other, &source))
        {
            return Err(format!(
                "{} and {id} sync the same file or overlapping folders",
                other.0
            ));
        }
        paths.push((*client_sends, source));
    }
    Ok(paths)
}

struct ActiveTransfer {
    app: tauri::AppHandle,
    state: network::ServerState,
}

impl Drop for ActiveTransfer {
    fn drop(&mut self) {
        network::finish_connection(&self.app, &self.state);
    }
}

#[tauri::command]
async fn submit_game_plan(
    app: tauri::AppHandle,
    state: State<'_, network::ServerState>,
    game_plan: Vec<(String, bool)>,
    games: Vec<Game>,
) -> Result<String, String> {
    let state = state.inner().clone();
    let saved = {
        let _guard = state.games_lock.lock().map_err(|e| e.to_string())?;
        read_games(&games_file(&app)?)?
    };
    let paths = prepare_plan(&game_plan, &games, &saved)?;
    let encoded_plan = network::encode_plan(&game_plan, &paths)?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let storage = network::Storage {
        temp: app
            .path()
            .app_cache_dir()
            .map_err(|e| e.to_string())?
            .join("transfers"),
        backups: BackupStore::new(data_dir.join("backups")),
        history: history::history_file(&data_dir),
        timeout: network::IO_TIMEOUT,
    };
    let mut stream = network::take_connection(&state)?;
    tauri::async_runtime::spawn_blocking(move || {
        let active = ActiveTransfer { app, state };
        let result = network::transfer(&mut stream, encoded_plan, &paths, &storage, |conflicts| {
            network::ask_approval(&active.app, &active.state, conflicts)
        });
        match result {
            // Cancelling after the last game has no effect.
            Ok(report) if report.failed == 0 => Ok(report.to_string()),
            Ok(report) if network::was_cancelled(&active.state) => {
                Ok(format!("Sync cancelled. {report}"))
            }
            Ok(report) => Ok(report.to_string()),
            Err(_) if network::was_cancelled(&active.state) => Ok("Sync cancelled.".into()),
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn cancel_sync(state: State<'_, network::ServerState>) -> Result<(), String> {
    network::cancel(&state)
}

/// Continue a sync that is waiting on conflicts, replacing only the approved games.
#[tauri::command]
fn answer_conflicts(
    state: State<'_, network::ServerState>,
    approved: Vec<String>,
) -> Result<(), String> {
    network::answer_approval(&state, approved)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(network::ServerState::default())
        .setup(|app| {
            network::start_monitor(
                app.handle().clone(),
                app.state::<network::ServerState>().inner().clone(),
            );
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_games,
            add_game,
            set_game_file_id,
            set_game_sources,
            delete_game,
            tailscale_status,
            start_tailscale,
            client_connection_status,
            submit_game_plan,
            answer_conflicts,
            cancel_sync
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("syncer-games-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn preserves_legacy_games_and_rejects_duplicate_ids() {
        let dir = TestDir::new();
        let path = dir.0.join("games.json");
        fs::write(&path, r#"[{"name":"Old","dataPath":"/old"}]"#).unwrap();
        let mut games = read_games(&path).unwrap();
        assert_eq!(games[0].file_id, "");
        games[0].file_id = "old-id".into();
        games.push(Game {
            name: "New".into(),
            file_id: "new-id".into(),
            data_path: "/new".into(),
            files: vec![],
        });
        write_games(&path, &games).unwrap();
        assert_eq!(read_games(&path).unwrap(), games);
        games[1].file_id = "old-id".into();
        assert!(write_games(&path, &games).is_err());
        assert_eq!(read_games(&path).unwrap()[1].file_id, "new-id");
    }

    #[test]
    fn converts_a_game_to_a_validated_file_set() {
        let dir = TestDir::new();
        let path = dir.0.join("games.json");
        fs::write(
            &path,
            r#"[{"name":"Game","fileId":"id","dataPath":"/Game.srm"}]"#,
        )
        .unwrap();
        let file = |label: &str, name: &str| GameFile {
            label: label.into(),
            path: dir.0.join(name).to_str().unwrap().into(),
        };
        let files = vec![file("srm", "Game.srm"), file("state", "Game.state")];
        let mut games = read_games(&path).unwrap();
        let previous = games[0].clone();
        let updated =
            replace_sources(&mut games, 0, &previous, String::new(), files.clone()).unwrap();
        write_games(&path, &games).unwrap();
        assert_eq!(read_games(&path).unwrap(), [updated.clone()]);
        assert!(replace_sources(&mut games, 0, &previous, String::new(), files).is_err());

        let plan = vec![("id".into(), false)];
        assert!(prepare_plan(&plan, &games, &games).is_err());
        fs::write(dir.0.join("Game.srm"), b"save").unwrap();
        assert_eq!(
            prepare_plan(&plan, &games, &games).unwrap(),
            [(false, updated.source())]
        );

        for files in [
            vec![],
            vec![file("srm", "a"), file("srm", "b")],
            vec![file("srm", "a"), file("state", "a")],
            vec![file(" ", "a")],
        ] {
            games[0].files = files;
            assert!(validate_games(&games).is_err());
        }
        games[0].files = vec![file("srm", "a")];
        games.push(Game {
            name: "Folder".into(),
            file_id: "folder".into(),
            data_path: dir.0.to_str().unwrap().into(),
            files: vec![],
        });
        assert!(check_overlap(&games, 1).unwrap_err().contains("Game"));
        games[1].data_path = dir.0.join("elsewhere").to_str().unwrap().into();
        check_overlap(&games, 1).unwrap();
        games.pop();
        games[0].data_path = "/both".into();
        assert!(validate_games(&games).is_err());
    }

    #[test]
    fn deletes_only_the_expected_game_and_keeps_its_data() {
        let dir = TestDir::new();
        let path = dir.0.join("games.json");
        let save = dir.0.join("Game.sav");
        fs::write(&save, b"save").unwrap();
        // Two entries for the same file, which is a reason to delete one.
        let game = |id: &str| Game {
            name: "Game".into(),
            file_id: id.into(),
            data_path: save.to_str().unwrap().into(),
            files: vec![],
        };
        write_games(&path, &[game("Game"), game("game"), game("")]).unwrap();

        let mut games = read_games(&path).unwrap();
        assert!(take_game(&mut games, 1, &game("Game")).is_err());
        assert!(take_game(&mut games, 3, &game("game")).is_err());
        assert_eq!(games.len(), 3);
        take_game(&mut games, 0, &game("Game")).unwrap();
        take_game(&mut games, 1, &game("")).unwrap();
        write_games(&path, &games).unwrap();
        assert_eq!(read_games(&path).unwrap(), [game("game")]);
        assert_eq!(fs::read(&save).unwrap(), b"save");

        take_game(&mut games, 0, &game("game")).unwrap();
        write_games(&path, &games).unwrap();
        assert!(read_games(&path).unwrap().is_empty());
    }

    #[test]
    fn resolves_only_matching_saved_game_paths() {
        let dir = TestDir::new();
        let source = dir.0.join("source");
        fs::write(&source, b"save").unwrap();
        let game = Game {
            name: "Game".into(),
            file_id: "game-id".into(),
            data_path: source.to_str().unwrap().into(),
            files: vec![],
        };
        let plan = vec![("game-id".into(), false)];
        assert_eq!(
            prepare_plan(&plan, &[game.clone()], &[game.clone()]).unwrap(),
            vec![(false, DataSource::Path(source))]
        );
        let mut changed = game.clone();
        changed.data_path = "/different".into();
        assert!(prepare_plan(&plan, &[changed], &[game.clone()]).is_err());
        assert!(
            prepare_plan(
                &[("unknown".into(), true)],
                &[game.clone()],
                &[game.clone()]
            )
            .is_err()
        );
        assert!(
            prepare_plan(
                &[("game-id".into(), true), ("game-id".into(), false)],
                &[game.clone(), game.clone()],
                &[game]
            )
            .is_err()
        );
    }
}
