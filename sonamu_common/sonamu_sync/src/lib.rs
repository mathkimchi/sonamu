use std::sync::{Arc, Mutex, PoisonError, RwLock};

/// A shared value that is only ever read or replaced whole, so the lock is never held by a caller (no deadlocks),
/// and a thread that panicked can't have left it half written (a poisoned lock is still used)
#[derive(Clone)]
pub struct EncapsulatedLock<T: Clone> {
    inner: Arc<RwLock<T>>,
}
impl<T: Clone> EncapsulatedLock<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner: Arc::new(RwLock::new(inner)),
        }
    }

    /// Returns a clone of the held object.
    #[must_use]
    pub fn get(&self) -> T {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set(&self, object: T) {
        let old = std::mem::replace(
            &mut *self.inner.write().unwrap_or_else(PoisonError::into_inner),
            object,
        );
        // after unlocking: dropping a big value (eg a surface) doesn't keep readers waiting
        drop(old);
    }

    /// Sets it unless it is equal already; whether it was set
    pub fn set_if_changed(&self, object: T) -> bool
    where
        T: PartialEq,
    {
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if *inner == object {
            return false;
        }
        let old = std::mem::replace(&mut *inner, object);
        drop(inner);
        drop(old);
        true
    }
}

/// Like [`EncapsulatedLock`] but tracks whether there has been an update that hasn't been pulled.
#[derive(Clone)]
pub struct TrackedEncapsulatedLock<T: Clone> {
    /// The value, and whether it was set since it was last read
    inner: Arc<Mutex<(T, bool)>>,
}
impl<T: Clone> TrackedEncapsulatedLock<T> {
    /// Starts dirty, so the first value is pulled
    pub fn new(inner: T) -> Self {
        Self {
            inner: Arc::new(Mutex::new((inner, true))),
        }
    }

    /// A clone of the value and whether it was dirty; it's clean afterwards
    pub fn get(&self) -> (T, bool) {
        let mut lock = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        (lock.0.clone(), std::mem::take(&mut lock.1))
    }

    /// A clone of the value if it's dirty; it's clean afterwards
    pub fn get_if_dirty(&self) -> Option<T> {
        let mut lock = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut lock.1).then(|| lock.0.clone())
    }

    pub fn set(&self, object: T) {
        let old = std::mem::replace(
            &mut *self.inner.lock().unwrap_or_else(PoisonError::into_inner),
            (object, true),
        );
        // after unlocking, like `EncapsulatedLock::set`
        drop(old);
    }
}
