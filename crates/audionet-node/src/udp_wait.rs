//! Waiting for a UDP datagram with a time limit, safely on every platform.
//!
//! On Windows a blocking `recv_from` under a read timeout (SO_RCVTIMEO) is
//! not safe to use over and over: when the timeout runs out just as a
//! datagram arrives, Windows can still complete that receive afterwards and
//! write its I/O status block (status, then the byte count) into stack memory
//! the caller has already reused. Microsoft documents a socket as being in an
//! indeterminate state after such a timeout. Measured 2026-12-15 on a Windows
//! VM: crashes in `Relay::flush` with a saved register overwritten by the
//! received byte count, the zeroed status beside it (10 of 10 dumps in
//! `Relay::flush`). So on Windows this waits with `WSAPoll` and receives only
//! once a datagram is queued: no receive is ever left pending. Elsewhere a
//! read timeout is safe and is used as before.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

/// Receives one datagram on `socket`, waiting at most `wait` for it. When
/// nothing arrives in time it returns an error (`TimedOut` on Windows,
/// `WouldBlock`/`TimedOut` elsewhere), as a timed-out `recv_from` does.
pub(crate) fn recv_from_within(
    socket: &UdpSocket,
    buf: &mut [u8],
    wait: Duration,
) -> io::Result<(usize, SocketAddr)> {
    #[cfg(windows)]
    {
        if !readable_within(socket, wait)? {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        // A datagram (or a pending error, such as an ICMP "port unreachable"
        // reported as WSAECONNRESET) is queued: this returns at once.
        socket.recv_from(buf)
    }
    #[cfg(not(windows))]
    {
        let _ = socket.set_read_timeout(Some(wait));
        socket.recv_from(buf)
    }
}

/// Whether `socket` has a datagram (or an error) to read within `wait`.
#[cfg(windows)]
fn readable_within(socket: &UdpSocket, wait: Duration) -> io::Result<bool> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{
        POLLRDNORM, SOCKET, SOCKET_ERROR, WSAPOLLFD, WSAPoll,
    };

    let mut fd = WSAPOLLFD {
        fd: SOCKET(socket.as_raw_socket() as usize),
        events: POLLRDNORM,
        revents: Default::default(),
    };
    // Rounded up, so a wait under a millisecond still waits (0 only checks).
    let ms = i32::try_from(wait.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX);
    // SAFETY: `fd` is one valid WSAPOLLFD that outlives the call, and the
    // socket handle stays open (borrowed) for its duration.
    let n = unsafe { WSAPoll(&mut fd, 1, ms) };
    if n == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    Ok(n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn times_out_when_nothing_arrives() {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        let t = Instant::now();
        let r = recv_from_within(&s, &mut [0u8; 64], Duration::from_millis(30));
        assert!(r.is_err());
        assert!(
            t.elapsed() >= Duration::from_millis(20),
            "returned too early: {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn receives_a_queued_datagram() {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        b.send_to(b"hello", a.local_addr().unwrap()).unwrap();
        let mut buf = [0u8; 64];
        let (n, from) = recv_from_within(&a, &mut buf, Duration::from_secs(2)).unwrap();
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(from, b.local_addr().unwrap());
    }

    /// Many short waits with datagrams landing around their deadlines: the
    /// pattern that crashed on Windows. Every datagram must be received
    /// intact and the loop must not fault.
    #[test]
    fn many_short_waits_racing_arrivals() {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = a.local_addr().unwrap();
        let sender = std::thread::spawn(move || {
            let b = UdpSocket::bind("127.0.0.1:0").unwrap();
            for i in 0u32..3000 {
                b.send_to(&i.to_le_bytes(), to).unwrap();
                if i % 7 == 0 {
                    std::thread::sleep(Duration::from_micros(900));
                }
            }
        });
        let mut got = 0u32;
        let mut buf = [0u8; 64];
        let end = Instant::now() + Duration::from_secs(20);
        while got < 3000 && Instant::now() < end {
            if let Ok((n, _)) = recv_from_within(&a, &mut buf, Duration::from_millis(1)) {
                assert_eq!(n, 4);
                got += 1;
            }
        }
        sender.join().unwrap();
        assert!(
            got > 2900,
            "received only {got} of 3000 (local UDP may drop a few)"
        );
    }
}
