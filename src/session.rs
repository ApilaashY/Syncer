//! The transfer loop shared by both devices, run once they agree on what to sync.

use crate::protocol::{self, ItemResult, Message};
use crate::transfer::{BackupStore, DataSource, TransferError};
use std::fmt;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Must be well below the read timeout of the waiting device.
pub const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(4);

pub struct Job<'a> {
    pub id: &'a str,
    pub sending: bool,
    pub source: &'a DataSource,
}

/// What happened in a sync, for display to the user.
#[derive(Debug, Default)]
pub struct Report {
    pub synced: usize,
    pub skipped: usize,
    pub failed: usize,
    /// Listed files that did not exist on the sender.
    pub missing: usize,
    /// Old files moved to the receiver's backup.
    pub moved: usize,
    pub notes: Vec<String>,
}

impl Report {
    pub fn skip(&mut self, id: &str, reason: Option<&str>) {
        self.skipped += 1;
        if let Some(reason) = reason {
            self.notes.push(format!("{id} skipped: {reason}"));
        }
    }

    fn fail(&mut self, id: &str, reason: &str) {
        self.failed += 1;
        self.notes.push(format!("{id} failed: {reason}"));
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Synced {} item(s); skipped {}",
            self.synced, self.skipped
        )?;
        if self.failed > 0 {
            write!(f, "; failed {}", self.failed)?;
        }
        if self.missing > 0 {
            write!(
                f,
                "; {} listed file(s) did not exist on the sender",
                self.missing
            )?;
        }
        if self.moved > 0 {
            write!(f, "; {} old file(s) moved to backup", self.moved)?;
        }
        for note in &self.notes {
            write!(f, "\n{note}")?;
        }
        Ok(())
    }
}

/// Close a connection and end any read or write in progress on another thread.
pub fn close(stream: &TcpStream) -> io::Result<()> {
    let result = stream.shutdown(Shutdown::Both);
    // Unlike other systems, Windows leaves a blocked read waiting after a shutdown.
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawSocket;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CancelIoEx(handle: *mut c_void, overlapped: *mut c_void) -> i32;
        }
        // SAFETY: the socket stays open while `stream` is borrowed, and a null second
        // argument means every operation on it. It only fails if there is none to cancel.
        unsafe { CancelIoEx(stream.as_raw_socket() as *mut c_void, std::ptr::null_mut()) };
    }
    result
}

/// Tells the other device that this one is still there, until dropped. Use it whenever the
/// other side is waiting, and do not write to the stream meanwhile.
pub struct Heartbeat {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Heartbeat {
    pub fn start(stream: &TcpStream) -> io::Result<Self> {
        Self::with_interval(stream, KEEP_ALIVE_INTERVAL)
    }

    fn with_interval(stream: &TcpStream, interval: Duration) -> io::Result<Self> {
        let mut stream = stream.try_clone()?;
        let (stop, stopped) = mpsc::channel();
        let thread = thread::spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(interval) {
                // If the connection is lost, the next read or write reports it.
                if protocol::write_message(&mut stream, &Message::KeepAlive).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.stop.take();
        if self.thread.take().is_some_and(|t| t.join().is_err()) {
            eprintln!("Keep-alive thread failed");
        }
    }
}

/// Transfer one item and return the receiver's confirmation.
fn run_job(
    stream: &mut TcpStream,
    job: &Job,
    temp_store: &Path,
    backups: &BackupStore,
    report: &mut Report,
) -> Result<ItemResult, TransferError> {
    if job.sending {
        let missing = job.source.send(stream)?;
        let Message::Result(result) = protocol::read_message(stream)? else {
            return Err(protocol::unexpected_message().into());
        };
        report.missing += missing;
        return Ok(result);
    }
    let staged = job.source.receive(stream, temp_store)?;
    report.missing += staged.missing();
    let heartbeat = Heartbeat::start(stream)?;
    let installed = staged
        .install(backups, job.id)
        .and_then(|moved| Ok((moved, job.source.digest()?)));
    drop(heartbeat);
    let result = match installed {
        Ok((moved, digest)) => ItemResult {
            error: None,
            digest,
            moved,
        },
        Err(e) => ItemResult {
            error: Some(e.to_string()),
            digest: None,
            moved: 0,
        },
    };
    protocol::write_message(stream, &Message::Result(result.clone()))?;
    Ok(result)
}

/// Transfer each item in order. `synced` is called with the receiver's fingerprint after
/// each confirmed item. Returns whether the connection is still usable.
pub fn run_jobs(
    stream: &mut TcpStream,
    jobs: &[Job],
    temp_store: &Path,
    backups: &BackupStore,
    report: &mut Report,
    mut synced: impl FnMut(&Job, Option<String>),
) -> bool {
    for (index, job) in jobs.iter().enumerate() {
        match run_job(stream, job, temp_store, backups, report) {
            Ok(ItemResult {
                error: None,
                digest,
                moved,
            }) => {
                report.synced += 1;
                report.moved += moved;
                synced(job, digest);
            }
            Ok(ItemResult {
                error: Some(error), ..
            }) => report.fail(job.id, &error),
            Err(TransferError::Item(reason)) => report.fail(job.id, &reason),
            Err(TransferError::Connection(e)) => {
                let e = protocol::explain_connection_error(e);
                report.fail(job.id, &format!("not confirmed ({e})"));
                for job in &jobs[index + 1..] {
                    report.fail(job.id, "not started, connection lost");
                }
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn heartbeat_keeps_a_waiting_reader_alive_until_dropped() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut reader = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut busy, _) = listener.accept().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let worker = thread::spawn(move || {
            let heartbeat = Heartbeat::with_interval(&busy, Duration::from_millis(50)).unwrap();
            thread::sleep(Duration::from_millis(1500));
            drop(heartbeat);
            protocol::write_message(&mut busy, &Message::Done).unwrap();
            busy
        });
        assert!(matches!(
            protocol::read_message(&mut reader),
            Ok(Message::Done)
        ));
        let _busy = worker.join().unwrap();
        let error = protocol::read_message(&mut reader).unwrap_err();
        assert!(error.to_string().contains("stopped responding"), "{error}");
    }
}
