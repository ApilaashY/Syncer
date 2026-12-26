use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use cancel::CancelButton;
use syncer_client::connection::{self, ClientConfig};
use syncer_client::session::Report;

mod cancel;
mod onion_picker;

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

// ---------- Minimal framebuffer UI ----------

/// Draws text lines to /dev/fb0 (Miyoo Mini+: 640x480, 32bpp). Falls back to stdout.
struct Ui {
    fb: Option<File>,
    w: usize,
    h: usize,
    bpp: usize,
    lines: Vec<String>,
}

impl Ui {
    fn new() -> Self {
        let read = |p: &str| fs::read_to_string(p).ok();
        let (w, h) = read("/sys/class/graphics/fb0/virtual_size")
            .and_then(|s| {
                let (a, b) = s.trim().split_once(',')?;
                Some((a.parse().ok()?, b.parse().ok()?))
            })
            .unwrap_or((640, 480));
        let bpp = read("/sys/class/graphics/fb0/bits_per_pixel")
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(32);
        let fb = OpenOptions::new().write(true).open("/dev/fb0").ok();
        Ui {
            fb,
            w,
            h: h.min(480),
            bpp,
            lines: Vec::new(),
        }
    }

    fn log(&mut self, msg: &str) {
        println!("{msg}");
        self.lines.push(msg.to_string());
        self.draw();
    }

    fn draw(&mut self) {
        let Some(fb) = self.fb.as_mut() else { return };
        let buf = render(self.w, self.h, self.bpp / 8, &self.lines);
        use std::io::Seek;
        let _ = fb.seek(std::io::SeekFrom::Start(0));
        let _ = fb.write_all(&buf);
    }
}

fn render(w: usize, h: usize, bytes: usize, lines: &[String]) -> Vec<u8> {
    let scale = 2;
    let mut buf = vec![0u8; w * h * bytes];
    let max_cols = w / (8 * scale) - 2;
    let max_rows = h / (8 * scale + 4) - 2;

    let mut rows: Vec<String> = vec!["== SYNCER ==".into(), String::new()];
    for l in lines {
        let chars: Vec<char> = l.chars().collect();
        for c in chars.chunks(max_cols.max(1)) {
            rows.push(c.iter().collect());
        }
    }
    let start = rows.len().saturating_sub(max_rows);
    for (r, line) in rows[start..].iter().enumerate() {
        for (ci, ch) in line.chars().enumerate() {
            let Some(glyph) = font8x8::legacy::BASIC_LEGACY.get(ch as usize) else {
                continue;
            };
            for (gy, bits) in glyph.iter().enumerate() {
                for gx in 0..8 {
                    if bits >> gx & 1 == 0 {
                        continue;
                    }
                    for dy in 0..scale {
                        for dx in 0..scale {
                            let x = 16 + (ci * 8 + gx) * scale + dx;
                            let y = 16 + r * (8 * scale + 4) + gy * scale + dy;
                            if x < w && y < h {
                                let o = ((h - 1 - y) * w + (w - 1 - x)) * bytes;
                                buf[o..o + bytes].fill(0xFF);
                            }
                        }
                    }
                }
            }
        }
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::render;

    #[test]
    fn rotates_status_text_for_the_handheld_framebuffer() {
        let (w, h) = (640, 480);
        for bytes in [2, 4] {
            let buf = render(w, h, bytes, &["A".into()]);
            let pixel = |x, y| &buf[(y * w + x) * bytes..(y * w + x + 1) * bytes];
            assert!(pixel(w - 1 - 20, h - 1 - 56).iter().all(|&b| b == 0xff));
            assert!(pixel(20, 56).iter().all(|&b| b == 0));
        }
    }
}

fn sync(
    ui: &mut Ui,
    stream: &mut TcpStream,
    config_path: &Path,
    config: &mut ClientConfig,
) -> Result<Report, String> {
    ui.log("Connected. Start the sync on the laptop.");
    let button = match CancelButton::watch(stream) {
        Ok(button) => {
            ui.log("Press B to cancel.");
            Some(button)
        }
        Err(e) => {
            eprintln!("Cancel button unavailable: {e}");
            None
        }
    };
    let plan = connection::wait_for_plan(stream);
    if button.is_some_and(CancelButton::finish) {
        return Err("Cancelled".into());
    }
    let plan = plan.map_err(|e| format!("Sync failed: {e}"))?;
    ui.log("Syncing...");
    connection::run_plan(stream, &plan, config_path, config, onion_picker::choose)
        .map_err(|e| format!("Sync failed: {e}"))
}

fn main() {
    let mut ui = Ui::new();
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
        Ok(report) => {
            for line in report.to_string().lines() {
                ui.log(line);
            }
        }
        Err(e) => {
            for line in e.lines() {
                ui.log(line);
            }
        }
    }

    ui.log("Stopping Tailscale...");
    if let Err(e) = connection::tailscale(&cfg.tailscale, "down") {
        ui.log(&format!("Tailscale down failed: {e}"));
    }
    ui.log("Done.");
    std::thread::sleep(Duration::from_secs(3));
}
