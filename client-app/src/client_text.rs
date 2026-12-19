use std::env;
use std::process::ExitCode;
use syncer_client::connection;

fn main() -> ExitCode {
    let mut args = env::args();
    let program = args.next().unwrap_or_else(|| "client-text".into());
    let (Some(target), None) = (args.next(), args.next()) else {
        eprintln!("Usage: {program} <target[:port]>");
        return ExitCode::FAILURE;
    };

    println!("Connecting to {target}...");
    let result = connection::connect(&target)
        .map_err(|e| format!("Connect failed: {e}"))
        .and_then(|mut stream| {
            println!("Syncing...");
            connection::sync(&mut stream).map_err(|e| format!("Transfer failed: {e}"))
        });
    match result {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
