//! Linux OS readiness. The queue stores no application protocol state.
//! 64-bit Linux 5.3 or newer supplies pidfd process notifications.
#[cfg(not(target_pointer_width = "64"))]
compile_error!("the Linux host driver requires 64-bit descriptor packing");
use crate::Driver;
use core::{
    ptr,
    task::{Context, RawWaker, RawWakerVTable, Waker},
};
use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
    time::Duration,
};

pub(super) struct Events {
    poll: OwnedFd,
    wake: OwnedFd,
}

fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: this private helper receives only fresh-fd syscall results.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn change(
    queue: &Events,
    operation: libc::c_int,
    fd: &OwnedFd,
    event: &mut libc::epoll_event,
) -> io::Result<()> {
    loop {
        // SAFETY: the live descriptors and event are borrowed for the call.
        // epoll copies scalar data; it retains no Rust reference.
        if unsafe { libc::epoll_ctl(queue.poll.as_raw_fd(), operation, fd.as_raw_fd(), event) } == 0
        {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

impl Events {
    pub(super) fn new() -> io::Result<Self> {
        // SAFETY: valid creation flags; success transfers a fresh descriptor.
        let poll = owned(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })?;
        // SAFETY: the initial counter and eventfd flags are valid.
        let wake = owned(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) })?;
        let queue = Self { poll, wake };
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: 0,
        };
        change(&queue, libc::EPOLL_CTL_ADD, &queue.wake, &mut event)?;
        Ok(queue)
    }

    pub(super) fn current(cx: &Context<'_>) -> io::Result<Self> {
        let waker = cx.waker();
        if !ptr::eq(waker.vtable(), &VTABLE) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let (poll, wake) = descriptors(waker.data());
        // SAFETY: the private vtable guarantees both live owned descriptors;
        // Context keeps its Waker alive while these borrowed handles are used.
        let poll = unsafe { BorrowedFd::borrow_raw(poll) };
        // SAFETY: the same Waker also owns this distinct eventfd descriptor.
        let wake = unsafe { BorrowedFd::borrow_raw(wake) };
        Ok(Self {
            poll: poll.try_clone_to_owned()?,
            wake: wake.try_clone_to_owned()?,
        })
    }
}

pub(super) struct Interest {
    queue: Events,
    fd: OwnedFd,
}

impl Interest {
    fn new(queue: Events, fd: OwnedFd, writing: bool) -> io::Result<Self> {
        let direction = if writing {
            libc::EPOLLOUT
        } else {
            libc::EPOLLIN
        };
        let mut event = libc::epoll_event {
            events: (direction | libc::EPOLLONESHOT) as u32,
            u64: 1,
        };
        change(&queue, libc::EPOLL_CTL_ADD, &fd, &mut event)?;
        Ok(Self { queue, fd })
    }

    pub(super) fn io(queue: Events, fd: BorrowedFd<'_>, writing: bool) -> io::Result<Self> {
        // Distinct duplicate-fd keys allow independent cancellation, even
        // for two waits on the same source or opposite I/O directions.
        Self::new(queue, fd.try_clone_to_owned()?, writing)
    }

    pub(super) fn timer(queue: Events, duration: Duration) -> io::Result<Self> {
        // SAFETY: valid clock and flags; success yields a fresh timer fd.
        let fd = owned(unsafe {
            libc::timerfd_create(
                libc::CLOCK_MONOTONIC,
                libc::TFD_CLOEXEC | libc::TFD_NONBLOCK,
            )
        })?;
        let nanos = duration.as_nanos().min(i64::MAX as u128).max(1) as i64;
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: (nanos / 1_000_000_000) as _,
                tv_nsec: (nanos % 1_000_000_000) as _,
            },
        };
        // SAFETY: valid initialized relative timer specification and live fd.
        if unsafe { libc::timerfd_settime(fd.as_raw_fd(), 0, &spec, ptr::null_mut()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Self::new(queue, fd, false)
    }

    pub(super) fn process(queue: Events, pid: u32) -> io::Result<Self> {
        // SAFETY: pid comes from the owned Child, flags are zero; success
        // transfers a fresh descriptor referring to that actual OS process.
        let fd = owned(
            unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) } as libc::c_int,
        )?;
        Self::new(queue, fd, false)
    }
}

impl Drop for Interest {
    fn drop(&mut self) {
        let mut event = libc::epoll_event { events: 0, u64: 0 };
        if let Err(error) = change(&self.queue, libc::EPOLL_CTL_DEL, &self.fd, &mut event) {
            assert_eq!(
                error.kind(),
                io::ErrorKind::NotFound,
                "cancel host wait: {error}"
            );
        }
        // The duplicate closes after deletion, before its number can be reused.
    }
}

impl Driver for Events {
    fn waker(&self) -> Waker {
        // SAFETY: the driver owns both descriptors; cloning duplicates them
        // before returning a Waker that owns the two new descriptor numbers.
        unsafe {
            Waker::from_raw(clone_waker(data(
                self.poll.as_raw_fd(),
                self.wake.as_raw_fd(),
            )))
        }
    }

    fn wait(&mut self) {
        loop {
            let mut event = libc::epoll_event { events: 0, u64: 0 };
            // SAFETY: the queue is live and one initialized event is writable.
            let count = unsafe { libc::epoll_wait(self.poll.as_raw_fd(), &mut event, 1, -1) };
            if count >= 0 {
                if count == 1 && event.u64 == 0 {
                    drain_wake(self);
                }
                // The executor polls the whole future after every return. A
                // racing wake is included in that poll or remains in eventfd.
                return;
            }
            let error = io::Error::last_os_error();
            assert_eq!(
                error.kind(),
                io::ErrorKind::Interrupted,
                "host wait: {error}"
            );
        }
    }
}

fn drain_wake(queue: &Events) {
    loop {
        let mut count = 0u64;
        // SAFETY: eventfd reads one u64 into the complete writable buffer.
        if unsafe {
            libc::read(
                queue.wake.as_raw_fd(),
                (&mut count as *mut u64).cast(),
                size_of::<u64>(),
            )
        } == size_of::<u64>() as isize
        {
            return;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return,
            _ => panic!("drain host wake: {error}"),
        }
    }
}

// This pointer carries integers only; it is never dereferenced. Both live
// Unix descriptors are nonnegative i32 values and therefore fit in 64 bits.
fn data(poll: RawFd, wake: RawFd) -> *const () {
    ptr::without_provenance(((poll as usize) << 32) | wake as usize)
}
fn descriptors(value: *const ()) -> (RawFd, RawFd) {
    ((value.addr() >> 32) as RawFd, value.addr() as u32 as RawFd)
}

unsafe fn clone_waker(value: *const ()) -> RawWaker {
    let (poll, wake) = descriptors(value);
    // SAFETY: the callback is given two descriptors owned by a live Waker or
    // Driver. Each independently owned duplicate is close-on-exec.
    let poll = unsafe { BorrowedFd::borrow_raw(poll) }
        .try_clone_to_owned()
        .expect("clone host poll descriptor");
    // SAFETY: the same source Waker owns this distinct eventfd descriptor.
    let wake = unsafe { BorrowedFd::borrow_raw(wake) }
        .try_clone_to_owned()
        .expect("clone host wake descriptor");
    RawWaker::new(data(poll.into_raw_fd(), wake.into_raw_fd()), &VTABLE)
}

unsafe fn wake_by_ref(value: *const ()) {
    let (_, wake) = descriptors(value);
    let one = 1u64;
    loop {
        // SAFETY: eventfd copies one initialized u64 and retains no reference.
        if unsafe { libc::write(wake, (&one as *const u64).cast(), size_of::<u64>()) }
            == size_of::<u64>() as isize
        {
            return;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            // A saturated counter already holds a persistent wake.
            io::ErrorKind::WouldBlock => return,
            _ => panic!("host wake: {error}"),
        }
    }
}

unsafe fn drop_waker(value: *const ()) {
    let (poll, wake) = descriptors(value);
    // SAFETY: this callback consumes exactly the Waker's two distinct owned
    // descriptors. Other Wakers and Interests retain their own duplicates.
    unsafe {
        drop(OwnedFd::from_raw_fd(poll));
        drop(OwnedFd::from_raw_fd(wake));
    }
}

unsafe fn wake(value: *const ()) {
    // SAFETY: deliver while the reference lives, then consume that reference.
    unsafe {
        wake_by_ref(value);
        drop_waker(value);
    }
}

static VTABLE: RawWakerVTable = RawWakerVTable::new(clone_waker, wake, wake_by_ref, drop_waker);

// No await occurs between masking and restoring this OS thread's signal mask.
struct SignalMask(libc::sigset_t);

impl Drop for SignalMask {
    fn drop(&mut self) {
        // SAFETY: this complete mask was saved on the same thread. Restoring
        // it changes no process disposition; null oldset requests no output.
        let error = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, ptr::null_mut()) };
        assert_eq!(error, 0, "restore host write signal mask");
    }
}

pub(super) fn write_file(fd: BorrowedFd<'_>, buffer: &[u8]) -> io::Result<usize> {
    // SAFETY: sigset_t accepts zero initialization; sigemptyset initializes
    // the complete signal set before another syscall reads it.
    let mut only_pipe: libc::sigset_t = unsafe { core::mem::zeroed() };
    // SAFETY: the output is complete and SIGPIPE is a valid signal.
    unsafe {
        libc::sigemptyset(&mut only_pipe);
        libc::sigaddset(&mut only_pipe, libc::SIGPIPE);
    }
    // SAFETY: the complete sigset_t output is initialized and writable.
    let mut previous: libc::sigset_t = unsafe { core::mem::zeroed() };
    // SAFETY: both full sets are live; only the calling thread's mask changes.
    let error = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &only_pipe, &mut previous) };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error));
    }
    let _restore = SignalMask(previous);
    // SAFETY: sigset_t accepts zero initialization before sigpending fills it.
    let mut pending: libc::sigset_t = unsafe { core::mem::zeroed() };
    // SAFETY: sigpending writes to a complete writable signal set.
    if unsafe { libc::sigpending(&mut pending) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pending is initialized and SIGPIPE is valid.
    let was_pending = unsafe { libc::sigismember(&pending, libc::SIGPIPE) } == 1;
    // SAFETY: the fd and initialized slice remain borrowed during the syscall.
    let count = unsafe { libc::write(fd.as_raw_fd(), buffer.as_ptr().cast(), buffer.len()) };
    // Capture errno before signal handling can change it.
    let result = if count < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(count as usize)
    };
    if !was_pending
        && result
            .as_ref()
            .is_err_and(|error| error.raw_os_error() == Some(libc::EPIPE))
    {
        let no_wait = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            // SAFETY: SIGPIPE is blocked, the zero timeout is valid, and no
            // siginfo output is requested. This call does not suspend Rust.
            let signal = unsafe { libc::sigtimedwait(&only_pipe, ptr::null_mut(), &no_wait) };
            if signal == libc::SIGPIPE {
                break;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                // SIG_IGN can produce EPIPE without a pending signal.
                io::ErrorKind::WouldBlock => break,
                _ => return Err(error),
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::super::{Io, Timer};
    use super::*;
    use core::{future::Future, pin::Pin, task::Poll};
    use std::{
        io::Write,
        os::{fd::AsFd, unix::net::UnixStream},
    };

    #[test]
    fn packed_descriptor_pair_round_trips_without_an_address_dereference() {
        for poll in [0, 1, i32::MAX] {
            for wake in [0, 1, i32::MAX] {
                assert_eq!(descriptors(data(poll, wake)), (poll, wake));
            }
        }
    }

    fn registered(queue: &Events) -> usize {
        std::fs::read_to_string(std::format!("/proc/self/fdinfo/{}", queue.poll.as_raw_fd()))
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("tfd:"))
            .count()
    }

    #[test]
    fn wake_before_wait_is_retained_and_wakers_outlive_the_driver() {
        let wake = {
            let mut queue = Events::new().unwrap();
            let wake = queue.waker();
            wake.wake_by_ref();
            queue.wait();
            wake
        };
        let retained = wake.clone();
        std::thread::spawn(move || {
            retained.wake();
            wake.wake_by_ref();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn same_source_read_registrations_cancel_independently() {
        let mut queue = Events::new().unwrap();
        let wake = queue.waker();
        let cx = Context::from_waker(&wake);
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let first = Interest::io(Events::current(&cx).unwrap(), reader.as_fd(), false).unwrap();
        let second = Interest::io(Events::current(&cx).unwrap(), reader.as_fd(), false).unwrap();
        assert_ne!(first.fd.as_raw_fd(), second.fd.as_raw_fd());
        assert_eq!(registered(&queue), 3);
        drop(first);
        assert_eq!(registered(&queue), 2);
        writer.write_all(&[9]).unwrap();
        queue.wait();
        drop(second);
        assert_eq!(registered(&queue), 1);
    }

    #[test]
    fn pending_timers_rebind_and_remove_each_registration_when_cancelled() {
        let first = Events::new().unwrap();
        let second = Events::new().unwrap();
        let wake_first = first.waker();
        let wake_second = second.waker();
        let mut timer = Timer::new(Duration::from_secs(3600));
        assert!(
            Pin::new(&mut timer)
                .poll(&mut Context::from_waker(&wake_first))
                .is_pending()
        );
        assert_eq!(registered(&first), 2);
        assert!(
            Pin::new(&mut timer)
                .poll(&mut Context::from_waker(&wake_second))
                .is_pending()
        );
        assert_eq!(registered(&first), 1);
        assert_eq!(registered(&second), 2);
        drop(timer);
        assert_eq!(registered(&second), 1);
    }

    #[test]
    fn pending_descriptor_read_can_move_between_host_drivers() {
        let first = Events::new().unwrap();
        let mut second = Events::new().unwrap();
        let wake_first = first.waker();
        let wake_second = second.waker();
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let mut reader = Io::new(reader.into()).unwrap();
        let mut bytes = [0; 1];
        let mut read = core::pin::pin!(reader.read(&mut bytes));
        assert!(
            read.as_mut()
                .poll(&mut Context::from_waker(&wake_first))
                .is_pending()
        );
        assert!(
            read.as_mut()
                .poll(&mut Context::from_waker(&wake_second))
                .is_pending()
        );
        assert_eq!(registered(&first), 1);
        assert_eq!(registered(&second), 2);
        writer.write_all(&[9]).unwrap();
        second.wait();
        assert_eq!(
            read.as_mut()
                .poll(&mut Context::from_waker(&wake_second))
                .map(|r| r.unwrap()),
            Poll::Ready(1)
        );
        assert_eq!(registered(&second), 1);
    }

    #[test]
    fn pending_host_operations_reject_an_unrelated_driver() {
        let mut timer = Timer::new(Duration::from_secs(1));
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(
            Pin::new(&mut timer)
                .poll(&mut cx)
                .map(|r| r.unwrap_err().kind()),
            Poll::Ready(io::ErrorKind::InvalidInput)
        );
        let (reader, _writer) = UnixStream::pair().unwrap();
        let mut reader = Io::new(reader.into()).unwrap();
        let mut bytes = [0; 1];
        let mut read = core::pin::pin!(reader.read(&mut bytes));
        assert_eq!(
            read.as_mut().poll(&mut cx).map(|r| r.unwrap_err().kind()),
            Poll::Ready(io::ErrorKind::InvalidInput)
        );
    }
}
