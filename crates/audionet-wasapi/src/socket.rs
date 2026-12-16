//! Waiting on a UDP socket with WinSock's `WSAPoll`, for `audionet-node`
//! (which forbids `unsafe`). Not audio, but this crate is where AudioNet's
//! Windows `unsafe` lives.
//!
//! Why: a blocking `recv_from` under a read timeout is unsafe to repeat on
//! Windows — when the timeout runs out just as a datagram arrives, Windows
//! can complete that receive afterwards and write its I/O status block into
//! stack memory the caller has reused (see `audionet-node`'s `udp_wait`).

use std::io;
use std::net::UdpSocket;
use std::os::windows::io::AsRawSocket;
use std::time::Duration;

use windows::Win32::Networking::WinSock::{POLLRDNORM, SOCKET, SOCKET_ERROR, WSAPOLLFD, WSAPoll};

/// Whether `socket` has a datagram (or a pending error) to read within
/// `wait`. Starts no receive, so nothing is ever left pending.
pub fn readable_within(socket: &UdpSocket, wait: Duration) -> io::Result<bool> {
    let mut fd = WSAPOLLFD {
        fd: SOCKET(socket.as_raw_socket() as usize),
        events: POLLRDNORM,
        revents: Default::default(),
    };
    // Rounded up, so a wait under a millisecond still waits (0 only checks).
    let ms = i32::try_from(wait.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX);
    // SAFETY: `fd` is a single valid WSAPOLLFD that outlives the call, and
    // the socket handle stays open (borrowed from `socket`) throughout.
    let n = unsafe { WSAPoll(&mut fd, 1, ms) };
    if n == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    Ok(n > 0)
}
