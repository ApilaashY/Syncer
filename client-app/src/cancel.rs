//! Lets the user press B to stop waiting for the laptop.

use std::fs::File;
use std::io::{self, Read};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
use syncer_client::session;

const INPUT_DEVICE: &str = "/dev/input/event0";
const EV_KEY: u16 = 1;
/// OnionOS reports the B button as the left Ctrl key.
const KEY_B: u16 = 29;
/// A Linux input event: a time made of two C longs, then type, code and value.
const TIME_SIZE: usize = 2 * size_of::<usize>();
const EVENT_SIZE: usize = TIME_SIZE + 8;

const WAITING: u8 = 0;
const CANCELLED: u8 = 1;
const FINISHED: u8 = 2;

/// While waiting, pressing B closes the connection, which ends the wait.
pub struct CancelButton {
    state: Arc<AtomicU8>,
}

fn is_b_press(event: &[u8; EVENT_SIZE]) -> bool {
    let field = &event[TIME_SIZE..];
    u16::from_ne_bytes([field[0], field[1]]) == EV_KEY
        && u16::from_ne_bytes([field[2], field[3]]) == KEY_B
        && i32::from_ne_bytes([field[4], field[5], field[6], field[7]]) == 1
}

impl CancelButton {
    pub fn watch(stream: &TcpStream) -> io::Result<Self> {
        Self::watch_input(File::open(INPUT_DEVICE)?, stream)
    }

    fn watch_input(mut input: impl Read + Send + 'static, stream: &TcpStream) -> io::Result<Self> {
        let stream = stream.try_clone()?;
        let state = Arc::new(AtomicU8::new(WAITING));
        let shared = state.clone();
        // This may stay blocked on the input device, and ends with the program.
        thread::spawn(move || {
            let mut event = [0; EVENT_SIZE];
            while shared.load(Ordering::SeqCst) == WAITING && input.read_exact(&mut event).is_ok()
            {
                let cancelled = is_b_press(&event)
                    && shared
                        .compare_exchange(WAITING, CANCELLED, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok();
                if cancelled {
                    if let Err(e) = session::close(&stream) {
                        eprintln!("Could not close the connection: {e}");
                    }
                }
            }
        });
        Ok(Self { state })
    }

    /// Stop reacting to the button. Returns whether it was pressed.
    pub fn finish(self) -> bool {
        self.state.swap(FINISHED, Ordering::SeqCst) == CANCELLED
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::time::Duration;
    use syncer_client::protocol;

    fn event(kind: u16, code: u16, value: i32) -> Vec<u8> {
        let mut event = vec![0; TIME_SIZE];
        event.extend(kind.to_ne_bytes());
        event.extend(code.to_ne_bytes());
        event.extend(value.to_ne_bytes());
        event
    }

    #[test]
    fn only_pressing_b_closes_the_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        for (events, cancels) in [
            (vec![event(EV_KEY, 57, 1), event(EV_KEY, KEY_B, 0)], false),
            (vec![event(EV_KEY, 57, 1), event(EV_KEY, KEY_B, 1)], true),
        ] {
            let mut stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let _peer = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let button = CancelButton::watch_input(Cursor::new(events.concat()), &stream).unwrap();
            let error = protocol::read_message(&mut stream).unwrap_err().to_string();
            let closed = !error.contains("stopped responding");
            assert_eq!(closed, cancels);
            assert_eq!(button.finish(), cancels);
        }
    }
}
