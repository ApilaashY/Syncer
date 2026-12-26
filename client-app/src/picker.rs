//! Asks which file or folder on the handheld belongs to a game from the laptop.

use crate::input::Button;
use crate::screen::{Canvas, GLYPH, wrap};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use syncer_client::connection::{self, PathRequest};
use syncer_client::protocol::DataKind;

const ROOT: &str = "/mnt/SDCARD";
/// Where OnionOS keeps saves and save states, relative to the SD card.
const SAVE_FOLDERS: [&str; 2] = ["Saves/CurrentProfile", "Saves"];
const MAX_SEARCHED: usize = 20_000;
const MAX_DEPTH: usize = 6;
const MAX_MATCHES: usize = 4;

const BACKGROUND: u32 = 0x12161F;
const BAR: u32 = 0x1F2737;
const HIGHLIGHT: u32 = 0x3B5BDB;
const TEXT: u32 = 0xF1F3F8;
const MUTED: u32 = 0x9AA7BD;
const FOLDER: u32 = 0xFFD479;
const ACTION: u32 = 0x8CE99A;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Folder,
    File,
    Action,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub label: String,
    /// Explains the row while it is selected.
    pub detail: String,
    pub kind: RowKind,
}

impl Row {
    fn new(kind: RowKind, label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            detail: detail.into(),
            kind,
        }
    }
}

/// A list for the user to choose from.
pub struct View {
    pub title: String,
    pub message: String,
    pub rows: Vec<Row>,
    pub selected: usize,
    pub hints: &'static str,
}

/// Shows a view and waits for the next button.
pub trait Display {
    fn show(&mut self, view: &View) -> io::Result<Button>;
}

/// Shorten text by removing its middle, so that a file's extension stays visible.
fn shorten(text: &str, columns: usize) -> String {
    let characters: Vec<char> = text.chars().collect();
    if characters.len() <= columns {
        return text.to_string();
    }
    let kept = columns.saturating_sub(2);
    let end = kept / 2;
    let start: String = characters[..kept - end].iter().collect();
    let end: String = characters[characters.len() - end..].iter().collect();
    format!("{start}..{end}")
}

pub fn draw(view: &View, width: usize, height: usize) -> Canvas {
    const SCALE: usize = 2;
    const MARGIN: usize = 16;
    const LINE: usize = 22;
    const ROW: usize = 30;
    const CHARACTER: usize = GLYPH * SCALE;
    let columns = width.saturating_sub(2 * MARGIN) / CHARACTER;
    let mut canvas = Canvas::new(width, height, BACKGROUND);

    canvas.rect(0, 0, width, 40, BAR);
    canvas.text(MARGIN, 12, SCALE, TEXT, &shorten(&view.title, columns));
    let mut y = 52;
    for line in wrap(&view.message, columns).iter().take(3) {
        canvas.text(MARGIN, y, SCALE, MUTED, line);
        y += LINE;
    }
    y += 6;

    let footer = height.saturating_sub(36);
    let details = footer.saturating_sub(3 * LINE + 8);
    let visible = (details.saturating_sub(y) / ROW).max(1);
    let first = view
        .selected
        .saturating_sub(visible / 2)
        .min(view.rows.len().saturating_sub(visible));
    for (index, row) in view.rows.iter().enumerate().skip(first).take(visible) {
        let selected = index == view.selected;
        if selected {
            canvas.rect(MARGIN / 2, y, width.saturating_sub(MARGIN), ROW - 2, HIGHLIGHT);
        }
        let color = match row.kind {
            _ if selected => TEXT,
            RowKind::Folder => FOLDER,
            RowKind::File => TEXT,
            RowKind::Action => ACTION,
        };
        canvas.text(MARGIN, y + 6, SCALE, color, &shorten(&row.label, columns));
        y += ROW;
    }

    if let Some(row) = view.rows.get(view.selected) {
        for (index, line) in wrap(&row.detail, columns).iter().take(3).enumerate() {
            canvas.text(MARGIN, details + index * LINE, SCALE, MUTED, line);
        }
    }
    canvas.rect(0, footer, width, height - footer, BAR);
    canvas.text(MARGIN, footer + 10, SCALE, MUTED, view.hints);
    if view.rows.len() > visible {
        let position = format!("{}/{}", view.selected + 1, view.rows.len());
        let x = width.saturating_sub(MARGIN + position.len() * CHARACTER);
        canvas.text(x, footer + 10, SCALE, MUTED, &position);
    }
    canvas
}

/// Let the user choose a row. Returns `None` if they press B.
fn choose_row(display: &mut impl Display, view: &mut View) -> io::Result<Option<usize>> {
    const PAGE: usize = 8;
    let last = view.rows.len().saturating_sub(1);
    loop {
        let selected = view.selected.min(last);
        view.selected = selected;
        view.selected = match display.show(view)? {
            Button::A => return Ok(Some(selected)),
            Button::B => return Ok(None),
            Button::Up if selected == 0 => last,
            Button::Up => selected - 1,
            Button::Down if selected == last => 0,
            Button::Down => selected + 1,
            Button::Left | Button::L1 => selected.saturating_sub(PAGE),
            Button::Right | Button::R1 => (selected + PAGE).min(last),
        };
    }
}

fn show_message(display: &mut impl Display, title: &str, message: String) -> io::Result<()> {
    let mut view = View {
        title: title.into(),
        message,
        rows: vec![Row::new(RowKind::Action, "OK", "")],
        selected: 0,
        hints: "A:OK",
    };
    choose_row(display, &mut view).map(|_| ())
}

struct Entry {
    name: String,
    path: PathBuf,
    folder: bool,
}

/// List a folder, leaving out hidden, special and unreadable entries.
fn list_folder(folder: &Path) -> io::Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = fs::read_dir(folder)?
        .flatten()
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            // A name that is not valid text could not be saved in the configuration.
            let name = entry.file_name().into_string().ok()?;
            let usable = !name.starts_with('.') && (kind.is_dir() || kind.is_file());
            usable.then(|| Entry {
                name,
                path: entry.path(),
                folder: kind.is_dir(),
            })
        })
        .collect();
    entries.sort_by_key(|entry| (!entry.folder, entry.name.to_lowercase()));
    Ok(entries)
}

fn find_entries(folder: &Path, depth: usize, found: &mut Vec<Entry>) {
    // A folder that cannot be read has nothing to suggest.
    for entry in list_folder(folder).unwrap_or_default() {
        if found.len() >= MAX_SEARCHED {
            return;
        }
        let subfolder = entry.folder.then(|| entry.path.clone());
        found.push(entry);
        if let Some(subfolder) = subfolder.filter(|_| depth > 1) {
            find_entries(&subfolder, depth - 1, found);
        }
    }
}

/// Split a file name into its game and the type of data it holds, such as "state.auto".
fn split_name(name: &str) -> (&str, String) {
    let lower = name.to_ascii_lowercase();
    let index = lower.find(".state").or_else(|| lower.rfind('.'));
    let Some(index) = index.filter(|index| *index > 0) else {
        return (name, String::new());
    };
    let kind = match &lower[index + 1..] {
        // Different emulators use different extensions for the same data.
        "sav" | "srm" => "save".to_string(),
        other => other.to_string(),
    };
    (&name[..index], kind)
}

/// Words that identify a game, without regions and other tags in brackets.
fn game_words(name: &str) -> HashSet<String> {
    let mut depth = 0;
    let mut text = String::new();
    for character in name.to_lowercase().chars() {
        match character {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = (depth - 1).max(0),
            _ if depth > 0 => {}
            '\u{e9}' => text.push('e'),
            '\'' => {}
            c => text.push(if c.is_alphanumeric() { c } else { ' ' }),
        }
    }
    text.split_whitespace()
        .filter(|word| !matches!(*word, "the" | "version"))
        .map(str::to_string)
        .collect()
}

/// How well two names match, from 0 to 100, or 101 if they are the same.
fn similarity(wanted: &str, name: &str, folder: bool) -> usize {
    if wanted.eq_ignore_ascii_case(name) {
        return 101;
    }
    let (wanted, name) = if folder {
        (wanted, name)
    } else {
        let (wanted, wanted_kind) = split_name(wanted);
        let (name, kind) = split_name(name);
        if wanted_kind != kind {
            return 0;
        }
        (wanted, name)
    };
    let (wanted, name) = (game_words(wanted), game_words(name));
    let all = wanted.union(&name).count();
    if all == 0 {
        return 0;
    }
    wanted.intersection(&name).count() * 100 / all
}

/// The folder a new file most likely belongs in, based on the last file chosen. OnionOS
/// keeps saves in `saves/<core>` and save states in `states/<core>`.
fn likely_folder(start: &Path, name: &str) -> PathBuf {
    let (from, to) = if name.to_ascii_lowercase().contains(".state") {
        ("saves", "states")
    } else {
        ("states", "saves")
    };
    if let (Some(core), Some(parent)) = (start.file_name(), start.parent()) {
        let is_from = parent
            .file_name()
            .is_some_and(|folder| folder.eq_ignore_ascii_case(from));
        let other = parent.with_file_name(to).join(core);
        if is_from && other.is_dir() {
            return other;
        }
    }
    start.to_path_buf()
}

struct Picker<'a> {
    request: &'a PathRequest,
    root: &'a Path,
}

enum Choice {
    Use(PathBuf),
    Browse,
    Open(PathBuf),
    Skip,
}

impl Picker<'_> {
    fn wants_folder(&self) -> bool {
        self.request.kind == Some(DataKind::Folder)
    }

    /// The name for a file or folder that does not exist yet, if that is allowed.
    fn new_name(&self) -> Option<&str> {
        let allowed = !self.request.client_sends || self.request.label.is_some();
        self.request.name.as_deref().filter(|_| allowed)
    }

    /// A path as the user knows it, without the SD card's mount point.
    fn display_path(&self, path: &Path) -> String {
        let relative = path.strip_prefix(self.root).unwrap_or(path);
        let parts: Vec<_> = relative.iter().map(|part| part.to_string_lossy()).collect();
        if parts.is_empty() {
            "SD card".into()
        } else {
            parts.join("/")
        }
    }

    fn title(&self) -> String {
        let (number, count) = self.request.position;
        if count > 1 {
            format!("{} - file {number} of {count}", self.request.file_id)
        } else {
            format!("New game: {}", self.request.file_id)
        }
    }

    fn describe(&self, path: &Path) -> String {
        let folder = self.display_path(path.parent().unwrap_or(self.root));
        if path.symlink_metadata().is_err() {
            format!("New, in {folder}")
        } else if self.request.client_sends {
            format!("In {folder}")
        } else {
            format!("In {folder}. The laptop's copy will replace it, and a backup is kept.")
        }
    }

    /// Likely locations, best first.
    fn suggestions(&self) -> Vec<PathBuf> {
        let Some(name) = self.request.name.as_deref() else {
            return Vec::new();
        };
        let mut found = Vec::new();
        if let Some(folder) = self.save_folder() {
            find_entries(&folder, MAX_DEPTH, &mut found);
        }
        let mut matches: Vec<(usize, PathBuf)> = found
            .into_iter()
            .filter(|entry| match self.request.kind {
                Some(DataKind::Folder) => entry.folder,
                Some(_) => !entry.folder,
                None => true,
            })
            .map(|entry| (similarity(name, &entry.name, entry.folder), entry.path))
            .filter(|(score, _)| *score >= 50)
            .collect();
        if let (Some(start), Some(name)) = (&self.request.start, self.new_name()) {
            let path = likely_folder(start, name).join(name);
            matches.retain(|(_, other)| *other != path);
            // Just below names that match completely, unless it is already there.
            let score = if path.exists() { 102 } else { 99 };
            matches.push((score, path));
        }
        matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        matches
            .into_iter()
            .map(|(_, path)| path)
            .filter(|path| connection::validate_mapping(self.request, path).is_ok())
            .take(MAX_MATCHES)
            .collect()
    }

    fn save_folder(&self) -> Option<PathBuf> {
        SAVE_FOLDERS
            .iter()
            .map(|folder| self.root.join(folder))
            .find(|folder| folder.is_dir())
    }

    fn first_folder(&self) -> PathBuf {
        self.request
            .start
            .clone()
            .filter(|start| start.starts_with(self.root) && start.is_dir())
            .or_else(|| self.save_folder())
            .unwrap_or_else(|| self.root.to_path_buf())
    }

    fn confirm_skip(&self, display: &mut impl Display) -> io::Result<bool> {
        let mut view = View {
            title: self.title(),
            message: "Skip this game? You will be asked again next time.".into(),
            rows: vec![
                Row::new(RowKind::Action, "Keep choosing", ""),
                Row::new(RowKind::Action, "Skip this game", ""),
            ],
            selected: 0,
            hints: "A:Select B:Back",
        };
        Ok(choose_row(display, &mut view)? == Some(1))
    }

    /// Check a choice, explaining the problem if it cannot be used.
    fn accept(&self, display: &mut impl Display, path: &Path) -> io::Result<bool> {
        match connection::validate_mapping(self.request, path) {
            Ok(()) => Ok(true),
            Err(error) => {
                show_message(display, "Cannot use this", error.to_string())?;
                Ok(false)
            }
        }
    }

    fn run(&self, display: &mut impl Display) -> io::Result<Option<PathBuf>> {
        let what = if self.wants_folder() { "folder" } else { "file" };
        let message = match (&self.request.name, self.request.client_sends) {
            (Some(name), true) => format!("Which {what} here matches \"{name}\" on the laptop?"),
            (Some(name), false) => format!("Where should \"{name}\" from the laptop go?"),
            (None, _) => format!("Which {what} should be sent to the laptop?"),
        };
        let mut rows = Vec::new();
        let mut choices = Vec::new();
        for path in self.suggestions() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let kind = if path.is_dir() {
                RowKind::Folder
            } else {
                RowKind::File
            };
            rows.push(Row::new(kind, name, self.describe(&path)));
            choices.push(Choice::Use(path));
        }
        rows.push(Row::new(
            RowKind::Action,
            "Browse the SD card...",
            "Find it yourself.",
        ));
        choices.push(Choice::Browse);
        rows.push(Row::new(
            RowKind::Action,
            "Skip this game",
            "You will be asked again next time.",
        ));
        choices.push(Choice::Skip);
        let mut view = View {
            title: self.title(),
            message,
            rows,
            selected: 0,
            hints: "A:Select B:Skip",
        };
        loop {
            let choice = choose_row(display, &mut view)?.map(|index| &choices[index]);
            match choice {
                Some(Choice::Use(path)) => {
                    if self.accept(display, path)? {
                        return Ok(Some(path.clone()));
                    }
                }
                Some(Choice::Browse) => {
                    if let Some(path) = self.browse(display)? {
                        return Ok(Some(path));
                    }
                }
                _ => {
                    if self.confirm_skip(display)? {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// Browse folders. Returns `None` when the user goes back from the top folder.
    fn browse(&self, display: &mut impl Display) -> io::Result<Option<PathBuf>> {
        let mut current = self.first_folder();
        let mut came_from: Option<PathBuf> = None;
        loop {
            let entries = match list_folder(&current) {
                Ok(entries) => entries,
                Err(error) => {
                    let message = format!("{}: {error}", self.display_path(&current));
                    show_message(display, "Cannot open this folder", message)?;
                    if current == self.root {
                        return Ok(None);
                    }
                    came_from = Some(current.clone());
                    current = self.parent(&current);
                    continue;
                }
            };
            let mut rows = Vec::new();
            let mut choices = Vec::new();
            // Never offer the SD card itself, since a sync would then cover all of it.
            if !matches!(self.request.kind, Some(DataKind::File)) && current != self.root {
                rows.push(Row::new(
                    RowKind::Action,
                    "Use this folder",
                    self.display_path(&current),
                ));
                choices.push(Choice::Use(current.clone()));
            }
            if let Some(name) = self.new_name() {
                let path = current.join(name);
                if path.symlink_metadata().is_err() {
                    let label = if self.request.client_sends {
                        format!("Will be here as {name}")
                    } else {
                        format!("Save here as {name}")
                    };
                    rows.push(Row::new(RowKind::Action, label, self.describe(&path)));
                    choices.push(Choice::Use(path));
                }
            }
            // Start on a folder, so that pressing A twice cannot choose this one by mistake.
            let mut selected = if entries.first().is_some_and(|entry| entry.folder) {
                rows.len()
            } else {
                0
            };
            for entry in entries {
                if came_from.as_ref() == Some(&entry.path) {
                    selected = rows.len();
                }
                if entry.folder {
                    let label = format!("{}/", entry.name);
                    rows.push(Row::new(RowKind::Folder, label, entry.name));
                    choices.push(Choice::Open(entry.path));
                } else if !self.wants_folder() {
                    let detail = format!("{}\n{}", entry.name, self.describe(&entry.path));
                    rows.push(Row::new(RowKind::File, entry.name, detail));
                    choices.push(Choice::Use(entry.path));
                }
            }
            if rows.is_empty() {
                rows.push(Row::new(RowKind::Action, "(empty)", "Press B to go back."));
                choices.push(Choice::Browse);
            }
            let mut view = View {
                title: self.title(),
                message: self.display_path(&current),
                rows,
                selected,
                hints: "A:Open B:Back L/R:Page",
            };
            loop {
                match choose_row(display, &mut view)?.map(|index| &choices[index]) {
                    Some(Choice::Use(path)) => {
                        if self.accept(display, path)? {
                            return Ok(Some(path.clone()));
                        }
                    }
                    Some(Choice::Open(path)) => {
                        came_from = None;
                        current = path.clone();
                        break;
                    }
                    Some(_) => {}
                    None if current == self.root => return Ok(None),
                    None => {
                        came_from = Some(current.clone());
                        current = self.parent(&current);
                        break;
                    }
                }
            }
        }
    }

    fn parent(&self, folder: &Path) -> PathBuf {
        folder
            .parent()
            .filter(|parent| parent.starts_with(self.root))
            .unwrap_or(self.root)
            .to_path_buf()
    }
}

pub fn choose(request: &PathRequest, display: &mut impl Display) -> io::Result<Option<PathBuf>> {
    let root = Path::new(ROOT);
    Picker { request, root }.run(display)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        /// An SD card laid out like OnionOS.
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("syncer-picker-{}-{id}", std::process::id()));
            for file in [
                "Saves/CurrentProfile/saves/mGBA/Pok\u{e9}mon - Emerald Version (USA, Europe).srm",
                "Saves/CurrentProfile/saves/mGBA/Pokemon - Ruby Version (USA).srm",
                "Saves/CurrentProfile/saves/mGBA/.hidden.srm",
                "Saves/CurrentProfile/states/mGBA/Metroid Fusion (USA).state.auto",
                "Roms/GBA/Pokemon Emerald.gba",
            ] {
                let path = root.join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, "data").unwrap();
            }
            Self(root)
        }

        fn saves(&self) -> PathBuf {
            self.0.join("Saves/CurrentProfile/saves/mGBA")
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// Moves to the row starting with each text in turn and presses A, or B for "<back>".
    struct Script {
        steps: Vec<&'static str>,
        seen: Vec<Vec<String>>,
        /// The row selected when each view was first shown.
        selected: Vec<usize>,
        moving: bool,
    }

    impl Display for Script {
        fn show(&mut self, view: &View) -> io::Result<Button> {
            // Every view must be drawable on both screen sizes.
            draw(view, 640, 480);
            draw(view, 752, 560);
            let labels: Vec<String> = view.rows.iter().map(|row| row.label.clone()).collect();
            if !std::mem::replace(&mut self.moving, true) {
                self.selected.push(view.selected);
            }
            let step = *self.steps.first().expect("no more steps");
            let target = view.rows.iter().position(|row| row.label.starts_with(step));
            let button = match target {
                _ if step == "<back>" => Button::B,
                Some(row) if row == view.selected => Button::A,
                Some(_) => return Ok(Button::Down),
                None => panic!("no row for {step} in {labels:?}"),
            };
            self.steps.remove(0);
            self.moving = false;
            self.seen.push(labels);
            Ok(button)
        }
    }

    fn run(root: &Path, request: &PathRequest, steps: &[&'static str]) -> (Option<PathBuf>, Script) {
        let mut script = Script {
            steps: steps.to_vec(),
            seen: vec![],
            selected: vec![],
            moving: false,
        };
        let path = Picker { request, root }.run(&mut script).unwrap();
        assert!(script.steps.is_empty(), "unused: {:?}", script.steps);
        (path, script)
    }

    fn request(name: &str, client_sends: bool) -> PathRequest {
        PathRequest {
            file_id: "emerald".into(),
            label: None,
            position: (1, 1),
            client_sends,
            kind: Some(DataKind::File),
            name: Some(name.into()),
            start: None,
            taken: vec![],
        }
    }

    #[test]
    fn suggests_the_same_game_despite_a_different_name() {
        let dir = TestDir::new();
        for client_sends in [false, true] {
            let request = request("Pokemon Emerald.sav", client_sends);
            let (path, script) = run(&dir.0, &request, &["Pok\u{e9}mon - Emerald"]);
            assert_eq!(path.unwrap().parent().unwrap(), dir.saves());
            // Neither the other game nor the ROM is suggested.
            assert_eq!(script.seen[0].len(), 3, "{:?}", script.seen);
        }
    }

    #[test]
    fn suggests_the_matching_states_folder_for_the_rest_of_a_set() {
        let dir = TestDir::new();
        let mut request = request("Emerald.state.auto", true);
        request.label = Some("state.auto".into());
        request.position = (2, 3);
        request.start = Some(dir.saves());
        let (path, _) = run(&dir.0, &request, &["Emerald.state.auto"]);
        let states = dir.0.join("Saves/CurrentProfile/states/mGBA");
        assert_eq!(path, Some(states.join("Emerald.state.auto")));
    }

    #[test]
    fn browses_folders_and_goes_back_to_where_it_was() {
        let dir = TestDir::new();
        let (path, script) = run(
            &dir.0,
            &request("New Game.srm", false),
            &[
                "Browse", "states/", "<back>", "saves/", "mGBA/", "Save here as New Game.srm",
            ],
        );
        assert_eq!(path, Some(dir.saves().join("New Game.srm")));
        assert_eq!(script.seen[1], ["Save here as New Game.srm", "saves/", "states/"]);
        // The cursor starts on a folder, and returns to the one that was left.
        assert_eq!(script.selected[1..4], [1, 1, 2]);

        // Backing out of the SD card returns to the suggestions.
        let (path, script) = run(
            &dir.0,
            &request("New Game.srm", true),
            &["Browse", "<back>", "<back>", "<back>", "<back>", "Keep", "Skip", "Skip"],
        );
        assert_eq!(path, None);
        assert_eq!(script.seen[3], ["Roms/", "Saves/"]);
    }

    #[test]
    fn explains_paths_that_cannot_be_used_and_offers_folders() {
        let dir = TestDir::new();
        let mut taken = request("Other.srm", true);
        taken.taken = vec![dir.saves().join("Pokemon - Ruby Version (USA).srm")];
        let ruby = "Pokemon - Ruby";
        let (path, _) = run(
            &dir.0,
            &taken,
            &["Browse", "saves/", "mGBA/", ruby, "OK", "Pok\u{e9}mon"],
        );
        assert!(path.is_some());

        let mut folder = request("mGBA", false);
        folder.kind = Some(DataKind::Folder);
        let (path, _) = run(&dir.0, &folder, &["Browse", "saves/", "mGBA/", "Use this folder"]);
        assert_eq!(path, Some(dir.saves()));
    }

    #[test]
    fn unreadable_folders_do_not_end_the_picker() {
        let dir = TestDir::new();
        let missing = dir.0.join("missing");
        let request = request("Game.srm", true);
        let (path, _) = run(&missing, &request, &["Browse", "OK", "Skip", "Skip"]);
        assert_eq!(path, None);
    }

    #[test]
    fn matches_names_by_game_and_type() {
        let score = |a, b| similarity(a, b, false);
        assert_eq!(score("Game.srm", "GAME.SRM"), 101);
        assert_eq!(score("Pokemon Emerald.srm", "Pokemon - Emerald (U) [!].sav"), 100);
        assert_eq!(score("Game.srm", "Game.state.auto"), 0);
        assert!(score("Pokemon Emerald.srm", "Pokemon Ruby.srm") < 50);
        assert_eq!(shorten("abcdefghij.srm", 10), "abcd...srm");
        assert_eq!(shorten("short", 10), "short");
    }
}
