//! The transfer loop shared by both devices, run once they agree on what to sync.

use crate::protocol::{self, ItemResult, Message};
use crate::transfer::{BackupStore, DataSource, TransferError};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

/// Must be well below the read timeout of the waiting device.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(4);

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

/// Do slow work while telling the peer that this device is still busy.
fn with_keep_alive<T: Send>(
    writer: &mut impl Write,
    interval: Duration,
    work: impl FnOnce() -> T + Send,
) -> io::Result<T> {
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        scope.spawn(move || {
            // The receiver is gone only if the connection already failed.
            let _ = sender.send(work());
        });
        loop {
            match receiver.recv_timeout(interval) {
                Ok(value) => return Ok(value),
                Err(RecvTimeoutError::Timeout) => {
                    protocol::write_message(writer, &Message::KeepAlive)?
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("Could not finish installing files"));
                }
            }
        }
    })
}

/// Transfer one item and return the receiver's confirmation.
fn run_job(
    stream: &mut (impl Read + Write),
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
    let installed = with_keep_alive(stream, KEEP_ALIVE_INTERVAL, || {
        let moved = staged.install(backups, job.id)?;
        Ok::<_, io::Error>((moved, job.source.digest()?))
    })?;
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
    stream: &mut (impl Read + Write),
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
                report.fail(job.id, &format!("not confirmed, connection lost ({e})"));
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

    #[test]
    fn slow_work_sends_keep_alives_that_readers_ignore() {
        let mut wire = Vec::new();
        let value = with_keep_alive(&mut wire, Duration::from_millis(10), || {
            thread::sleep(Duration::from_millis(100));
            7
        })
        .unwrap();
        assert_eq!(value, 7);
        assert!(!wire.is_empty());
        protocol::write_message(&mut wire, &Message::Done).unwrap();
        assert!(matches!(
            protocol::read_message(&mut wire.as_slice()),
            Ok(Message::Done)
        ));
    }
}
