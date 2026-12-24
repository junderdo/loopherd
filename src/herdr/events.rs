//! herdr's socket API, over the socket [`super::Herdr::socket`] names: a Unix
//! socket on Unix, herdr's named pipe on Windows. Uses only std, interprocess,
//! serde_json and anyhow, so the live tests can include it.

use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use interprocess::local_socket::{GenericFilePath, Stream, ToFsName, prelude::*};
use serde_json::{Value, json};

/// The local-socket name herdr serves `socket` under: the path itself on
/// Unix, `\\.\pipe\<path>` on Windows, where the path is only a marker file.
fn local_name(socket: &Path) -> OsString {
    if cfg!(windows) {
        let mut pipe = OsString::from(r"\\.\pipe\");
        pipe.push(socket);
        pipe
    } else {
        socket.into()
    }
}

/// A connection to herdr's socket at `socket`.
fn connect(socket: &Path) -> Result<Stream> {
    local_name(socket)
        .to_fs_name::<GenericFilePath>()
        .and_then(Stream::connect)
        .map_err(|e| connect_failed(socket, e))
}

fn connect_failed(socket: &Path, e: io::Error) -> anyhow::Error {
    let denied = e.kind() == ErrorKind::PermissionDenied;
    let e = anyhow::Error::new(e).context(format!("connect to herdr at {}", socket.display()));
    match (denied, cfg!(windows)) {
        (true, true) => {
            e.context("herdr refused the connection: run herdr and loopherd at the same elevation")
        }
        (true, false) => e.context(format!(
            "herdr's socket refused the connection: check the permissions on {} and its directory",
            socket.display()
        )),
        (false, _) => e,
    }
}

/// Sends `request` to herdr at `socket` and reads its first reply line,
/// waiting up to `timeout`. Returns the line and the connection.
pub fn call(socket: &Path, request: &Value, timeout: Duration) -> Result<(String, Lines)> {
    let method = request["method"].as_str().unwrap_or("the request");
    let mut stream = connect(socket)?;
    writeln!(stream, "{request}").with_context(|| format!("send {method}"))?;
    let mut lines = Lines(BufReader::new(Polled(stream)));
    let never = AtomicBool::new(false);
    match lines.next(Some(Instant::now() + timeout), &never) {
        Got::Line(line) => Ok((line, lines)),
        Got::TimedOut => bail!("herdr didn't answer {method} within {timeout:?}"),
        Got::Ended => bail!("herdr closed the connection before answering {method}"),
    }
}

/// How often a read with nothing to read looks again, on Windows.
const POLL: Duration = Duration::from_millis(25);

/// Reply lines from herdr.
pub struct Lines(BufReader<Polled>);

/// herdr's connection. On Unix reads block, for at most the receive timeout
/// if one is set. Pipes have no read timeout, and their nonblocking mode is a
/// legacy one that fails once a request is written, so on Windows a read
/// first peeks, as herdr's own client does, and fails with `WouldBlock`
/// rather than wait.
pub struct Polled(Stream);

/// Closes herdr's end now: on Unix past the clone [`Lines::closer`] holds; on
/// Windows past interprocess's one linger thread, which a pipe whose unread
/// request herdr never reads would block for every pipe dropped after it.
impl Drop for Polled {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let Stream::UdSocket(socket) = &self.0;
            let _ = socket.inner().shutdown(std::net::Shutdown::Both);
        }
        #[cfg(windows)]
        {
            let Stream::NamedPipe(pipe) = &self.0;
            pipe.inner().assume_flushed();
        }
    }
}

impl Read for Polled {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(windows)]
        if waiting(&self.0)? == 0 {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.0.read(buf)
    }
}

/// Bytes ready to read from the pipe; fails once herdr has closed it and
/// every byte is read.
#[cfg(windows)]
fn waiting(stream: &Stream) -> io::Result<u32> {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    let Stream::NamedPipe(pipe) = stream;
    let mut available = 0;
    // SAFETY: the handle is open for the borrow, and only `available` is written.
    let peeked = unsafe {
        windows_sys::Win32::System::Pipes::PeekNamedPipe(
            pipe.as_handle().as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    match peeked {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(available),
    }
}

enum Got {
    Line(String),
    /// Closed, failed, stopped, or a line over [`MAX_LINE`] bytes.
    Ended,
    TimedOut,
}

impl Lines {
    /// The next line, waiting until `deadline` or until `stop` is set.
    fn next(&mut self, deadline: Option<Instant>, stop: &AtomicBool) -> Got {
        let mut line = Vec::new();
        loop {
            if stop.load(Ordering::Relaxed) {
                return Got::Ended;
            }
            #[cfg(unix)]
            {
                let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                if left == Some(Duration::ZERO) {
                    return Got::TimedOut;
                }
                if self.0.get_ref().0.set_recv_timeout(left).is_err() {
                    return Got::Ended;
                }
            }
            // One read a pass, so a reply trickling in can't outrun the deadline.
            let idle = match self.0.fill_buf() {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => true,
                // A read with a receive timeout fails on any signal, SA_RESTART or not.
                Err(e) if e.kind() == ErrorKind::Interrupted => false,
                Err(_) => return Got::Ended,
                Ok([]) if line.is_empty() => return Got::Ended,
                Ok([]) => return Got::Line(String::from_utf8_lossy(&line).into_owned()),
                Ok(read) => {
                    let read = &read[..read.len().min(MAX_LINE + 1 - line.len())];
                    let end = read.iter().position(|&b| b == b'\n');
                    let taken = end.map_or(read.len(), |i| i + 1);
                    line.extend_from_slice(&read[..taken]);
                    self.0.consume(taken);
                    match end {
                        Some(_) => return Got::Line(String::from_utf8_lossy(&line).into_owned()),
                        None if line.len() > MAX_LINE => return Got::Ended,
                        None => false,
                    }
                }
            };
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Got::TimedOut;
            }
            if idle && cfg!(windows) {
                std::thread::sleep(POLL);
            }
        }
    }

    /// Ends a blocked read from another thread: on Unix by shutting the
    /// socket down; on Windows the reader sees `stop` at its next poll.
    fn closer(&self) -> Result<impl FnOnce() + Send + 'static> {
        #[cfg(unix)]
        {
            let Stream::UdSocket(socket) = &self.0.get_ref().0;
            let socket = socket.inner().try_clone().context("clone the connection")?;
            Ok(move || {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            })
        }
        #[cfg(windows)]
        Ok(|| {})
    }
}

/// How long herdr gets to acknowledge a subscription.
const ACK_TIMEOUT: Duration = Duration::from_secs(5);
/// Longer lines end the stream rather than grow without bound.
const MAX_LINE: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subscription {
    PaneCreated,
    PaneClosed,
    AgentDetected,
    /// herdr has no global status subscription: one entry per pane.
    AgentStatusChanged(String),
}

impl Subscription {
    fn json(&self) -> Value {
        match self {
            Subscription::PaneCreated => json!({"type": "pane.created"}),
            Subscription::PaneClosed => json!({"type": "pane.closed"}),
            Subscription::AgentDetected => json!({"type": "pane.agent_detected"}),
            Subscription::AgentStatusChanged(pane) => {
                json!({"type": "pane.agent_status_changed", "pane_id": pane})
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pushed {
    /// Any pushed event, whatever its kind.
    Event,
    /// The connection is over: closed, dropped, or herdr lost events.
    Ended,
}

/// herdr has no pane by an id it was given, or none running yet: a subscribe
/// naming one rejects the whole request. Find it with `anyhow::Error::is`.
#[derive(Debug)]
pub struct PaneNotFound;

impl std::fmt::Display for PaneNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("herdr has no such pane running")
    }
}

impl std::error::Error for PaneNotFound {}

/// An open subscription; dropping it closes the connection.
pub struct Connection(Option<Box<dyn FnOnce() + Send>>);

impl Connection {
    pub fn new(close: impl FnOnce() + Send + 'static) -> Connection {
        Connection(Some(Box::new(close)))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(close) = self.0.take() {
            close();
        }
    }
}

pub type OnPush = Box<dyn Fn(Pushed) + Send + Sync>;

pub trait Subscriber: Send {
    /// Opens a connection for `subscriptions` and returns once herdr has
    /// started it. `on_push` then gets each pushed event, and [`Pushed::Ended`]
    /// once the connection ends, including when it is closed by dropping.
    fn subscribe(&self, subscriptions: &[Subscription], on_push: OnPush) -> Result<Connection>;
}

pub struct SocketSubscriber {
    socket: Option<PathBuf>,
}

impl SocketSubscriber {
    /// `None` when herdr couldn't name its socket; every subscribe then fails.
    pub fn new(socket: Option<PathBuf>) -> SocketSubscriber {
        SocketSubscriber { socket }
    }
}

impl Subscriber for SocketSubscriber {
    fn subscribe(&self, subscriptions: &[Subscription], on_push: OnPush) -> Result<Connection> {
        let socket = self.socket.as_ref().context("herdr named no socket")?;
        let mut lines = start(socket, subscriptions)?;
        let close = lines.closer()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            // Every line after the acknowledgment is an event, except the
            // error (`events_lost`) herdr sends before closing.
            while let Got::Line(line) = lines.next(None, &stopped) {
                match parse(&line) {
                    Line::Error(_) => break,
                    _ => on_push(Pushed::Event),
                }
            }
            // Closes the connection before saying so.
            drop(lines);
            on_push(Pushed::Ended);
        });
        Ok(Connection::new(move || {
            stop.store(true, Ordering::Relaxed);
            close();
        }))
    }
}

fn start(socket: &Path, subscriptions: &[Subscription]) -> Result<Lines> {
    let request = json!({
        "id": "loopherd",
        "method": "events.subscribe",
        "params": {"subscriptions": subscriptions.iter().map(Subscription::json).collect::<Vec<_>>()},
    });
    let (ack, lines) = call(socket, &request, ACK_TIMEOUT)?;
    match parse(&ack) {
        Line::Started => Ok(lines),
        Line::Error(code) if code == "pane_not_found" => bail!(PaneNotFound),
        Line::Error(code) => bail!("herdr refused events.subscribe: {code}"),
        _ => bail!("unexpected events.subscribe reply: {}", ack.trim()),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Line {
    Started,
    Event,
    Error(String),
    Other,
}

/// herdr spells event kinds both `pane.x` and `pane_x`; any kind is an event.
fn parse(line: &str) -> Line {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Line::Other;
    };
    if let Some(code) = value["error"]["code"].as_str() {
        return Line::Error(code.into());
    }
    if value["result"]["type"] == "subscription_started" {
        Line::Started
    } else if value["event"].is_string() {
        Line::Event
    } else {
        Line::Other
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::mpsc::{self, Receiver};

    use interprocess::local_socket::{Listener, ListenerOptions};

    use super::*;

    /// Listens where herdr would for `socket`.
    fn listen(socket: &Path) -> Listener {
        let name = local_name(socket).to_fs_name::<GenericFilePath>().unwrap();
        ListenerOptions::new().name(name).create_sync().unwrap()
    }

    /// A temp dir under `base` for a test's socket. On Linux its path goes
    /// through an open descriptor of `base`, so a long `TMPDIR` doesn't push
    /// the socket's past the 108 bytes of `sun_path`.
    fn socket_dir(base: &Path) -> tempfile::TempDir {
        #[cfg(target_os = "linux")]
        let base = &{
            use std::os::fd::IntoRawFd;
            // Left open: the path must outlive the dir and any listener in it.
            let fd = std::fs::File::open(base).unwrap().into_raw_fd();
            PathBuf::from(format!("/proc/self/fd/{fd}"))
        };
        tempfile::tempdir_in(base).unwrap()
    }

    const STARTED: &str = r#"{"id":"loopherd","result":{"type":"subscription_started"}}"#;

    /// A one-connection stand-in for herdr: replies with `lines`, then holds
    /// the connection open until the client closes it. Yields the request line,
    /// then `"closed"` once the client hangs up.
    fn server(lines: &'static [&'static str]) -> (tempfile::TempDir, PathBuf, Receiver<String>) {
        let dir = socket_dir(&std::env::temp_dir());
        let socket = dir.path().join("herdr.sock");
        let listener = listen(&socket);
        let (seen, saw) = mpsc::channel();
        std::thread::spawn(move || {
            let stream = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let _ = seen.send(request);
            for line in lines {
                writeln!(&stream, "{line}").unwrap();
            }
            let mut rest = String::new();
            while reader.read_line(&mut rest).unwrap_or(0) > 0 {}
            let _ = seen.send("closed".into());
        });
        (dir, socket, saw)
    }

    fn pushes() -> (OnPush, Receiver<Pushed>) {
        let (tx, rx) = mpsc::channel();
        (
            Box::new(move |p| {
                let _ = tx.send(p);
            }),
            rx,
        )
    }

    fn next(rx: &Receiver<Pushed>) -> Pushed {
        rx.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_test_socket_under_a_temp_dir_longer_than_sun_path_is_reachable_and_cleaned_up() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("x".repeat(160));
        std::fs::create_dir(&base).unwrap();
        let entries = || std::fs::read_dir(&base).unwrap().count();
        let dir = socket_dir(&base);
        let socket = dir.path().join("herdr.sock");
        let _listener = listen(&socket);
        connect(&socket).unwrap();
        assert_eq!(entries(), 1, "the socket's dir isn't under the base");
        drop(dir);
        assert_eq!(entries(), 0);
    }

    #[test]
    fn sends_one_status_entry_per_pane_alongside_lifecycle_entries() {
        let (_dir, socket, saw) = server(&[STARTED]);
        let (on_push, _rx) = pushes();
        let subscriptions = [
            Subscription::PaneCreated,
            Subscription::PaneClosed,
            Subscription::AgentDetected,
            Subscription::AgentStatusChanged("w1:p1".into()),
        ];
        let _connection = SocketSubscriber::new(Some(socket))
            .subscribe(&subscriptions, on_push)
            .unwrap();
        let request: Value = serde_json::from_str(&saw.recv().unwrap()).unwrap();
        assert_eq!(
            request,
            json!({"id": "loopherd", "method": "events.subscribe", "params": {"subscriptions": [
                {"type": "pane.created"},
                {"type": "pane.closed"},
                {"type": "pane.agent_detected"},
                {"type": "pane.agent_status_changed", "pane_id": "w1:p1"},
            ]}})
        );
    }

    #[test]
    fn every_event_kind_in_either_spelling_is_pushed_and_events_lost_ends_it() {
        let (_dir, socket, _saw) = server(&[
            STARTED,
            r#"{"data":{"agent_status":"working","pane_id":"w1:p1","workspace_id":"w1"},"event":"pane.agent_status_changed"}"#,
            r#"{"data":{"pane_id":"w1:p1","type":"pane_agent_detected","workspace_id":"w1"},"event":"pane_agent_detected"}"#,
            r#"{"data":{"pane_id":"w1:p3","type":"pane_closed"},"event":"pane.closed"}"#,
            r#"{"data":{},"event":"pane_something_new"}"#,
            r#"{"error":{"code":"events_lost","message":"subscriber fell behind"}}"#,
        ]);
        let (on_push, rx) = pushes();
        let _connection = SocketSubscriber::new(Some(socket))
            .subscribe(&[Subscription::PaneCreated], on_push)
            .unwrap();
        let got: Vec<Pushed> = (0..5).map(|_| next(&rx)).collect();
        assert_eq!(
            got,
            [
                Pushed::Event,
                Pushed::Event,
                Pushed::Event,
                Pushed::Event,
                Pushed::Ended
            ]
        );
    }

    #[test]
    fn an_unknown_pane_is_refused_as_pane_not_found() {
        let (_dir, socket, _saw) =
            server(&[r#"{"error":{"code":"pane_not_found","message":"pane w9:p9 not found"}}"#]);
        let (on_push, _rx) = pushes();
        let refused = SocketSubscriber::new(Some(socket))
            .subscribe(&[Subscription::AgentStatusChanged("w9:p9".into())], on_push);
        assert!(refused.err().unwrap().is::<PaneNotFound>());
    }

    #[test]
    fn the_local_name_is_herdrs_pipe_on_windows_and_the_path_elsewhere() {
        let socket = Path::new(r"C:\Users\me\AppData\Roaming\herdr\herdr.sock");
        let expected = match cfg!(windows) {
            true => r"\\.\pipe\C:\Users\me\AppData\Roaming\herdr\herdr.sock",
            false => r"C:\Users\me\AppData\Roaming\herdr\herdr.sock",
        };
        assert_eq!(local_name(socket), expected);
    }

    #[test]
    fn an_access_denied_connect_says_to_match_elevation_on_windows_else_to_check_permissions() {
        let socket = Path::new("/run/herdr/herdr.sock");
        let denied = io::Error::from(ErrorKind::PermissionDenied);
        let e = format!("{:#}", connect_failed(socket, denied));
        assert_eq!(e.contains("same elevation"), cfg!(windows), "{e}");
        if cfg!(unix) {
            assert!(
                e.contains("check the permissions on /run/herdr/herdr.sock"),
                "{e}"
            );
        }
        let missing = io::Error::from(ErrorKind::NotFound);
        let e = format!("{:#}", connect_failed(socket, missing));
        assert!(
            !e.contains("elevation") && !e.contains("permissions on"),
            "{e}"
        );
    }

    #[test]
    fn an_unanswered_subscribe_times_out_and_closes_rather_than_hanging() {
        let dir = socket_dir(&std::env::temp_dir());
        let socket = dir.path().join("herdr.sock");
        let listener = listen(&socket);
        let (accepted, saw_accept) = mpsc::channel();
        let (gave_up, given_up) = mpsc::channel::<()>();
        let (closed, saw_close) = mpsc::channel();
        std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            let _ = accepted.send(());
            let _ = given_up.recv();
            // Never reads the request, so only a client that closes without
            // waiting for it to be read makes a write fail.
            while stream.write_all(b"\n").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = closed.send(());
        });
        let request = json!({"id": "loopherd", "method": "events.subscribe"});
        let started = Instant::now();
        let e = call(&socket, &request, Duration::from_millis(200))
            .err()
            .unwrap();
        assert!(e.to_string().contains("didn't answer"), "{e:#}");
        assert!(started.elapsed() < Duration::from_secs(3));
        // A pipe the client closed before the server's accept ran is never
        // accepted: interprocess drops it and waits for another client.
        saw_accept.recv_timeout(Duration::from_secs(2)).expect(
            "the server never accepted, so it reached accept only after the client gave up \
             (a scheduling stall, not a revert of the pipe-drop fix) or accept failed",
        );
        gave_up.send(()).unwrap();
        saw_close
            .recv_timeout(Duration::from_secs(2))
            .expect("herdr never saw the abandoned connection close");
    }

    #[test]
    fn a_reply_trickled_without_a_newline_still_times_out_on_time() {
        let dir = socket_dir(&std::env::temp_dir());
        let socket = dir.path().join("herdr.sock");
        let listener = listen(&socket);
        let (held, hold) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            while hold.recv_timeout(Duration::from_millis(50)).is_err() {
                if stream.write_all(b"x").is_err() {
                    return;
                }
            }
        });
        let request = json!({"id": "loopherd", "method": "events.subscribe"});
        let started = Instant::now();
        let e = call(&socket, &request, Duration::from_millis(200))
            .err()
            .unwrap();
        assert!(e.to_string().contains("didn't answer"), "{e:#}");
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "{:?}",
            started.elapsed()
        );
        drop(held);
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_interrupting_the_wait_for_an_answer_doesnt_end_the_call() {
        use std::os::unix::thread::JoinHandleExt;
        use std::sync::atomic::AtomicUsize;
        static HANDLED: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn count(_: libc::c_int) {
            HANDLED.fetch_add(1, Ordering::SeqCst);
        }
        // SAFETY: a zeroed sigaction with only a handler set is valid, and
        // SIGURG is otherwise ignored, so a handler that only counts changes nothing else.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = count as extern "C" fn(libc::c_int) as libc::sighandler_t;
            assert_eq!(
                libc::sigaction(libc::SIGURG, &action, std::ptr::null_mut()),
                0
            );
        }
        let dir = socket_dir(&std::env::temp_dir());
        let socket = dir.path().join("herdr.sock");
        let listener = listen(&socket);
        let (handled, handled_while_waiting) = mpsc::channel();
        std::thread::spawn(move || {
            let stream = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            reader.read_line(&mut String::new()).unwrap();
            let asked = HANDLED.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            let _ = handled.send(HANDLED.load(Ordering::SeqCst) - asked);
            writeln!(&stream, "{STARTED}").unwrap();
            while reader.read_line(&mut String::new()).unwrap_or(0) > 0 {}
        });
        let request = json!({"id": "loopherd", "method": "events.subscribe"});
        let caller = std::thread::spawn(move || {
            call(&socket, &request, Duration::from_secs(5)).map(|(line, _)| line)
        });
        while !caller.is_finished() {
            // SAFETY: the thread isn't joined until below, so its id stays valid.
            unsafe { libc::pthread_kill(caller.as_pthread_t(), libc::SIGURG) };
            std::thread::sleep(Duration::from_millis(20));
        }
        let answer = caller.join().unwrap().unwrap();
        assert_eq!(answer.trim(), STARTED);
        let handled = handled_while_waiting.recv().unwrap();
        assert!(handled > 0, "no signal landed while the read waited");
    }

    #[test]
    fn a_missing_socket_fails() {
        let (on_push, _rx) = pushes();
        let dir = socket_dir(&std::env::temp_dir());
        let missing = SocketSubscriber::new(Some(dir.path().join("none.sock")))
            .subscribe(&[Subscription::PaneCreated], on_push);
        assert!(missing.is_err());
        let (on_push, _rx) = pushes();
        let unnamed = SocketSubscriber::new(None).subscribe(&[Subscription::PaneCreated], on_push);
        assert!(unnamed.is_err());
    }

    #[test]
    fn dropping_the_connection_closes_it_and_ends_the_pushes() {
        let (_dir, socket, saw) = server(&[STARTED]);
        let (on_push, rx) = pushes();
        let connection = SocketSubscriber::new(Some(socket))
            .subscribe(&[Subscription::PaneCreated], on_push)
            .unwrap();
        saw.recv().unwrap();
        drop(connection);
        assert_eq!(saw.recv_timeout(Duration::from_secs(5)).unwrap(), "closed");
        assert_eq!(next(&rx), Pushed::Ended);
    }

    #[test]
    fn an_event_pushed_after_a_quiet_spell_arrives_and_stopping_still_ends_the_pushes() {
        let dir = socket_dir(&std::env::temp_dir());
        let socket = dir.path().join("herdr.sock");
        let listener = listen(&socket);
        let (closed, hung_up) = mpsc::channel();
        std::thread::spawn(move || {
            let stream = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            reader.read_line(&mut String::new()).unwrap();
            writeln!(&stream, "{STARTED}").unwrap();
            std::thread::sleep(Duration::from_millis(300));
            writeln!(&stream, r#"{{"data":{{}},"event":"pane.closed"}}"#).unwrap();
            while reader.read_line(&mut String::new()).unwrap_or(0) > 0 {}
            let _ = closed.send(());
        });
        let (on_push, rx) = pushes();
        let connection = SocketSubscriber::new(Some(socket))
            .subscribe(&[Subscription::PaneClosed], on_push)
            .unwrap();
        assert_eq!(next(&rx), Pushed::Event);
        drop(connection);
        assert_eq!(next(&rx), Pushed::Ended);
        hung_up
            .recv_timeout(Duration::from_secs(5))
            .expect("herdr never saw the connection close");
    }

    #[test]
    fn a_line_over_1_mib_ends_the_pushes() {
        let long: &'static str = "x".repeat(MAX_LINE + 1).leak();
        let lines = vec![STARTED, long, r#"{"data":{},"event":"pane.closed"}"#];
        let (_dir, socket, _saw) = server(lines.leak());
        let (on_push, rx) = pushes();
        let _connection = SocketSubscriber::new(Some(socket))
            .subscribe(&[Subscription::PaneCreated], on_push)
            .unwrap();
        assert_eq!(next(&rx), Pushed::Ended);
    }

    #[test]
    fn a_line_of_exactly_1_mib_is_an_event() {
        let (head, tail) = (r#"{"event":"pane.closed","data":""#, r#""}"#);
        let padding = "x".repeat(MAX_LINE - head.len() - tail.len());
        let full: &'static str = format!("{head}{padding}{tail}").leak();
        let (_dir, socket, _saw) = server(vec![STARTED, full].leak());
        let (on_push, rx) = pushes();
        let _connection = SocketSubscriber::new(Some(socket))
            .subscribe(&[Subscription::PaneCreated], on_push)
            .unwrap();
        assert_eq!(next(&rx), Pushed::Event);
    }

    #[test]
    fn herdr_hanging_up_ends_the_pushes() {
        let dir = socket_dir(&std::env::temp_dir());
        let socket = dir.path().join("herdr.sock");
        let listener = listen(&socket);
        std::thread::spawn(move || {
            let stream = listener.accept().unwrap();
            BufReader::new(&stream)
                .read_line(&mut String::new())
                .unwrap();
            writeln!(&stream, "{STARTED}").unwrap();
        });
        let (on_push, rx) = pushes();
        let _connection = SocketSubscriber::new(Some(socket))
            .subscribe(&[Subscription::PaneCreated], on_push)
            .unwrap();
        assert_eq!(next(&rx), Pushed::Ended);
    }
}
