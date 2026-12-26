use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use syncer_client::connection::{self, ClientConfig, PathRequest};
use syncer_client::protocol::DataKind;

fn input(prompt: &str) -> io::Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Input closed"));
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn confirm(prompt: &str) -> io::Result<bool> {
    loop {
        match input(prompt)?.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "" | "n" | "no" => return Ok(false),
            _ => println!("Enter y or n."),
        }
    }
}

fn choose_mapping(item: &PathRequest) -> io::Result<Option<PathBuf>> {
    if item.position.0 == 1 {
        println!("\nUnknown file ID: {}", item.file_id);
        if !confirm("Add this ID? [y/N] ")? {
            return Ok(None);
        }
    }
    if let Some(label) = &item.label {
        println!("\nChoose the local path for the \"{label}\" file. It does not need to exist yet.");
        if let Some(name) = &item.name {
            let suggested = item.start.clone().unwrap_or_default().join(name);
            println!("Suggested path: {}", suggested.display());
        }
    } else if item.client_sends {
        println!("Select the existing local file or folder to send.");
    } else {
        let kind = match item.kind {
            Some(DataKind::File) => "file",
            Some(DataKind::Folder) => "folder",
            Some(DataKind::Files) | None => "item",
        };
        println!("Choose the exact local destination for the incoming {kind}.");
        if let Some(name) = &item.name {
            println!("Suggested name: {name}");
        }
    }
    loop {
        let value = input("Path (blank to skip): ")?;
        if value.is_empty() {
            return Ok(None);
        }
        let path = PathBuf::from(value);
        if let Err(error) = connection::validate_mapping(item, &path) {
            eprintln!("Invalid path: {error}");
            continue;
        }
        if !item.client_sends
            && path.exists()
            && !confirm("Existing data may be overwritten or merged. Continue? [y/N] ")?
        {
            continue;
        }
        return Ok(Some(path));
    }
}

fn run() -> Result<bool, String> {
    let config_path = std::env::var_os("SYNCER_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("client-app/src/config.json"));
    let mut config = ClientConfig::load(&config_path)
        .map_err(|error| format!("Could not load {}: {error}", config_path.display()))?;
    let target = config.target().map_err(|e| e.to_string())?.to_string();
    println!("Connecting to {target}...");
    let mut stream = connection::connect_with_retry(&target, connection::CONNECT_LIMIT).map_err(|e| format!("Connect failed: {e}"))?;
    println!("Connected. Start the sync on the laptop.");
    let result = connection::sync(&mut stream, &config_path, &mut config, choose_mapping)
        .map_err(|e| format!("Transfer failed: {e}"))?;
    println!("{result}");
    Ok(result.failed == 0)
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
