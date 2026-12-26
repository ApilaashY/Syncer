//! Runs external commands without letting them hang the app.

use std::io::{self, Read};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

fn read_in_background(mut pipe: impl Read + Send + 'static) -> Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let result = pipe.read_to_end(&mut output).map(|_| output);
        // Nobody is listening if the command was abandoned.
        let _ = sender.send(result);
    });
    receiver
}

/// Whatever a command printed: its errors, its output, or both.
pub fn output_text(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    match (stderr.trim(), stdout.trim()) {
        ("", "") => format!("command exited with {}", output.status),
        ("", text) | (text, "") => text.to_string(),
        (stderr, stdout) => format!("{stderr}\n{stdout}"),
    }
}

/// Run a command, stopping it after `timeout`. A timeout error includes what the command
/// printed, such as a login link.
pub fn run(executable: &str, args: &[&str], timeout: Duration) -> Result<Output, String> {
    let mut command = Command::new(executable);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot run {executable}: {e}"))?;
    let stdout = read_in_background(child.stdout.take().expect("piped stdout"));
    let stderr = read_in_background(child.stderr.take().expect("piped stderr"));
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            result => {
                timed_out = result.is_ok();
                // Killing fails if the command has just finished, so check by waiting.
                let killed = child.kill();
                if let (Err(kill), Ok(None)) = (killed, child.try_wait()) {
                    return Err(format!("could not stop {executable}: {kill}"));
                }
                let status = child.wait().map_err(|e| e.to_string())?;
                result.map_err(|e| format!("could not wait for {executable}: {e}"))?;
                break status;
            }
        }
    };
    // A process started by the command could hold its output open, so do not wait forever.
    let read = |pipe: Receiver<io::Result<Vec<u8>>>| {
        pipe.recv_timeout(Duration::from_secs(1))
            .map_err(|_| "could not read command output".to_string())?
            .map_err(|e| format!("could not read command output: {e}"))
    };
    if timed_out {
        let printed = [read(stderr), read(stdout)]
            .into_iter()
            .flatten()
            .map(|text| String::from_utf8_lossy(&text).trim().to_string())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let mut message = format!("command timed out after {timeout:?}");
        if !printed.is_empty() {
            message.push_str(&format!(": {printed}"));
        }
        return Err(message);
    }
    Ok(Output {
        status,
        stdout: read(stdout)?,
        stderr: read(stderr)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    fn shell(script: &str, timeout: Duration) -> Result<Output, String> {
        run("cmd", &["/C", script], timeout)
    }

    #[cfg(not(windows))]
    fn shell(script: &str, timeout: Duration) -> Result<Output, String> {
        run("sh", &["-c", script], timeout)
    }

    #[test]
    fn returns_output_and_stops_commands_that_hang() {
        let output = shell("echo ready", Duration::from_secs(10)).unwrap();
        assert!(output.status.success());
        assert_eq!(output_text(&output), "ready");

        #[cfg(windows)]
        let hang = "echo login link & ping -n 20 127.0.0.1 >NUL";
        #[cfg(not(windows))]
        let hang = "echo login link; sleep 20";
        let started = Instant::now();
        let error = shell(hang, Duration::from_millis(700)).unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(8));

        assert!(run("syncer-no-such-command", &[], Duration::from_secs(1)).is_err());
    }
}
