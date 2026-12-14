use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Take a std lock without failing on poisoning: every lock in litebin guards a value that is
/// replaced whole or cloned, so a panic in one caller leaves nothing half-done.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn read<T>(rwlock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    rwlock.read().unwrap_or_else(PoisonError::into_inner)
}

pub fn write<T>(rwlock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    rwlock.write().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn poisoned_locks_still_hand_out_their_guard() {
        let mutex = Arc::new(Mutex::new(1));
        let rwlock = Arc::new(RwLock::new(1));
        let (poison_mutex, poison_rwlock) = (Arc::clone(&mutex), Arc::clone(&rwlock));
        let _ = std::thread::spawn(move || {
            let _mutex_guard = poison_mutex.lock().unwrap();
            let _rwlock_guard = poison_rwlock.write().unwrap();
            panic!("poison both locks");
        })
        .join();

        assert!(mutex.try_lock().is_err(), "the mutex should be poisoned");
        assert!(rwlock.try_write().is_err(), "the rwlock should be poisoned");
        assert_eq!(*lock(&mutex), 1);
        assert_eq!(*read(&rwlock), 1);
        *write(&rwlock) = 2;
        assert_eq!(*read(&rwlock), 2);
    }
}
