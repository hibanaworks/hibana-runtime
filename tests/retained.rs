//! Stable named-future storage across cancellation of borrowed awaiters.
use core::{
    cell::Cell,
    convert::Infallible,
    future::Future,
    marker::PhantomPinned,
    pin::Pin,
    task::{Context, Poll, Waker},
};

struct Located<'a> {
    polls: &'a Cell<usize>,
    drops: &'a Cell<usize>,
    address: Cell<usize>,
    ready_at: usize,
    _pin: PhantomPinned,
}

impl Future for Located<'_> {
    type Output = Result<usize, Infallible>;

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        let address = self.as_ref().get_ref() as *const Self as usize;
        match self.address.get() {
            0 => self.address.set(address),
            previous => assert_eq!(address, previous, "a polled future moved"),
        }
        let polls = self.polls.get() + 1;
        self.polls.set(polls);
        if polls == self.ready_at {
            Poll::Ready(Ok(polls))
        } else {
            Poll::Pending
        }
    }
}

impl Drop for Located<'_> {
    fn drop(&mut self) {
        if self.address.get() != 0 {
            assert_eq!(self.address.get(), self as *const Self as usize);
        }
        self.drops.set(self.drops.get() + 1);
    }
}

fn located<'a>(polls: &'a Cell<usize>, drops: &'a Cell<usize>, ready_at: usize) -> Located<'a> {
    Located {
        polls,
        drops,
        address: Cell::new(0),
        ready_at,
        _pin: PhantomPinned,
    }
}

fn cancelled_borrow_observation(first: Option<usize>, polls: &Cell<usize>, drops: &Cell<usize>) {
    assert_eq!(first, None);
    assert_eq!(polls.get(), 1);
    assert_eq!(drops.get(), 0);
}

#[hibana_runtime::scope]
async fn borrow_cancel_and_resume(
    polls: &Cell<usize>,
    drops: &Cell<usize>,
) -> Result<usize, Infallible> {
    assert_eq!(polls.get(), 0);
    let mut work = async { located(polls, drops, 3).await };
    let first = hibana_runtime::race(async { (&mut work).await.map(Some) }, async {
        hibana_runtime::yield_now().await;
        Ok(None)
    })
    .await?;
    cancelled_borrow_observation(first, polls, drops);
    let value = (&mut work).await?;
    ::core::mem::drop(work);
    Ok(value)
}

#[test]
fn borrowed_race_cancellation_does_not_drop_the_owner() {
    let polls = Cell::new(0);
    let drops = Cell::new(0);
    let mut future = core::pin::pin!(borrow_cancel_and_resume(&polls, &drops));
    let mut context = Context::from_waker(Waker::noop());
    assert!(future.as_mut().poll(&mut context).is_pending());
    assert!(future.as_mut().poll(&mut context).is_pending());
    assert_eq!(future.as_mut().poll(&mut context), Poll::Ready(Ok(3)));
    assert_eq!(polls.get(), 3);
    assert_eq!(drops.get(), 1);
}

#[hibana_runtime::scope]
async fn pending_owner(polls: &Cell<usize>, drops: &Cell<usize>) -> Result<usize, Infallible> {
    let mut work = async { located(polls, drops, usize::MAX).await };
    (&mut work).await
}

#[test]
fn cancelling_outer_scope_drops_a_polled_owner_in_place_once() {
    let polls = Cell::new(0);
    let drops = Cell::new(0);
    {
        let mut future = core::pin::pin!(pending_owner(&polls, &drops));
        let mut context = Context::from_waker(Waker::noop());
        assert!(future.as_mut().poll(&mut context).is_pending());
        assert_eq!(drops.get(), 0);
    }
    assert_eq!(polls.get(), 1);
    assert_eq!(drops.get(), 1);
}

#[test]
fn named_storage_is_lazy_before_the_outer_future_is_polled() {
    let polls = Cell::new(0);
    let drops = Cell::new(0);
    drop(pending_owner(&polls, &drops));
    assert_eq!(polls.get(), 0);
    assert_eq!(drops.get(), 0);
}

#[hibana_runtime::scope]
async fn one_buffer() -> Result<u8, Infallible> {
    let mut work = async {
        let bytes = [7u8; 4096];
        core::hint::black_box(&bytes);
        hibana_runtime::yield_now().await;
        Ok(core::hint::black_box(&bytes)[4095])
    };
    (&mut work).await
}

#[test]
fn one_named_future_uses_one_buffer_slot() {
    let future = one_buffer();
    let bytes = core::mem::size_of_val(&future);
    assert!(bytes >= 4096);
    assert!(
        bytes <= 4096 + 256,
        "named future duplicated storage: {bytes}"
    );
}

#[test]
fn retained_raw_future_keeps_ready_state_until_its_owner_drops() {
    let polls = Cell::new(0);
    let drops = Cell::new(0);
    let slot = core::pin::pin!(hibana_runtime::__private::stored(located(
        &polls, &drops, 1
    )));
    // SAFETY: owner is dropped below before its pinned backing is reclaimed.
    #[allow(unsafe_code)]
    let mut owner = unsafe { hibana_runtime::__private::retained(slot) };
    let mut context = Context::from_waker(Waker::noop());
    assert_eq!(Pin::new(&mut owner).poll(&mut context), Poll::Ready(Ok(1)));
    assert_eq!(drops.get(), 0);
    assert!(Pin::new(&mut owner).poll(&mut context).is_pending());
    assert_eq!(polls.get(), 1);
    drop(owner);
    assert_eq!(drops.get(), 1);
}

#[hibana_runtime::scope]
async fn reuse_borrow_after_owner_drop(value: &mut u32) -> Result<u32, Infallible> {
    let mut work = async {
        *value += 1;
        hibana_runtime::yield_now().await;
        Ok::<(), Infallible>(())
    };
    (&mut work).await?;
    ::core::mem::drop(work);
    *value += 1;
    Ok(*value)
}

#[test]
fn original_captured_borrow_can_be_reused_after_explicit_owner_drop() {
    let mut value = 0;
    let mut future = core::pin::pin!(reuse_borrow_after_owner_drop(&mut value));
    let mut context = Context::from_waker(Waker::noop());
    assert!(future.as_mut().poll(&mut context).is_pending());
    assert_eq!(future.as_mut().poll(&mut context), Poll::Ready(Ok(2)));
}

#[hibana_runtime::scope]
async fn stored_scope_with_children(observed: &Cell<u32>) -> Result<(), Infallible> {
    let mut work = async {
        async {
            hibana_runtime::yield_now().await;
            observed.set(observed.get() + 1);
        };
        async {
            hibana_runtime::yield_now().await;
            observed.set(observed.get() + 10);
        };
        Ok::<(), Infallible>(())
    };
    (&mut work).await
}

#[test]
fn stored_scope_still_executes_all_nested_async_children() {
    let observed = Cell::new(0);
    let mut future = core::pin::pin!(stored_scope_with_children(&observed));
    let mut context = Context::from_waker(Waker::noop());
    assert!(future.as_mut().poll(&mut context).is_pending());
    assert_eq!(future.as_mut().poll(&mut context), Poll::Ready(Ok(())));
    assert_eq!(observed.get(), 11);
}

#[test]
fn second_owner_after_destruction_cannot_resurrect_uninitialized_memory() {
    let polls = Cell::new(0);
    let drops = Cell::new(0);
    let mut slot = core::pin::pin!(hibana_runtime::__private::stored(located(
        &polls, &drops, 1
    )));
    // SAFETY: each owner drops before this fixed backing; no owner escapes.
    #[allow(unsafe_code)]
    let mut first = unsafe { hibana_runtime::__private::retained(slot.as_mut()) };
    let mut context = Context::from_waker(Waker::noop());
    assert_eq!(Pin::new(&mut first).poll(&mut context), Poll::Ready(Ok(1)));
    drop(first);
    // SAFETY: the same backing still exists, and the second owner drops below.
    #[allow(unsafe_code)]
    let mut second = unsafe { hibana_runtime::__private::retained(slot.as_mut()) };
    assert!(Pin::new(&mut second).poll(&mut context).is_pending());
    drop(second);
    assert_eq!(polls.get(), 1);
    assert_eq!(drops.get(), 1);
}

struct Panics<'a> {
    drops: &'a Cell<usize>,
    during_poll: bool,
}

impl Future for Panics<'_> {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        assert!(!self.during_poll, "intended raw-poll unwind");
        Poll::Ready(())
    }
}

impl Drop for Panics<'_> {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
        assert!(self.during_poll, "intended raw-drop unwind");
    }
}

#[test]
fn poll_and_drop_unwind_each_destroy_the_initialized_frame_once() {
    for during_poll in [true, false] {
        let drops = Cell::new(0);
        let mut slot = core::pin::pin!(hibana_runtime::__private::stored(Panics {
            drops: &drops,
            during_poll
        }));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: the owner remains in this closure and drops during its
            // normal or unwinding exit, while the outer backing remains fixed.
            #[allow(unsafe_code)]
            let mut owner = unsafe { hibana_runtime::__private::retained(slot.as_mut()) };
            let mut context = Context::from_waker(Waker::noop());
            let _ = Pin::new(&mut owner).poll(&mut context);
        }));
        assert!(result.is_err());
        assert_eq!(drops.get(), 1);
        // SAFETY: a fresh owner of the same fixed backing also drops here.
        #[allow(unsafe_code)]
        let mut after = unsafe { hibana_runtime::__private::retained(slot.as_mut()) };
        let mut context = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut after).poll(&mut context).is_pending());
        drop(after);
        assert_eq!(drops.get(), 1);
    }
}
