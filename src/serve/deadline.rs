//! A TCP stream whose reads all share one deadline. It sits under TLS, which would otherwise wait on a record dripped in byte by byte for as long as the drip lasts.

use std::io::{self, IoSlice, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

pub struct DeadlineStream {
    tcp: TcpStream,
    deadline: Option<Instant>,
}

impl DeadlineStream {
    pub fn new(tcp: TcpStream, deadline: Instant) -> Self {
        DeadlineStream {
            tcp,
            deadline: Some(deadline),
        }
    }

    /// Drops the deadline; from here each read waits up to `timeout`.
    pub fn time_each_read(&mut self, timeout: Duration) -> io::Result<()> {
        self.deadline = None;
        self.tcp.set_read_timeout(Some(timeout))
    }

    /// Every read from here shares `deadline`.
    pub fn end_reads_at(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "request too slow"));
            }
            self.tcp.set_read_timeout(Some(left))?;
        }
        self.tcp.read(buf)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp.write(buf)
    }

    /// The default sends only the first buffer, splitting a TLS flight into small packets that stall on delayed ACKs.
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.tcp.write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn several_buffers_go_out_in_one_write() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut stream = DeadlineStream::new(tcp, Instant::now());
        let bufs = [IoSlice::new(b"one"), IoSlice::new(b"two")];
        assert_eq!(stream.write_vectored(&bufs).unwrap(), 6);
    }

    #[test]
    fn a_read_past_the_deadline_times_out_and_leaves_the_read_timeout_alone() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.write_all(b"late").unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let before = tcp.read_timeout().unwrap();
        let mut stream = DeadlineStream::new(tcp, Instant::now());

        let late = stream.read(&mut [0; 4]).unwrap_err();

        assert_eq!(late.kind(), io::ErrorKind::TimedOut);
        assert_eq!(stream.tcp.read_timeout().unwrap(), before);
    }
}
