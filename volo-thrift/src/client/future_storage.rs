//! Keep the erased inner service's future allocation with its recycled request context.
use std::{
    future::Future,
    mem::{self, MaybeUninit},
    pin::Pin,
    task::{Context, Poll},
};

use motore::service::Service;

use crate::context::ClientContext;

#[derive(Default)]
pub(crate) struct FutureStorage(Box<[MaybeUninit<u128>]>);

impl std::fmt::Debug for FutureStorage {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("FutureStorage")
            .field("capacity_bytes", &std::mem::size_of_val(&*self.0))
            .finish()
    }
}

enum StoredFuture<'a, F> {
    Borrowed(Pin<&'a mut F>),
    Owned(Pin<Box<F>>),
}

impl<F: Future> Future for StoredFuture<'_, F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.get_mut() {
            Self::Borrowed(f) => f.as_mut().poll(cx),
            Self::Owned(f) => f.as_mut().poll(cx),
        }
    }
}

impl<F> Drop for StoredFuture<'_, F> {
    fn drop(&mut self) {
        if let Self::Borrowed(f) = self {
            // SAFETY: the allocation is pinned for the entire exclusive borrow. Its
            // backing store has no typed destructor; this guard owns the initialized F.
            unsafe { std::ptr::drop_in_place(f.as_mut().get_unchecked_mut()) };
        }
    }
}

impl FutureStorage {
    /// Writes `F` into the recycled allocation and pins it there.
    ///
    /// # Safety
    ///
    /// The returned guard borrows this storage. The caller must drop the guard
    /// before reusing or dropping the storage; `mem::forget`ting the guard
    /// while the storage is reused would deallocate a live pinned value.
    unsafe fn store<F: Future>(&mut self, make: impl FnOnce() -> F) -> StoredFuture<'_, F> {
        // Bound how much a user-provided service or layer can leave in a cached context.
        const MAX_CACHED_BYTES: usize = 8 * 1024;
        if size_of::<F>() > MAX_CACHED_BYTES || align_of::<F>() > align_of::<u128>() {
            return StoredFuture::Owned(Box::pin(make()));
        }

        let words = size_of::<F>().div_ceil(size_of::<u128>());
        if self.0.len() < words {
            self.0 = Box::<[u128]>::new_uninit_slice(words);
        }
        let dst = self.0.as_mut_ptr().cast::<F>();
        // SAFETY: the slice allocation, including the empty slice's dangling pointer for
        // a ZST, satisfies F's size and alignment. No live F exists before this write.
        // A panic in make() leaves the storage uninitialized. The guard exclusively
        // borrows this allocation until F is dropped in place, including cancellation.
        unsafe {
            dst.write(make());
            StoredFuture::Borrowed(Pin::new_unchecked(&mut *dst))
        }
    }
}

#[derive(Clone)]
pub(super) struct ReuseCall<S>(pub(super) S);

impl<Req, S> Service<ClientContext, Req> for ReuseCall<S>
where
    Req: Send + 'static,
    S: Service<ClientContext, Req> + Sync,
{
    type Response = S::Response;
    type Error = S::Error;

    async fn call(&self, cx: &mut ClientContext, req: Req) -> Result<S::Response, S::Error> {
        let mut storage = mem::take(&mut cx.1);
        // SAFETY: the guard is awaited to completion before the storage is put
        // back, and a cancellation drops the guard in place.
        let result = unsafe { storage.store(|| self.0.call(cx, req)) }.await;
        cx.1 = storage;
        result
    }
}

#[cfg(test)]
mod tests {
    use std::{
        marker::PhantomPinned,
        panic::{AssertUnwindSafe, catch_unwind},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::SeqCst},
        },
        task::Waker,
    };

    use super::*;

    struct PinnedProbe {
        first_address: AtomicUsize,
        drops: Arc<AtomicUsize>,
        _pin: PhantomPinned,
    }
    impl Future for PinnedProbe {
        type Output = ();
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            let addr = (&*self) as *const Self as usize;
            let first = self.first_address.swap(addr, SeqCst);
            if first == 0 {
                return Poll::Pending;
            }
            assert_eq!(first, addr);
            Poll::Ready(())
        }
    }
    impl Drop for PinnedProbe {
        fn drop(&mut self) {
            let first = self.first_address.load(SeqCst);
            assert!(first == 0 || first == (self as *mut Self as usize));
            self.drops.fetch_add(1, SeqCst);
        }
    }
    #[test]
    fn pin_migration_cancellation_and_reuse() {
        let mut storage = FutureStorage::default();
        let drops = Arc::new(AtomicUsize::new(0));
        let probe = || PinnedProbe {
            first_address: AtomicUsize::new(0),
            drops: drops.clone(),
            _pin: PhantomPinned,
        };
        for complete in [false, true, true, false] {
            let mut fut = unsafe { storage.store(probe) };
            assert!(
                Pin::new(&mut fut)
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            std::thread::scope(|s| {
                s.spawn(move || {
                    if complete {
                        assert!(
                            Pin::new(&mut fut)
                                .poll(&mut Context::from_waker(Waker::noop()))
                                .is_ready()
                        );
                    }
                    drop(fut);
                })
                .join()
                .unwrap();
            });
        }
        assert_eq!(drops.load(SeqCst), 4);
        let ptr = storage.0.as_ptr();
        drop(unsafe { storage.store(probe) });
        assert_eq!(ptr, storage.0.as_ptr());
        assert_eq!(drops.load(SeqCst), 5);
    }
    #[test]
    fn panic_and_owned_fallback_and_zst() {
        let mut store = FutureStorage::default();
        let r = catch_unwind(AssertUnwindSafe(|| {
            drop(unsafe { store.store(|| -> std::future::Pending<()> { panic!("construct") }) });
        }));
        assert!(r.is_err());
        let no_bytes = unsafe { store.store(std::future::pending::<()>) };
        assert!(matches!(no_bytes, StoredFuture::Borrowed(_)));
        drop(no_bytes);
        struct Panics;
        impl Drop for Panics {
            fn drop(&mut self) {
                panic!("in drop");
            }
        }
        let token = Panics;
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                drop(unsafe {
                    store.store(|| async move {
                        drop(token);
                    })
                });
            }))
            .is_err()
        );
        #[repr(align(64))]
        struct Aligned(u8);
        let a = Aligned(0);
        let aligned = unsafe {
            store.store(|| async move {
                assert_eq!(std::hint::black_box(&a).0, 0);
            })
        };
        assert!(matches!(aligned, StoredFuture::Owned(_)));
        drop(aligned);
        let large = [1u8; 9000];
        let big = unsafe {
            store.store(|| async move {
                std::hint::black_box(large);
            })
        };
        assert!(matches!(big, StoredFuture::Owned(_)));
        drop(big);
    }
}
