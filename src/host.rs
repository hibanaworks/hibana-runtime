//! The host event queue owns wake delivery; localsides keep their inline storage.

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("the host driver supports macOS and Linux; use main(driver) on other platforms");

use core::{
    future::Future,
    marker::PhantomData,
    pin::Pin,
    task::{Context, Poll},
};
use std::{
    io,
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
#[path = "host/macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "host/linux.rs"]
mod platform;
use platform::{Events, Interest};

mod descriptor;
pub use descriptor::{Io, Notification, notification};
mod connect;
mod datagram;
pub use datagram::Datagram;
mod process;
pub use process::Process;

struct Timer {
    started: Instant,
    duration: Duration,
    interest: Option<Interest>,
}

impl Timer {
    fn new(duration: Duration) -> Self {
        Self {
            started: Instant::now(),
            duration,
            interest: None,
        }
    }
}

impl Future for Timer {
    type Output = io::Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let timer = self.get_mut();
        let elapsed = timer.started.elapsed();
        timer.interest = None;
        if elapsed >= timer.duration {
            return Poll::Ready(Ok(()));
        }
        let result =
            Events::current(cx).and_then(|queue| Interest::timer(queue, timer.duration - elapsed));
        match result {
            Ok(interest) => {
                timer.interest = Some(interest);
                Poll::Pending
            }
            Err(error) => Poll::Ready(Err(error)),
        }
    }
}

/// Wait for a duration measured from this call, using the entry point's event queue.
/// Dropping the future removes its timer. Use with `#[hibana_runtime::main]`.
pub fn sleep(duration: Duration) -> impl Future<Output = io::Result<()>> {
    Timer::new(duration)
}

struct Deadline<T, E> {
    timer: Timer,
    output: PhantomData<fn() -> (T, E)>,
}

impl<T, E: From<io::Error>> Future for Deadline<T, E> {
    type Output = Result<T, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Timer owns no pinned Rust address. T and E are result types only.
        Pin::new(&mut self.get_mut().timer)
            .poll(cx)
            .map(|result| match result {
                Ok(()) => Err(io::Error::from(io::ErrorKind::TimedOut).into()),
                Err(error) => Err(error.into()),
            })
    }
}

/// Return a timeout error after a duration. Race this with an operation:
/// `hibana_runtime::race(operation, deadline(duration)).await`.
/// The successful result and error types are inferred from the operation.
pub fn deadline<T, E: From<io::Error>>(duration: Duration) -> impl Future<Output = Result<T, E>> {
    Deadline {
        timer: Timer::new(duration),
        output: PhantomData,
    }
}

pub(crate) fn block_on<F: core::future::Future>(future: F) -> F::Output {
    crate::__private::block_on(future, Events::new().expect("open host event queue"))
}
