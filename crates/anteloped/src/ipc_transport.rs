//! Absolute I/O deadlines keep idle or slow peers from occupying worker slots.
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const READ_TIMEOUT: Duration = Duration::from_secs(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "IPC deadline exceeded"))
}

fn wait_ready(stream: &UnixStream, events: libc::c_short, deadline: Instant) -> io::Result<()> {
    loop {
        let timeout = remaining(deadline)?;
        let millis = timeout.as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
        let mut descriptor = libc::pollfd {
            fd: stream.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: descriptor is initialized and valid for this one-element poll.
        let result = unsafe { libc::poll(&mut descriptor, 1, millis) };
        if result > 0 {
            if descriptor.revents & libc::POLLNVAL != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid IPC socket",
                ));
            }
            return Ok(());
        }
        if result == 0 {
            continue;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(super) fn read_request(stream: &mut UnixStream) -> io::Result<Vec<u8>> {
    read_with_deadline(stream, READ_TIMEOUT)
}

fn read_with_deadline(stream: &mut UnixStream, timeout: Duration) -> io::Result<Vec<u8>> {
    stream.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    let mut line = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        wait_ready(stream, libc::POLLIN, deadline)?;
        let count = match stream.read(&mut buffer) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            result => {
                result.map_err(|e| io::Error::new(e.kind(), format!("reading IPC request: {e}")))?
            }
        };
        if count == 0 {
            return Ok(line);
        }
        let end = buffer[..count]
            .iter()
            .position(|b| *b == b'\n')
            .map(|i| i + 1);
        line.extend_from_slice(&buffer[..end.unwrap_or(count)]);
        if line.len() > ac_ipc::MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC request exceeded 64 KiB",
            ));
        }
        if end.is_some() {
            return Ok(line);
        }
    }
}

pub(super) fn write_response(stream: &mut UnixStream, mut bytes: &[u8]) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let deadline = Instant::now() + WRITE_TIMEOUT;
    while !bytes.is_empty() {
        wait_ready(stream, libc::POLLOUT, deadline)?;
        let count = match stream.write(bytes) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            result => result?,
        };
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "IPC peer stopped reading",
            ));
        }
        bytes = &bytes[count..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_and_dripping_clients_cannot_extend_the_deadline() {
        for drip in [false, true] {
            let (mut server, mut client) = UnixStream::pair().unwrap();
            let writer = std::thread::spawn(move || {
                if drip {
                    for _ in 0..10 {
                        if client.write_all(b"x").is_err() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(15));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(150));
                }
            });
            let began = Instant::now();
            assert!(read_with_deadline(&mut server, Duration::from_millis(60)).is_err());
            assert!(began.elapsed() < Duration::from_millis(500));
            drop(server);
            writer.join().unwrap();
        }
    }

    #[test]
    fn newline_and_size_limit_are_enforced() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        client.write_all(b"{}\nignored").unwrap();
        assert_eq!(read_request(&mut server).unwrap(), b"{}\n");
        let writer = std::thread::spawn(move || {
            let _ = client.write_all(&vec![b'x'; ac_ipc::MAX_MESSAGE_BYTES + 1]);
        });
        let error = read_request(&mut server).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error:?}");
        drop(server);
        writer.join().unwrap();
    }
}
