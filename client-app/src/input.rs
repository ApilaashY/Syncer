//! Reads the handheld's buttons.

use std::fs::File;
use std::io::{self, Read};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

const INPUT_DEVICE: &str = "/dev/input/event0";
/// A Linux input event: a time made of two C longs, then type, code and value.
const TIME_SIZE: usize = 2 * size_of::<usize>();
const EVENT_SIZE: usize = TIME_SIZE + 8;
const EV_KEY: u16 = 1;
const REPEAT_DELAY: Duration = Duration::from_millis(400);
const REPEAT_INTERVAL: Duration = Duration::from_millis(90);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Up,
    Down,
    Left,
    Right,
    A,
    B,
    L1,
    R1,
}

impl Button {
    /// Key codes from OnionOS's `keymap_hw.h`.
    fn from_code(code: u16) -> Option<Self> {
        Some(match code {
            103 => Self::Up,
            108 => Self::Down,
            105 => Self::Left,
            106 => Self::Right,
            57 => Self::A,
            29 => Self::B,
            18 => Self::L1,
            20 => Self::R1,
            _ => return None,
        })
    }

    fn repeats(self) -> bool {
        !matches!(self, Self::A | Self::B)
    }
}

/// Returns the button and whether it was pressed (true) or released.
fn parse_event(event: &[u8; EVENT_SIZE]) -> Option<(Button, bool)> {
    let field = &event[TIME_SIZE..];
    if u16::from_ne_bytes([field[0], field[1]]) != EV_KEY {
        return None;
    }
    let button = Button::from_code(u16::from_ne_bytes([field[2], field[3]]))?;
    match i32::from_ne_bytes([field[4], field[5], field[6], field[7]]) {
        0 => Some((button, false)),
        1 => Some((button, true)),
        // The system's own repeats, which not every device sends.
        _ => None,
    }
}

pub struct Input {
    events: Receiver<(Button, bool)>,
    /// A held button and when it next repeats.
    held: Option<(Button, Instant)>,
}

impl Input {
    pub fn open() -> io::Result<Self> {
        Ok(Self::from_reader(File::open(INPUT_DEVICE)?))
    }

    fn from_reader(mut reader: impl Read + Send + 'static) -> Self {
        let (sender, events) = mpsc::channel();
        // This stays blocked on the device, and ends with the program.
        thread::spawn(move || {
            let mut event = [0; EVENT_SIZE];
            while reader.read_exact(&mut event).is_ok() {
                if let Some(event) = parse_event(&event) {
                    if sender.send(event).is_err() {
                        break;
                    }
                }
            }
        });
        Self { events, held: None }
    }

    /// Forget buttons pressed before the current screen was shown.
    pub fn clear(&mut self) {
        while self.events.try_recv().is_ok() {}
        self.held = None;
    }

    /// Wait for a button, or return `None` after `timeout`. Held direction buttons repeat.
    pub fn next(&mut self, timeout: Duration) -> io::Result<Option<Button>> {
        let deadline = Instant::now() + timeout;
        loop {
            let wake = self.held.map_or(deadline, |(_, at)| at.min(deadline));
            let wait = wake.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(wait) {
                Ok((button, true)) => {
                    self.held = button
                        .repeats()
                        .then(|| (button, Instant::now() + REPEAT_DELAY));
                    return Ok(Some(button));
                }
                Ok((button, false)) => {
                    if self.held.is_some_and(|(held, _)| held == button) {
                        self.held = None;
                    }
                }
                Err(RecvTimeoutError::Timeout) => match self.held {
                    Some((button, at)) if at <= Instant::now() => {
                        self.held = Some((button, Instant::now() + REPEAT_INTERVAL));
                        return Ok(Some(button));
                    }
                    _ if Instant::now() >= deadline => return Ok(None),
                    _ => {}
                },
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("Could not read the buttons"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: u16, code: u16, value: i32) -> Vec<u8> {
        let mut event = vec![0; TIME_SIZE];
        event.extend(kind.to_ne_bytes());
        event.extend(code.to_ne_bytes());
        event.extend(value.to_ne_bytes());
        event
    }

    /// Gives the events, then stays open like a real device.
    struct Device(io::Cursor<Vec<u8>>);

    impl Read for Device {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.0.read(buffer)? {
                0 => loop {
                    thread::park();
                },
                count => Ok(count),
            }
        }
    }

    #[test]
    fn reads_presses_and_repeats_only_held_directions() {
        let events = [
            event(0, 0, 0),
            event(EV_KEY, 57, 1),
            event(EV_KEY, 57, 2),
            event(EV_KEY, 57, 0),
            event(EV_KEY, 999, 1),
            event(EV_KEY, 29, 1),
            event(EV_KEY, 108, 1),
        ];
        let mut input = Input::from_reader(Device(io::Cursor::new(events.concat())));
        let second = Duration::from_secs(2);
        for button in [Button::A, Button::B, Button::Down, Button::Down, Button::Down] {
            assert_eq!(input.next(second).unwrap(), Some(button));
        }
        input.clear();
        assert_eq!(input.next(Duration::from_millis(600)).unwrap(), None);
    }

    #[test]
    fn a_lost_device_is_an_error() {
        let mut input = Input::from_reader(io::empty());
        assert!(input.next(Duration::from_secs(2)).is_err());
    }
}
