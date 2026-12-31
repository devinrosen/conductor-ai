//! The stdio transport of `conductor mcp serve` on unix (#4699).
//!
//! rmcp's own adapter reads into a buffer of its own, so the bytes it has read but not yet
//! handed on would be lost when the process `exec`s a new build. This one keeps its buffer
//! where the switch can reach it, and reads only inside [`Transport::receive`], with
//! [`AsyncFd`] on a non-blocking fd: no read is half done while it decides to switch. Writes
//! hold a lock, which the switch takes, so no write is half done either.
//!
//! It also keeps what the switch needs to know: what the client sent at `initialize`, whether
//! it has said `initialized`, and the requests not yet answered.

use std::collections::HashSet;
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use rmcp::model::{ClientJsonRpcMessage, ClientNotification, ClientRequest, JsonRpcMessage};
use rmcp::model::{RequestId, ServerJsonRpcMessage};
use rmcp::transport::Transport;
use rmcp::RoleServer;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::Swapper;

/// How often an idle server looks for a newly installed build.
const LOOK_INTERVAL: Duration = Duration::from_secs(30);

/// How much one read takes at most.
const READ_CHUNK: usize = 64 * 1024;

enum Reader {
    /// A pipe or socket: read on readiness, so the buffer is all there is.
    Poll(AsyncFd<OwnedFd>),
    /// What can't be polled (a regular file): read as rmcp does, and never switch.
    Plain(tokio::fs::File),
}

type Writer = Arc<tokio::sync::Mutex<Option<tokio::fs::File>>>;
type InFlight = Arc<StdMutex<HashSet<RequestId>>>;

fn lock(in_flight: &InFlight) -> MutexGuard<'_, HashSet<RequestId>> {
    in_flight.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) struct SwapTransport {
    reader: Reader,
    reader_fd: RawFd,
    /// Bytes read and not yet handed on, from the start of the next line.
    buf: Vec<u8>,
    eof: bool,
    writer: Writer,
    in_flight: InFlight,
    /// The params of the client's `initialize`, as it sent them.
    peer_info: Option<serde_json::Value>,
    initialized: bool,
    tick: tokio::time::Interval,
    /// `None` when this process never switches.
    swapper: Option<Swapper>,
}

/// What a line of input is.
#[derive(Debug)]
enum Line {
    Message(Box<ClientJsonRpcMessage>),
    Skip,
}

impl SwapTransport {
    /// A transport on `reader` and `writer`. `pending` is input a former build read and didn't
    /// handle, `peer_info` and `initialized` what it knew of the client.
    pub(super) fn new(
        reader: File,
        writer: File,
        swapper: Option<Swapper>,
        pending: Vec<u8>,
        peer_info: Option<serde_json::Value>,
        initialized: bool,
    ) -> Self {
        let reader_fd = reader.as_raw_fd();
        let regular_file = reader.metadata().is_ok_and(|meta| meta.is_file());
        let fd = OwnedFd::from(reader);
        // Linux refuses to poll a regular file. macOS does it, but says nothing for one that has
        // nothing left to read, so the server would wait forever on an empty file: don't ask.
        let polled = if regular_file {
            Err(std::io::Error::other("it is a regular file"))
        } else {
            crate::mcp::stdio::set_nonblocking(reader_fd, true)
                .and_then(|()| AsyncFd::new(fd.try_clone()?))
        };
        let (reader, swapper) = match polled {
            Ok(polled) => (Reader::Poll(polled), swapper),
            Err(e) => {
                let _ = crate::mcp::stdio::set_nonblocking(reader_fd, false);
                if swapper.is_some() {
                    tracing::warn!(
                        "the MCP input can't be polled ({e}); this server won't switch to a \
                         newly installed build"
                    );
                }
                (
                    Reader::Plain(tokio::fs::File::from_std(File::from(fd))),
                    None,
                )
            }
        };
        // `AsyncFd` took a duplicate, which shares the description; keep its fd for the switch.
        let reader_fd = match &reader {
            Reader::Poll(polled) => polled.get_ref().as_raw_fd(),
            Reader::Plain(_) => reader_fd,
        };
        let start = tokio::time::Instant::now() + LOOK_INTERVAL;
        let mut tick = tokio::time::interval_at(start, LOOK_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            reader,
            reader_fd,
            buf: pending,
            eof: false,
            writer: Arc::new(tokio::sync::Mutex::new(Some(tokio::fs::File::from_std(
                writer,
            )))),
            in_flight: Arc::new(StdMutex::new(HashSet::new())),
            peer_info,
            initialized,
            tick,
            swapper,
        }
    }

    /// Whether nothing is being answered and the client is past its handshake.
    fn idle(&self) -> bool {
        self.initialized && lock(&self.in_flight).is_empty()
    }

    /// The next complete line in the buffer, with the length it takes up. At the end of input
    /// what is left counts as a line.
    fn peek_line(&self) -> Option<(usize, &[u8])> {
        match self.buf.iter().position(|b| *b == b'\n') {
            Some(i) => Some((i + 1, &self.buf[..i])),
            None if self.eof && !self.buf.is_empty() => Some((self.buf.len(), &self.buf[..])),
            None => None,
        }
    }

    /// Read more input into the buffer. `Ok(0)` is the end of input.
    async fn fill(reader: &mut Reader, buf: &mut Vec<u8>) -> std::io::Result<usize> {
        let mut chunk = vec![0u8; READ_CHUNK];
        match reader {
            Reader::Poll(fd) => loop {
                let mut guard = fd.readable().await?;
                let read = guard.try_io(|inner| {
                    // SAFETY: `chunk` is valid for `chunk.len()` bytes; the result is checked.
                    let n = unsafe {
                        libc::read(
                            inner.get_ref().as_raw_fd(),
                            chunk.as_mut_ptr().cast(),
                            chunk.len(),
                        )
                    };
                    if n < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(n as usize)
                    }
                });
                match read {
                    Ok(Ok(n)) => {
                        buf.extend_from_slice(&chunk[..n]);
                        return Ok(n);
                    }
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(Err(e)) => return Err(e),
                    Err(_would_block) => continue,
                }
            },
            Reader::Plain(file) => {
                let n = file.read(&mut chunk).await?;
                buf.extend_from_slice(&chunk[..n]);
                Ok(n)
            }
        }
    }

    /// Note what `message` tells about the client and the requests being answered.
    fn note(&mut self, message: &ClientJsonRpcMessage) {
        match message {
            JsonRpcMessage::Request(request) => {
                if let ClientRequest::InitializeRequest(init) = &request.request {
                    self.peer_info = match serde_json::to_value(&init.params) {
                        Ok(v) => Some(v),
                        Err(e) => {
                            eprintln!(
                                "conductor mcp serve: cannot keep the client's initialize params for the next build: {e}; going on without them"
                            );
                            None
                        }
                    };
                }
                lock(&self.in_flight).insert(request.id.clone());
            }
            JsonRpcMessage::Notification(n)
                if matches!(
                    n.notification,
                    ClientNotification::InitializedNotification(_)
                ) =>
            {
                self.initialized = true;
            }
            _ => {}
        }
    }

    /// Switch to the installed build if it is another one that can take over. Returns only
    /// when this process goes on as it is.
    async fn look_for_new_build(&mut self) {
        let Some(swapper) = self.swapper.as_mut() else {
            return;
        };
        let Some(new_sha) = swapper.ready_build().await else {
            return;
        };
        // Paused, the poller sends no notification; locked, no response is half written.
        let _paused = swapper.hub().pause().await;
        let writer = self.writer.lock().await;
        let Some(writer_fd) = writer.as_ref().map(|w| w.as_raw_fd()) else {
            return;
        };
        let handoff = swapper.handoff(self.peer_info.clone(), self.buf.clone());
        let err = swapper.exec(&handoff, self.reader_fd, writer_fd);
        eprintln!(
            "conductor mcp serve: could not switch to build {new_sha}: {err}; going on as build {}",
            swapper.running_sha()
        );
        swapper.mark_failed();
    }

    async fn next_message(&mut self) -> Option<ClientJsonRpcMessage> {
        loop {
            if let Some((len, line)) = self.peek_line() {
                match parse_line(line) {
                    Line::Skip => {
                        self.buf.drain(..len);
                    }
                    Line::Message(message) => {
                        // The line stays in the buffer until this returns, so a switch hands
                        // it over, and so does a receive that is dropped meanwhile.
                        if matches!(*message, JsonRpcMessage::Request(_)) && self.idle() {
                            self.look_for_new_build().await;
                        }
                        self.buf.drain(..len);
                        self.note(&message);
                        return Some(*message);
                    }
                }
                continue;
            }
            if self.eof {
                return None;
            }
            tokio::select! {
                read = Self::fill(&mut self.reader, &mut self.buf) => match read {
                    Ok(0) => self.eof = true,
                    Ok(_) => {}
                    Err(e) => {
                        tracing::error!("Error reading from stream: {e}");
                        self.eof = true;
                    }
                },
                _ = self.tick.tick() => {
                    if self.idle() {
                        self.look_for_new_build().await;
                    }
                }
            }
        }
    }
}

impl Transport<RoleServer> for SwapTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: ServerJsonRpcMessage,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
        let writer = Arc::clone(&self.writer);
        let in_flight = Arc::clone(&self.in_flight);
        let answers = match &item {
            JsonRpcMessage::Response(r) => Some(r.id.clone()),
            JsonRpcMessage::Error(e) => Some(e.id.clone()),
            _ => None,
        };
        async move {
            let mut line = serde_json::to_vec(&item)?;
            line.push(b'\n');
            let mut guard = writer.lock().await;
            let Some(w) = guard.as_mut() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "Transport is closed",
                ));
            };
            // Answered once the line is out. Taken off under the writer lock, before the write,
            // so a client that reads the answer and sends at once finds the server idle; a
            // switch takes the lock, so it waits for the write all the same.
            if let Some(id) = answers {
                lock(&in_flight).remove(&id);
            }
            w.write_all(&line).await?;
            w.flush().await
        }
    }

    fn receive(
        &mut self,
    ) -> impl std::future::Future<Output = Option<ClientJsonRpcMessage>> + Send {
        self.next_message()
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        drop(self.writer.lock().await.take());
        Ok(())
    }
}

/// Parse a line of input as rmcp's own decoder does, except that a line that is no message is
/// skipped with a warning instead of ending the connection.
fn parse_line(line: &[u8]) -> Line {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.iter().all(u8::is_ascii_whitespace) {
        return Line::Skip;
    }
    match serde_json::from_slice::<ClientJsonRpcMessage>(line) {
        Ok(message) => Line::Message(Box::new(message)),
        Err(e) => {
            let value = serde_json::from_slice::<serde_json::Value>(line).ok();
            let method = value
                .as_ref()
                .and_then(|v| v.get("method"))
                .and_then(serde_json::Value::as_str);
            match (&value, method) {
                (Some(v), Some(m)) if should_ignore_notification(v, m) => {
                    tracing::trace!("Ignoring non-MCP notification '{m}' for compatibility");
                }
                _ => tracing::warn!(
                    "skipping MCP input that is no message: {e}: {}",
                    String::from_utf8_lossy(line)
                ),
            }
            Line::Skip
        }
    }
}

/// The methods of the MCP specification, as rmcp's decoder lists them.
fn is_standard_method(method: &str) -> bool {
    matches!(
        method,
        "initialize"
            | "ping"
            | "prompts/get"
            | "prompts/list"
            | "resources/list"
            | "resources/read"
            | "resources/subscribe"
            | "resources/unsubscribe"
            | "resources/templates/list"
            | "tools/call"
            | "tools/list"
            | "completion/complete"
            | "logging/setLevel"
            | "roots/list"
            | "sampling/createMessage"
    ) || is_standard_notification(method)
}

fn is_standard_notification(method: &str) -> bool {
    matches!(
        method,
        "notifications/cancelled"
            | "notifications/initialized"
            | "notifications/message"
            | "notifications/progress"
            | "notifications/prompts/list_changed"
            | "notifications/resources/list_changed"
            | "notifications/resources/updated"
            | "notifications/roots/list_changed"
            | "notifications/tools/list_changed"
    )
}

/// A notification outside the specification, which rmcp's decoder ignores quietly.
fn should_ignore_notification(value: &serde_json::Value, method: &str) -> bool {
    let is_notification = value.get("id").is_none();
    (is_notification && !is_standard_method(method))
        || (method.starts_with("notifications/") && !is_standard_notification(method))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn pipe() -> (File, File) {
        let mut fds = [0i32; 2];
        // SAFETY: `pipe` writes two fds into `fds`; the result is checked.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both fds are new and owned by nothing else.
        unsafe {
            use std::os::fd::FromRawFd;
            (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1]))
        }
    }

    fn transport() -> (SwapTransport, File, File) {
        let (reader, client_out) = pipe();
        let (client_in, writer) = pipe();
        let t = SwapTransport::new(reader, writer, None, Vec::new(), None, false);
        (t, client_out, client_in)
    }

    fn request(id: u64, method: &str) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{}}}}"#)
    }

    fn id_of(message: &ClientJsonRpcMessage) -> Option<RequestId> {
        match message {
            JsonRpcMessage::Request(r) => Some(r.id.clone()),
            _ => None,
        }
    }

    /// A line split across reads is read whole, and two in one read come out one by one.
    #[tokio::test]
    async fn partial_lines_are_put_together() {
        let (mut t, mut client, _in) = transport();
        let (a, b) = (request(1, "ping"), request(2, "tools/list"));
        let all = format!("{a}\n{b}\n");
        let (head, tail) = all.split_at(a.len() / 2);
        client.write_all(head.as_bytes()).unwrap();
        let receive = tokio::spawn(async move {
            let first = t.receive().await;
            let second = t.receive().await;
            (t, first, second)
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.write_all(tail.as_bytes()).unwrap();
        let (mut t, first, second) = receive.await.unwrap();
        assert_eq!(id_of(&first.unwrap()), Some(RequestId::Number(1)));
        assert_eq!(id_of(&second.unwrap()), Some(RequestId::Number(2)));
        assert!(t.buf.is_empty());
        drop(client);
        assert!(t.receive().await.is_none(), "the end of input ends receive");
    }

    /// The last line needs no newline, and a line that is no message is skipped.
    #[tokio::test]
    async fn bad_lines_are_skipped_and_the_last_line_needs_no_newline() {
        let (mut t, mut client, _in) = transport();
        write!(client, "not json\n\r\n{}", request(7, "ping")).unwrap();
        drop(client);
        let message = t.receive().await.unwrap();
        assert_eq!(id_of(&message), Some(RequestId::Number(7)));
        assert!(t.receive().await.is_none());
    }

    /// A request is in flight from when it is received until its answer is written, and the
    /// server is idle only after `initialized`.
    #[tokio::test]
    async fn requests_are_in_flight_until_answered() {
        let (mut t, mut client, _in) = transport();
        writeln!(client, "{}", request(1, "ping")).unwrap();
        writeln!(
            client,
            r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
        )
        .unwrap();
        assert!(t.receive().await.is_some());
        assert!(!t.idle(), "before initialized");
        assert!(t.receive().await.is_some());
        assert!(!t.idle(), "the ping is not answered yet");
        let answer = ServerJsonRpcMessage::response(
            rmcp::model::ServerResult::empty(()),
            RequestId::Number(1),
        );
        t.send(answer).await.unwrap();
        assert!(t.idle(), "answered");
    }

    /// The params of `initialize` are kept as the client sent them.
    #[tokio::test]
    async fn initialize_params_are_kept() {
        let (mut t, mut client, _in) = transport();
        let params = serde_json::json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test-client", "version": "9"},
        });
        let init =
            serde_json::json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":params});
        writeln!(client, "{init}").unwrap();
        t.receive().await.unwrap();
        let kept = t.peer_info.clone().unwrap();
        assert_eq!(kept["clientInfo"]["name"], "test-client");
        assert_eq!(kept["protocolVersion"], "2025-06-18");
    }

    /// Input a former build handed over is read first.
    #[tokio::test]
    async fn pending_input_comes_first() {
        let (reader, mut client) = pipe();
        let (_in, writer) = pipe();
        let pending = format!("{}\n{}", request(1, "ping"), &request(2, "ping")[..10]);
        let mut t = SwapTransport::new(reader, writer, None, pending.into_bytes(), None, true);
        writeln!(client, "{}", &request(2, "ping")[10..]).unwrap();
        assert_eq!(
            id_of(&t.receive().await.unwrap()),
            Some(RequestId::Number(1))
        );
        assert_eq!(
            id_of(&t.receive().await.unwrap()),
            Some(RequestId::Number(2))
        );
    }

    /// A regular file can't be polled: it is read all the same, and the server never switches.
    #[tokio::test]
    async fn a_regular_file_is_read_without_switching() {
        let mut file = tempfile::tempfile().unwrap();
        writeln!(file, "{}", request(3, "ping")).unwrap();
        use std::io::Seek;
        file.rewind().unwrap();
        let (_in, writer) = pipe();
        let mut t = SwapTransport::new(file, writer, None, Vec::new(), None, true);
        assert!(matches!(t.reader, Reader::Plain(_)));
        assert!(t.swapper.is_none());
        assert_eq!(
            id_of(&t.receive().await.unwrap()),
            Some(RequestId::Number(3))
        );
        assert!(t.receive().await.is_none());
    }

    /// An empty file ends at once; macOS would never report it as readable.
    #[tokio::test]
    async fn an_empty_file_is_the_end_of_input() {
        let (_in, writer) = pipe();
        let file = tempfile::tempfile().unwrap();
        let mut t = SwapTransport::new(file, writer, None, Vec::new(), None, true);
        let received = tokio::time::timeout(Duration::from_secs(5), t.receive()).await;
        assert!(received.expect("it waits for more input").is_none());
    }
}
