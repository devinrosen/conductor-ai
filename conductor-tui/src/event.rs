use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crossterm::event::{self, Event as CrosstermEvent, KeyEvent, KeyEventKind};

use crate::action::Action;

/// How long the input thread waits after a failed read before it tries again.
const READ_ERROR_PAUSE: Duration = Duration::from_secs(1);

/// Notification sent to wake the main loop.
enum Wake {
    Input,
    Background,
}

/// A sender that background workers use to push actions. Automatically
/// sends a wake notification so the main loop unblocks.
#[derive(Clone)]
pub struct BackgroundSender {
    action_tx: mpsc::Sender<Action>,
    wake_tx: mpsc::Sender<Wake>,
}

impl BackgroundSender {
    /// Send a background action and wake the main loop.
    /// Returns true if sent successfully, false if the channel is closed.
    pub fn send(&self, action: Action) -> bool {
        if self.action_tx.send(action).is_err() {
            return false;
        }
        let _ = self.wake_tx.send(Wake::Background);
        true
    }

    /// Create an isolated sender/receiver pair for unit tests.
    /// No threads are spawned; the receiver can be polled directly.
    #[cfg(test)]
    pub fn channel_for_test() -> (Self, mpsc::Receiver<Action>) {
        let (action_tx, action_rx) = mpsc::channel();
        let (wake_tx, _wake_rx) = mpsc::channel();
        (Self { action_tx, wake_tx }, action_rx)
    }
}

/// Pass one terminal event on: a key press to the input channel, a resize to the background
/// channel as `Action::Resize`. Every other event is dropped.
/// Returns false when the receiving channel is closed.
fn forward_event(
    event: CrosstermEvent,
    input_tx: &mpsc::Sender<KeyEvent>,
    bg_tx: &BackgroundSender,
) -> bool {
    match event {
        CrosstermEvent::Key(key) if key.kind == KeyEventKind::Press => {
            if input_tx.send(key).is_err() {
                return false;
            }
            let _ = bg_tx.wake_tx.send(Wake::Input);
            true
        }
        CrosstermEvent::Resize(..) => bg_tx.send(Action::Resize),
        _ => true,
    }
}

/// The event loop with priority channels: input events are always processed
/// before background events, ensuring key presses are never blocked by
/// agent output, DB polls, or other background work.
///
/// Architecture:
///   - `input_rx`: key events from crossterm (high priority)
///   - `bg_rx`: background actions from agent threads, DB poller, ticks, resizes (low priority)
///   - `wake_rx`: notification channel to unblock the main loop
///
/// The main loop blocks on `wake_rx`, then drains `input_rx` first (always),
/// then `bg_rx`. This guarantees input is never starved by background work.
pub struct EventLoop {
    input_rx: mpsc::Receiver<KeyEvent>,
    bg_rx: mpsc::Receiver<Action>,
    bg_tx: BackgroundSender,
    wake_rx: mpsc::Receiver<Wake>,
}

impl EventLoop {
    /// Create a new event loop. `tick_rate` controls the tick interval.
    pub fn new(tick_rate: Duration) -> Self {
        let (input_tx, input_rx) = mpsc::channel();
        let (action_tx, bg_rx) = mpsc::channel();
        let (wake_tx, wake_rx) = mpsc::channel();

        let bg_tx = BackgroundSender { action_tx, wake_tx };

        // Crossterm input reader thread: blocks until the terminal has an event, so it
        // doesn't wake while nothing happens. It holds crossterm's reader lock while it
        // waits, so don't call `crossterm::cursor::position()` while it runs: that needs
        // the same lock and would time out. `crossterm::terminal::size()` doesn't.
        let input_bg_tx = bg_tx.clone();
        thread::spawn(move || loop {
            match event::read() {
                Ok(event) => {
                    if !forward_event(event, &input_tx, &input_bg_tx) {
                        break;
                    }
                }
                // A reader that can't start or read fails at once: without a pause this
                // loop would use a whole core.
                Err(_) => thread::sleep(READ_ERROR_PAUSE),
            }
        });

        // Tick timer thread
        let tick_tx = bg_tx.clone();
        thread::spawn(move || loop {
            thread::sleep(tick_rate);
            if !tick_tx.send(Action::Tick) {
                break;
            }
        });

        Self {
            input_rx,
            bg_rx,
            bg_tx,
            wake_rx,
        }
    }

    /// Block until at least one event is available on any channel.
    pub fn wait(&self) {
        let _ = self.wake_rx.recv();
        // Drain additional wake notifications to avoid stale wakes.
        while self.wake_rx.try_recv().is_ok() {}
    }

    /// Drain all pending key events (high priority).
    pub fn drain_input(&self) -> Vec<KeyEvent> {
        let mut keys = Vec::new();
        while let Ok(key) = self.input_rx.try_recv() {
            keys.push(key);
        }
        keys
    }

    /// Drain all pending background actions (low priority).
    pub fn drain_background(&self) -> Vec<Action> {
        let mut actions = Vec::new();
        while let Ok(action) = self.bg_rx.try_recv() {
            actions.push(action);
        }
        actions
    }

    /// Get a background sender for worker threads.
    pub fn bg_sender(&self) -> BackgroundSender {
        self.bg_tx.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};

    struct Channels {
        input_tx: mpsc::Sender<KeyEvent>,
        input_rx: mpsc::Receiver<KeyEvent>,
        bg_tx: BackgroundSender,
        bg_rx: mpsc::Receiver<Action>,
        wake_rx: mpsc::Receiver<Wake>,
    }

    fn channels() -> Channels {
        let (input_tx, input_rx) = mpsc::channel();
        let (action_tx, bg_rx) = mpsc::channel();
        let (wake_tx, wake_rx) = mpsc::channel();
        Channels {
            input_tx,
            input_rx,
            bg_tx: BackgroundSender { action_tx, wake_tx },
            bg_rx,
            wake_rx,
        }
    }

    #[test]
    fn resize_becomes_a_background_action_and_wakes_the_loop() {
        let c = channels();
        assert!(forward_event(
            CrosstermEvent::Resize(120, 40),
            &c.input_tx,
            &c.bg_tx
        ));
        assert!(matches!(c.bg_rx.try_recv(), Ok(Action::Resize)));
        assert!(matches!(c.wake_rx.try_recv(), Ok(Wake::Background)));
        assert!(c.input_rx.try_recv().is_err());
    }

    #[test]
    fn key_press_goes_to_the_input_channel_and_wakes_the_loop() {
        let c = channels();
        let key = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        assert!(forward_event(
            CrosstermEvent::Key(key),
            &c.input_tx,
            &c.bg_tx
        ));
        assert_eq!(c.input_rx.try_recv(), Ok(key));
        assert!(matches!(c.wake_rx.try_recv(), Ok(Wake::Input)));
        assert!(c.bg_rx.try_recv().is_err());
    }

    #[test]
    fn key_release_and_focus_are_dropped_without_a_wake() {
        let c = channels();
        let release = KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        for event in [CrosstermEvent::Key(release), CrosstermEvent::FocusGained] {
            assert!(forward_event(event, &c.input_tx, &c.bg_tx));
        }
        assert!(c.input_rx.try_recv().is_err());
        assert!(c.bg_rx.try_recv().is_err());
        assert!(c.wake_rx.try_recv().is_err());
    }

    #[test]
    fn closed_channels_end_the_input_thread() {
        let Channels {
            input_tx,
            input_rx,
            bg_tx,
            bg_rx,
            wake_rx: _wake_rx,
        } = channels();
        drop(input_rx);
        drop(bg_rx);
        let key = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        assert!(!forward_event(CrosstermEvent::Key(key), &input_tx, &bg_tx));
        assert!(!forward_event(
            CrosstermEvent::Resize(120, 40),
            &input_tx,
            &bg_tx
        ));
    }
}
