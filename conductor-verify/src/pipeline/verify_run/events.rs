//! The events of the commands verify runs (#4760): progress and waits, which a script reports
//! with the event command in `RUNKON_EVENT` (#4616).
//!
//! - [`Relay`] is the step's own channel, the events file the engine gave verify in
//!   `RUNKON_EVENTS_FILE`. Outside a script step there is none, and the commands get no events
//!   variables.
//! - [`CommandEvents`] is one command's file, made empty beside its log, so a background process
//!   a command left behind can't write into the next one's events. The wait loop polls it;
//!   [`Reporter`](super::progress::Reporter) turns a `progress` event into the command's own
//!   progress and writes each wait to the step's file at once.
//!
//! The model, the reader and the writer are runkon-events'; verify has no format of its own.

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use runkon_events::{Channel, EventReader, EventWriter, RejectReason, ScriptEvent, StampedEvent};

/// The most bytes read from a command's events file in one poll; the rest waits for the next.
const POLL_MAX: usize = 64 * 1024;

type Writer = Box<dyn EventWriter + Send + Sync>;
type Reader = Box<dyn EventReader + Send + Sync>;

/// The step's events file, where verify passes its commands' waits on.
pub(super) struct Relay {
    channel: Channel,
    writer: Writer,
}

impl Relay {
    /// The relay of this process's environment: `Ok(None)` outside a script step, `Err` with
    /// the reason when its channel can't be written (a relative path, a format runkon-events
    /// doesn't know).
    pub(super) fn from_env() -> Result<Option<Relay>, String> {
        Channel::from_env().map(Relay::new).transpose()
    }

    /// The relay to `channel`, or why it can't be written.
    pub(super) fn new(channel: Channel) -> Result<Relay, String> {
        let writer = channel.writer().map_err(|e| {
            format!(
                "the events of the commands can't be passed on to {}: {e}",
                channel.file.display()
            )
        })?;
        Ok(Relay { channel, writer })
    }

    /// The format the commands' files are in: the step's own.
    pub(super) fn format(&self) -> &str {
        &self.channel.format
    }

    /// Write `event` to the step's file.
    pub(super) fn write(&self, event: &StampedEvent) -> Result<(), String> {
        self.writer.write(event).map_err(|e| e.to_string())
    }
}

/// What one poll of a command's events file found.
#[derive(Debug, Default)]
pub(super) struct Polled {
    /// The events read, in order.
    pub(super) events: Vec<StampedEvent>,
    /// Why an event was left out, or why the file couldn't be read, one text each.
    pub(super) problems: Vec<String>,
}

/// One command's events file, and how far it is read.
pub(super) struct CommandEvents {
    channel: Channel,
    reader: Reader,
    /// The bytes of the file read so far.
    offset: u64,
    /// The start of an unfinished last event, for the next poll.
    tail: Vec<u8>,
    /// The command reported a wait that it hasn't cleared.
    open_wait: bool,
    /// A failed read of the file was reported: it is reported once.
    read_warned: bool,
    /// A failed write to the step's file was reported for this command.
    pub(super) write_warned: bool,
}

impl CommandEvents {
    /// An empty events file `<log>.events` in `format`, beside the command's log `log`.
    pub(super) fn create(log: &Path, format: &str) -> Result<CommandEvents, String> {
        let mut name = log.as_os_str().to_os_string();
        name.push(".events");
        let file = std::path::absolute(PathBuf::from(name))
            .map_err(|e| format!("the command's events file can't be made: {e}"))?;
        let reader = runkon_events::reader(format).map_err(|e| e.to_string())?;
        File::create(&file).map_err(|e| {
            format!(
                "the command's events file {} can't be made: {e}",
                file.display()
            )
        })?;
        Ok(CommandEvents {
            channel: Channel::new(file, format),
            reader,
            offset: 0,
            tail: Vec::new(),
            open_wait: false,
            read_warned: false,
            write_warned: false,
        })
    }

    /// The two variables to set on the command: its file and the format.
    pub(super) fn vars(&self) -> [(&'static str, OsString); 2] {
        self.channel.vars()
    }

    /// Whether the command reported a wait it hasn't cleared.
    pub(super) fn open_wait(&self) -> bool {
        self.open_wait
    }

    /// How many bytes of the file have been read so far.
    pub(super) fn offset(&self) -> u64 {
        self.offset
    }

    /// The events appended since the last poll, with at most [`POLL_MAX`] new bytes read. A
    /// file that can't be read is a problem the first time only.
    pub(super) fn poll(&mut self) -> Polled {
        let mut out = Polled::default();
        let mut bytes = std::mem::take(&mut self.tail);
        if let Err(e) = self.read_more(&mut bytes) {
            if std::mem::replace(&mut self.read_warned, true) {
                self.tail = bytes;
                return out;
            }
            out.problems.push(format!(
                "the events file {} could not be read: {e}",
                self.channel.file.display()
            ));
        }
        if bytes.is_empty() {
            return out;
        }
        let read = self.reader.read(&bytes);
        for rejected in read.rejected {
            let why = match rejected.reason {
                RejectReason::Malformed { detail } => detail,
                RejectReason::TooLarge { bytes } => format!("{bytes} bytes, over the limit"),
                other => format!("{other:?}"),
            };
            out.problems
                .push(format!("an event of the command could not be read: {why}"));
        }
        for event in &read.events {
            match event.event {
                ScriptEvent::WaitPerson { .. } | ScriptEvent::WaitQuiet { .. } => {
                    self.open_wait = true
                }
                ScriptEvent::WaitClear => self.open_wait = false,
                _ => {}
            }
        }
        out.events = read.events;
        self.tail = bytes.split_off(read.consumed.min(bytes.len()));
        out
    }

    /// Append to `bytes` what the file has past [`CommandEvents::offset`].
    fn read_more(&mut self, bytes: &mut Vec<u8>) -> std::io::Result<()> {
        let mut file = File::open(&self.channel.file)?;
        file.seek(SeekFrom::Start(self.offset))?;
        let n = file.take(POLL_MAX as u64).read_to_end(bytes)?;
        self.offset += n as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
