use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::Command;
use std::time::Duration;

mod filedata;

const CONFIG_PATHS: [&str; 2] = ["/mnt/SDCARD/App/Syncer/syncer.conf", "./syncer.conf"];
const DEFAULT_PORT: u16 = 7878;
const DEFAULT_SYNCFILE: &str = "./client/data.test";
const CHUNK_SIZE: usize = 4096;
const IO_TIMEOUT: Duration = Duration::from_secs(15);

// ---------- Config ----------

struct Config {
    target: String,
    syncfile: String,
    tailscale: String,
}

/// Parses `KEY=VALUE` lines; `#` starts a comment.
fn load_config() -> Result<Config, String> {
    let text = CONFIG_PATHS
        .iter()
        .find_map(|p| fs::read_to_string(p).ok())
        .ok_or_else(|| format!("No config found: {}", CONFIG_PATHS.join(" or ")))?;

    let mut target = None;
    let mut syncfile = DEFAULT_SYNCFILE.to_string();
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
                "SYNCFILE" => syncfile = v,
                "TAILSCALE" => tailscale = v,
                _ => {}
            }
        }
    }
    let target = target.filter(|t| !t.is_empty()).ok_or("TARGET missing in config")?;
    Ok(Config { target, syncfile, tailscale })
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
        Ui { fb, w, h: h.min(480), bpp, lines: Vec::new() }
    }

    fn log(&mut self, msg: &str) {
        println!("{msg}");
        self.lines.push(msg.to_string());
        self.draw();
    }

    fn draw(&mut self) {
        let Some(fb) = self.fb.as_mut() else { return };
        let (w, h, bytes) = (self.w, self.h, self.bpp / 8);
        let scale = 2;
        let mut buf = vec![0u8; w * h * bytes];
        let max_cols = w / (8 * scale) - 2;
        let max_rows = h / (8 * scale + 4) - 2;

        let mut rows: Vec<String> = vec!["== SYNCER ==".into(), String::new()];
        for l in &self.lines {
            let chars: Vec<char> = l.chars().collect();
            for c in chars.chunks(max_cols.max(1)) {
                rows.push(c.iter().collect());
            }
        }
        let start = rows.len().saturating_sub(max_rows);
        for (r, line) in rows[start..].iter().enumerate() {
            for (ci, ch) in line.chars().enumerate() {
                let Some(glyph) = font8x8::legacy::BASIC_LEGACY.get(ch as usize) else { continue };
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
                                    let o = (y * w + x) * bytes;
                                    buf[o..o + bytes].fill(0xFF);
                                }
                            }
                        }
                    }
                }
            }
        }
        use std::io::Seek;
        let _ = fb.seek(std::io::SeekFrom::Start(0));
        let _ = fb.write_all(&buf);
    }
}

// ---------- Tailscale ----------

fn tailscale(bin: &str, arg: &str) -> Result<(), String> {
    let out = Command::new(bin)
        .arg(arg)
        .output()
        .map_err(|e| format!("cannot run {bin}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

// ---------- Transfer ----------

fn connect(target: &str) -> Result<TcpStream, String> {
    let target = if target.contains(':') { target.to_string() } else { format!("{target}:{DEFAULT_PORT}") };
    let addr = target
        .to_socket_addrs()
        .map_err(|e| format!("bad TARGET: {e}"))?
        .next()
        .ok_or("TARGET did not resolve")?;
    let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok();
    Ok(stream)
}

/// Returns a status message describing what happened.
fn sync(stream: &mut TcpStream, syncfile: &str) -> std::io::Result<String> {
    let meta = filedata::get_file_metadata(syncfile)?;
    stream.write_all(filedata::serialize(&meta).map_err(std::io::Error::other)?.as_bytes())?;

    let mut resp = [0u8; 1];
    // The server closes the connection without replying when files already match.
    if stream.read(&mut resp)? == 0 {
        return Ok("Already up to date".into());
    }

    match resp[0] {
        0 => {
            let mut b = [0u8; 8];
            stream.read_exact(&mut b)?;
            let num_chunks = u64::from_be_bytes(b);
            stream.read_exact(&mut b)?;
            let size = u64::from_be_bytes(b);

            if let Some(dir) = std::path::Path::new(syncfile).parent() {
                fs::create_dir_all(dir)?;
            }
            let mut writer = BufWriter::new(File::create(syncfile)?);
            let mut remaining = size;
            let mut buf = vec![0u8; CHUNK_SIZE];
            for _ in 0..num_chunks {
                let n = remaining.min(CHUNK_SIZE as u64) as usize;
                stream.read_exact(&mut buf[..n])?;
                writer.write_all(&buf[..n])?;
                remaining -= n as u64;
            }
            writer.flush()?;
            Ok(format!("Downloaded {size} bytes"))
        }
        1 => {
            // Same framing as the server's send: chunk count, size, raw data.
            let file = File::open(syncfile)?;
            let size = file.metadata()?.len();
            stream.write_all(&size.div_ceil(CHUNK_SIZE as u64).to_be_bytes())?;
            stream.write_all(&size.to_be_bytes())?;
            let mut reader = BufReader::new(file);
            let mut buf = vec![0u8; CHUNK_SIZE];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                stream.write_all(&buf[..n])?;
            }
            stream.flush()?;
            Ok(format!("Uploaded {size} bytes"))
        }
        other => Ok(format!("Unknown server response: {other}")),
    }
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

    ui.log("Starting Tailscale...");
    let result = match tailscale(&cfg.tailscale, "up") {
        Err(e) => Err(format!("Tailscale up failed: {e}")),
        Ok(()) => {
            ui.log("Connecting...");
            connect(&cfg.target)
                .map_err(|e| format!("Connect failed: {e}"))
                .and_then(|mut s| {
                    ui.log("Syncing...");
                    sync(&mut s, &cfg.syncfile).map_err(|e| format!("Transfer failed: {e}"))
                })
        }
    };
    match result {
        Ok(msg) => ui.log(&msg),
        Err(e) => ui.log(&e),
    }

    ui.log("Stopping Tailscale...");
    if let Err(e) = tailscale(&cfg.tailscale, "down") {
        ui.log(&format!("Tailscale down failed: {e}"));
    }
    ui.log("Done.");
    std::thread::sleep(Duration::from_secs(3));
}
