use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::attr::Ino;

/// Held while one file's write state, uploads or name are being changed. Functions that
/// need the lock held take `&InodeGuard` as proof.
pub struct InodeGuard {
    ino: Ino,
    _held: OwnedMutexGuard<()>,
}

impl InodeGuard {
    /// The inode this guard locks.
    pub fn ino(&self) -> Ino {
        self.ino
    }
}

/// Forget released locks once the table grows past this many entries.
const PRUNE_ABOVE: usize = 4096;

/// One async lock per inode number (plan "Concurrency model" rule 1). Entries are weak, so
/// a lock nobody holds or waits for costs nothing.
#[derive(Default)]
pub struct InodeLocks {
    locks: Mutex<HashMap<Ino, Weak<AsyncMutex<()>>>>,
}

impl InodeLocks {
    pub async fn lock(&self, ino: Ino) -> InodeGuard {
        InodeGuard {
            ino,
            _held: self.slot(ino).lock_owned().await,
        }
    }

    /// Locks several inodes in ascending inode order, so two renames never deadlock.
    pub async fn lock_all(&self, inos: &[Ino]) -> Vec<InodeGuard> {
        let mut ordered = inos.to_vec();
        ordered.sort_unstable();
        ordered.dedup();
        let mut guards = Vec::with_capacity(ordered.len());
        for ino in ordered {
            guards.push(self.lock(ino).await);
        }
        guards
    }

    fn slot(&self, ino: Ino) -> Arc<AsyncMutex<()>> {
        let mut locks = self.locks.lock().unwrap();
        if let Some(lock) = locks.get(&ino).and_then(Weak::upgrade) {
            return lock;
        }
        if locks.len() > PRUNE_ABOVE {
            locks.retain(|_, lock| lock.strong_count() > 0);
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(ino, Arc::downgrade(&lock));
        lock
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn a_second_locker_waits_until_the_first_guard_drops() {
        let locks = Arc::new(InodeLocks::default());
        let first = locks.lock(Ino(7)).await;
        let waiter = tokio::spawn({
            let locks = locks.clone();
            async move { locks.lock(Ino(7)).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        drop(first);
        assert_eq!(waiter.await.unwrap().ino(), Ino(7));
    }

    #[tokio::test]
    async fn lock_all_dedups_and_does_not_deadlock_against_reverse_order() {
        let locks = Arc::new(InodeLocks::default());
        let a = tokio::spawn({
            let locks = locks.clone();
            async move {
                for _ in 0..200 {
                    drop(locks.lock_all(&[Ino(3), Ino(9), Ino(3)]).await);
                }
            }
        });
        let b = tokio::spawn({
            let locks = locks.clone();
            async move {
                for _ in 0..200 {
                    drop(locks.lock_all(&[Ino(9), Ino(3)]).await);
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            a.await.unwrap();
            b.await.unwrap();
        })
        .await
        .expect("no deadlock");
    }
}
