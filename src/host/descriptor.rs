use super::{Events, Interest};
use core::{
    ffi::c_int,
    future::poll_fn,
    task::{Context, Poll},
};
use libc::{
    ENOTSOCK, F_GETFL, F_SETFL, MSG_NOSIGNAL, O_NONBLOCK, SO_TYPE, SOL_SOCKET, fcntl, getsockopt,
    read, send,
};
use std::{
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
};

#[derive(Clone, Copy)]
enum Kind {
    Socket,
    File,
}

/// An owned wake direction for an external producer.
///
/// Enqueue the producer's data before calling [`notify`](Self::notify). Wakes
/// may coalesce; the receiving I/O owner must check its data before waiting.
/// Clones own separate OS descriptors and contain no scoped Rust pointers.
pub struct Notification(OwnedFd);

/// Open a notification direction and its asynchronous reader.
///
/// The reader receives bytes while producers are alive, and EOF after the last
/// producer is dropped and queued bytes are read. The bytes carry no payload or
/// count: read readiness means the I/O owner should check its external data.
pub fn notification() -> io::Result<(Notification, Io)> {
    let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
    let writer = Io::new(writer.into())?;
    Ok((Notification(writer.into()), Io::new(reader.into())?))
}

impl Notification {
    /// Duplicate the wake descriptor for another producer.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }

    /// Make the reader ready without waiting for it or allocating Rust memory.
    /// A full socket already holds a wake, so additional wakes coalesce.
    /// A closed reader returns an I/O error without raising SIGPIPE.
    pub fn notify(&self) -> io::Result<()> {
        let byte = [1u8];
        loop {
            // SAFETY: the socket is nonblocking and the complete one-byte
            // buffer remains valid for the call. NOSIGNAL converts a closed
            // reader into an error. This private descriptor retains its mode.
            let written = unsafe {
                send(
                    self.0.as_raw_fd(),
                    byte.as_ptr().cast(),
                    byte.len(),
                    MSG_NOSIGNAL,
                )
            };
            if written == 1 {
                return Ok(());
            }
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return Ok(()),
                _ => return Err(error),
            }
        }
    }
}

/// One nonblocking host descriptor, owned by its I/O participant.
///
/// Reads and writes borrow this handle exclusively. For independent directions,
/// duplicate the descriptor with [`try_clone`](Self::try_clone) and give each
/// handle to its owner. Pending operations use the host entry point's queue;
/// dropping them removes their readiness registration.
pub struct Io {
    fd: OwnedFd,
    kind: Kind,
}

impl Io {
    /// Take ownership of a descriptor and enable nonblocking I/O.
    /// File status flags are shared with any existing OS duplicates; keep
    /// nonblocking mode enabled while these handles are in use.
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        let flags = loop {
            // SAFETY: the owned descriptor is live and F_GETFL takes no third argument.
            let flags = unsafe { fcntl(fd.as_raw_fd(), F_GETFL) };
            if flags >= 0 {
                break flags;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        };
        let kind = loop {
            let mut socket_type: c_int = 0;
            let mut length = size_of::<c_int>() as u32;
            // SAFETY: SO_TYPE writes an int into the complete writable buffer.
            // Querying the descriptor's kind performs no stream operation.
            if unsafe {
                getsockopt(
                    fd.as_raw_fd(),
                    SOL_SOCKET,
                    SO_TYPE,
                    (&mut socket_type as *mut c_int).cast(),
                    &mut length,
                )
            } == 0
            {
                break Kind::Socket;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                _ if error.raw_os_error() == Some(ENOTSOCK) => break Kind::File,
                _ => return Err(error),
            }
        };
        loop {
            // SAFETY: F_SETFL takes one promoted int containing file status flags.
            if unsafe { fcntl(fd.as_raw_fd(), F_SETFL, flags | O_NONBLOCK) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        #[cfg(target_os = "macos")]
        if matches!(kind, Kind::File) {
            loop {
                // SAFETY: Darwin F_SETNOSIGPIPE takes one int, suppressing
                // SIGPIPE on this open file without changing dispositions.
                if unsafe { fcntl(fd.as_raw_fd(), libc::F_SETNOSIGPIPE, 1) } == 0 {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
        Ok(Self { fd, kind })
    }

    /// Duplicate this OS descriptor without sharing Rust mutable storage.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            fd: self.fd.try_clone()?,
            kind: self.kind,
        })
    }

    /// Read into the caller's buffer. Zero bytes reports EOF or an empty buffer.
    /// Requires the host entry point when the descriptor is not ready.
    pub async fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut interest = None;
        poll_fn(|cx| {
            loop {
                // SAFETY: the descriptor is live and buffer is exclusively writable
                // for its declared length. The call retains neither pointer.
                let count = unsafe {
                    read(
                        self.fd.as_raw_fd(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                if count >= 0 {
                    return Poll::Ready(Ok(count as usize));
                }
                let error = io::Error::last_os_error();
                match error.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => {
                        return self.wait(cx, &mut interest, false);
                    }
                    _ => return Poll::Ready(Err(error)),
                }
            }
        })
        .await
    }

    /// Write a prefix and return its length, or zero for an empty buffer.
    ///
    /// A pending call has accepted no bytes. Cancellation removes its readiness
    /// registration. Keep the returned byte count with the output owner when
    /// writing a framed stream across cancellation boundaries. Requires the
    /// host entry point when the descriptor cannot accept bytes immediately.
    pub async fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut interest = None;
        poll_fn(|cx| match self.try_write(buffer) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                self.wait(cx, &mut interest, true)
            }
            result => Poll::Ready(result),
        })
        .await
    }

    fn try_write(&self, buffer: &[u8]) -> io::Result<usize> {
        loop {
            let result = match self.kind {
                Kind::Socket => {
                    // SAFETY: the live socket and initialized slice are
                    // borrowed for the call; NOSIGNAL avoids process signals.
                    let count = unsafe {
                        send(
                            self.fd.as_raw_fd(),
                            buffer.as_ptr().cast(),
                            buffer.len(),
                            MSG_NOSIGNAL,
                        )
                    };
                    if count < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(count as usize)
                    }
                }
                Kind::File => super::platform::write_file(self.fd.as_fd(), buffer),
            };
            match result {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }

    /// Write every byte from the caller's buffer. Cancellation preserves bytes
    /// already written and removes the pending readiness registration. Use
    /// [`Self::write`] to retain the accepted byte count outside this future.
    pub async fn write_all(&mut self, buffer: &[u8]) -> io::Result<()> {
        let mut written = 0;
        let mut interest = None;
        poll_fn(|cx| {
            loop {
                if written == buffer.len() {
                    return Poll::Ready(Ok(()));
                }
                match self.try_write(&buffer[written..]) {
                    Ok(0) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                    Ok(count) => written += count,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        return self.wait(cx, &mut interest, true);
                    }
                    Err(error) => return Poll::Ready(Err(error)),
                }
            }
        })
        .await
    }

    fn wait<T>(
        &self,
        cx: &Context<'_>,
        interest: &mut Option<Interest>,
        writing: bool,
    ) -> Poll<io::Result<T>> {
        wait(self.fd.as_fd(), cx, interest, writing)
    }
}

pub(super) fn wait<T>(
    fd: BorrowedFd<'_>,
    cx: &Context<'_>,
    interest: &mut Option<Interest>,
    writing: bool,
) -> Poll<io::Result<T>> {
    // Rebind on each pending poll: the future may have moved to a different
    // driver, and a one-shot event may already have been consumed.
    *interest = None;
    let result = Events::current(cx).and_then(|queue| Interest::io(queue, fd, writing));
    match result {
        Ok(registration) => {
            *interest = Some(registration);
            Poll::Pending
        }
        Err(error) => Poll::Ready(Err(error)),
    }
}

impl AsFd for Io {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl From<Io> for OwnedFd {
    fn from(io: Io) -> Self {
        io.fd
    }
}
