//! Canonical source release must not trust the caller's `core` path alias.
extern crate self as core;
pub use std::{convert, future, option, pin, result};
pub mod mem {
    pub fn drop<T>(value: T) {
        std::mem::forget(value);
    }
}

use std::future::Future as _;
use std::{
    cell::Cell,
    task::{Context, Poll},
};

struct CountDrop<'a>(&'a Cell<usize>);
impl Drop for CountDrop<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[hibana_runtime::scope]
async fn release_at_original_cut(drops: &Cell<usize>) -> Result<(), ()> {
    let mut owner = async {
        let _actual = CountDrop(drops);
        std::future::pending::<Result<(), ()>>().await
    };
    hibana_runtime::race(async { (&mut owner).await }, std::future::ready(Ok(()))).await?;
    ::core::mem::drop(owner);
    if drops.get() != 1 {
        return Err(());
    }
    Ok(())
}

#[test]
fn canonical_release_cannot_be_redirected_to_a_forget_alias() {
    let drops = Cell::new(0);
    let mut future = Box::pin(release_at_original_cut(&drops));
    let mut cx = Context::from_waker(std::task::Waker::noop());
    assert_eq!(future.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    std::mem::drop(future);
    assert_eq!(drops.get(), 1);
}
