use std::fs;
use std::io;
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use input::{Button, Input};
use screen::{Canvas, GLYPH, Screen, wrap};
use syncer_client::connection::{self, ClientConfig};
use syncer_client::protocol::GamePlan;
use syncer_client::session::{self, Report};

mod input;
mod picker;
mod screen;

const CONFIG_PATHS: [&str; 2] = ["/mnt/SDCARD/App/Syncer/syncer.conf", "./syncer.conf"];

// ---------- Config ----------

struct Config {
    target: String,
    tailscale: String,
    data_config_path: std::path::PathBuf,
}

/// Parses `KEY=VALUE` lines; `#` starts a comment.
fn load_config() -> Result<Config, String> {
    let (path, text) = CONFIG_PATHS
        .iter()
        .find_map(|p| fs::read_to_string(p).ok().map(|text| (p, text)))
        .ok_or_else(|| format!("No config found: {}", CONFIG_PATHS.join(" or ")))?;

    let mut target = None;
    let mut tailscale = "tailscale".to_string();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim().trim_matches('"').to_string();
            match k.trim().to_ascii_uppercase().as_str() {
                "TARGET" => target = Some(v),
                "TAILSCALE" => tailscale = v,
                _ => {}
            }
        }
    }
    let target = target
        .filter(|t| !t.is_empty())
        .ok_or("TARGET missing in config")?;
    let data_config_path = std::path::Path::new(path)
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("config.json");
    Ok(Config {
        target,
        tailscale,
        data_config_path,
    })
}

// ---------- Screen and buttons ----------

/// Shows status messages and the file picker. Without a framebuffer, prints messages only.
struct Ui {
    screen: Screen,
    input: Option<Input>,
    lines: Vec<String>,
}

impl Ui {
    fn new() -> Self {
        let input = Input::open()
            .inspect_err(|e| eprintln!("Buttons unavailable: {e}"))
            .ok();
        Ui {
            screen: Screen::open(),
            input,
            lines: Vec::new(),
        }
    }

    fn log(&mut self, message: &str) {
        for line in message.lines() {
            println!("{line}");
            self.lines.push(line.to_string());
        }
        self.draw_log();
    }

    fn draw_log(&mut self) {
        let canvas = render_log(self.screen.width, self.screen.height, &self.lines);
        self.screen.show(&canvas);
    }
}

fn render_log(width: usize, height: usize, lines: &[String]) -> Canvas {
    const SCALE: usize = 2;
    const MARGIN: usize = 16;
    const LINE: usize = GLYPH * SCALE + 4;
    let columns = width.saturating_sub(2 * MARGIN) / (GLYPH * SCALE);
    let visible = (height.saturating_sub(2 * MARGIN) / LINE).saturating_sub(2);
    let mut canvas = Canvas::new(width, height, 0);
    canvas.text(MARGIN, MARGIN, SCALE, 0xFFFFFF, "== SYNCER ==");
    let rows: Vec<String> = lines.iter().flat_map(|line| wrap(line, columns)).collect();
    let start = rows.len().saturating_sub(visible);
    for (index, row) in rows[start..].iter().enumerate() {
        canvas.text(MARGIN, MARGIN + (index + 2) * LINE, SCALE, 0xFFFFFF, row);
    }
    canvas
}

impl picker::Display for Ui {
    fn show(&mut self, view: &picker::View) -> io::Result<Button> {
        let canvas = picker::draw(view, self.screen.width, self.screen.height);
        self.screen.show(&canvas);
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::other("The buttons are not available"))?;
        loop {
            if let Some(button) = input.next(Duration::from_secs(60))? {
                return Ok(button);
            }
        }
    }
}

/// Wait for the laptop to start a sync. Returns `None` if the user presses B.
fn wait_for_plan(input: Option<&mut Input>, stream: &mut TcpStream) -> io::Result<Option<GamePlan>> {
    let Some(input) = input else {
        return connection::wait_for_plan(stream).map(Some);
    };
    input.clear();
    let connection = stream.try_clone()?;
    let finished = AtomicBool::new(false);
    thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            while !finished.load(Ordering::SeqCst) {
                match input.next(Duration::from_millis(100)) {
                    Ok(Some(Button::B)) => {
                        // Closing the connection ends the wait.
                        if let Err(e) = session::close(&connection) {
                            eprintln!("Could not close the connection: {e}");
                        }
                        return true;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("{e}");
                        return false;
                    }
                }
            }
            false
        });
        let plan = connection::wait_for_plan(stream);
        finished.store(true, Ordering::SeqCst);
        let cancelled = watcher
            .join()
            .map_err(|_| io::Error::other("Could not watch the buttons"))?;
        if cancelled { Ok(None) } else { plan.map(Some) }
    })
}

fn sync(
    ui: &mut Ui,
    stream: &mut TcpStream,
    config_path: &Path,
    config: &mut ClientConfig,
) -> Result<Report, String> {
    ui.log("Connected. Start the sync on the laptop.");
    if ui.input.is_some() {
        ui.log("Press B to cancel.");
    }
    let plan = wait_for_plan(ui.input.as_mut(), stream)
        .map_err(|e| format!("Sync failed: {e}"))?
        .ok_or("Cancelled")?;
    ui.log("Syncing...");
    connection::run_plan(stream, &plan, config_path, config, |request| {
        if let Some(input) = ui.input.as_mut() {
            input.clear();
        }
        let choice = picker::choose(request, ui);
        ui.draw_log();
        choice
    })
    .map_err(|e| format!("Sync failed: {e}"))
}

fn main() {
    let mut ui = Ui::new();
    ui.log(&format!(
        "Client version {}, protocol {}",
        env!("CARGO_PKG_VERSION"),
        syncer_client::protocol::VERSION
    ));
    ui.log("Loading config...");
    let cfg = match load_config() {
        Ok(c) => c,
        Err(e) => {
            ui.log(&e);
            std::thread::sleep(Duration::from_secs(5));
            return;
        }
    };
    ui.log(&format!("Target: {}", cfg.target));
    let config_path = &cfg.data_config_path;
    let mut data_config = match connection::ClientConfig::load_or_embedded(config_path) {
        Ok(config) => config,
        Err(error) => {
            ui.log(&format!("Could not load client config: {error}"));
            std::thread::sleep(Duration::from_secs(5));
            return;
        }
    };

    ui.log("Starting Tailscale...");
    let result = match connection::tailscale(&cfg.tailscale, "up") {
        Err(e) => Err(format!("Tailscale up failed: {e}")),
        Ok(()) => {
            ui.log("Connecting...");
            connection::connect_with_retry(&cfg.target, connection::CONNECT_LIMIT)
                .map_err(|e| format!("Connect failed: {e}"))
                .and_then(|mut stream| {
                    sync(&mut ui, &mut stream, config_path, &mut data_config)
                })
        }
    };
    match result {
        Ok(report) => ui.log(&report.to_string()),
        Err(e) => ui.log(&e),
    }

    ui.log("Stopping Tailscale...");
    if let Err(e) = connection::tailscale(&cfg.tailscale, "down") {
        ui.log(&format!("Tailscale down failed: {e}"));
    }
    ui.log("Done.");
    std::thread::sleep(Duration::from_secs(3));
}
