use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mindmount_proto::path::FsPath;
use tokio::sync::Notify;

/// Spec "Lock order": renames in flight and the saves and creates running below them. A
/// rename's lock set names only the files written below it when it starts, so a save or
/// create below a path being renamed waits here for the rename, then uses the new path.
#[derive(Default)]
pub(crate) struct RenameGate {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    entries: Mutex<Entries>,
    /// Woken whenever a root or a pass leaves.
    left: Notify,
}

#[derive(Default)]
struct Entries {
    next_id: u64,
    /// The sources of renames in flight.
    roots: HashMap<u64, FsPath>,
    /// The paths of saves and creates in flight.
    passes: HashMap<u64, FsPath>,
}

impl Entries {
    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn root_at_or_above(&self, path: &FsPath) -> bool {
        self.roots
            .values()
            .any(|root| path.is_same_or_descendant_of(root))
    }

    fn pass_at_or_below(&self, root: &FsPath) -> bool {
        self.passes
            .values()
            .any(|pass| pass.is_same_or_descendant_of(root))
    }
}

impl RenameGate {
    /// Registers `from` as a rename root, then waits for the saves and creates already
    /// running at or below it. The root is registered before the first wait, so a save or
    /// create that starts meanwhile waits for the rename; dropping the future while it waits
    /// drops the root with it.
    pub(crate) async fn begin_rename(&self, from: &FsPath) -> RenameRoot {
        let id = {
            let mut entries = self.shared.entries.lock().unwrap();
            let id = entries.new_id();
            entries.roots.insert(id, from.clone());
            id
        };
        let root = RenameRoot {
            id,
            shared: self.shared.clone(),
        };
        self.shared
            .wait_until(|entries| (!entries.pass_at_or_below(from)).then_some(()))
            .await;
        root
    }

    /// Waits while a rename root is at or above `path`, then lets a save or create of `path`
    /// run: renames that start meanwhile wait for its pass.
    pub(crate) async fn pass(&self, path: &FsPath) -> PathPass {
        let id = self
            .shared
            .wait_until(|entries| {
                if entries.root_at_or_above(path) {
                    return None;
                }
                let id = entries.new_id();
                entries.passes.insert(id, path.clone());
                Some(id)
            })
            .await;
        PathPass {
            id,
            shared: self.shared.clone(),
        }
    }
}

impl Shared {
    /// Runs `ready` under the entries' lock until it gives a value, waiting for a root or a
    /// pass to leave between tries.
    async fn wait_until<T>(&self, mut ready: impl FnMut(&mut Entries) -> Option<T>) -> T {
        loop {
            let left = self.left.notified();
            tokio::pin!(left);
            // Registered before the check, so a leave between the check and the wait wakes it.
            left.as_mut().enable();
            if let Some(value) = ready(&mut self.entries.lock().unwrap()) {
                return value;
            }
            left.await;
        }
    }

    fn leave(&self, remove: impl FnOnce(&mut Entries)) {
        remove(&mut self.entries.lock().unwrap());
        self.left.notify_waiters();
    }
}

/// A rename in flight from its source path; dropped when the rename is done.
#[must_use = "the rename root leaves when dropped"]
pub(crate) struct RenameRoot {
    id: u64,
    shared: Arc<Shared>,
}

impl Drop for RenameRoot {
    fn drop(&mut self) {
        self.shared.leave(|entries| {
            entries.roots.remove(&self.id);
        });
    }
}

/// A save or create in flight at a path; dropped when it is done.
#[must_use = "the pass leaves when dropped"]
pub(crate) struct PathPass {
    id: u64,
    shared: Arc<Shared>,
}

impl Drop for PathPass {
    fn drop(&mut self) {
        self.shared.leave(|entries| {
            entries.passes.remove(&self.id);
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mindmount_testkit::p;
    use tokio::time::timeout;

    use super::*;

    /// Long enough for a waiter that should not finish to have had its chance.
    const STILL_WAITING: Duration = Duration::from_millis(50);
    /// Bound on a wait that should end at once (a hang fails the test instead).
    const AT_ONCE: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn a_pass_below_a_root_waits_for_it() {
        let gate = Arc::new(RenameGate::default());
        let root = timeout(AT_ONCE, gate.begin_rename(&p("/d"))).await.unwrap();
        let pass = tokio::spawn({
            let gate = gate.clone();
            async move { drop(gate.pass(&p("/d/x")).await) }
        });
        tokio::time::sleep(STILL_WAITING).await;
        assert!(!pass.is_finished(), "the pass waits for the rename root");
        drop(root);
        timeout(AT_ONCE, pass).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_root_waits_for_passes_below_it() {
        let gate = Arc::new(RenameGate::default());
        let pass = timeout(AT_ONCE, gate.pass(&p("/d/x"))).await.unwrap();
        let rename = tokio::spawn({
            let gate = gate.clone();
            async move { drop(gate.begin_rename(&p("/d")).await) }
        });
        tokio::time::sleep(STILL_WAITING).await;
        assert!(
            !rename.is_finished(),
            "the rename waits for the pass below it"
        );
        drop(pass);
        timeout(AT_ONCE, rename).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn passes_elsewhere_do_not_wait() {
        let gate = RenameGate::default();
        let _root = timeout(AT_ONCE, gate.begin_rename(&p("/d"))).await.unwrap();
        for elsewhere in ["/e/x", "/dx", "/"] {
            let pass = timeout(AT_ONCE, gate.pass(&p(elsewhere))).await;
            assert!(pass.is_ok(), "a pass on {elsewhere} does not wait for /d");
        }
        let _pass = timeout(AT_ONCE, gate.pass(&p("/e/y"))).await.unwrap();
        let other_root = timeout(AT_ONCE, gate.begin_rename(&p("/f"))).await;
        assert!(other_root.is_ok(), "a rename of /f does not wait for /e/y");
    }

    #[tokio::test]
    async fn a_cancelled_rename_leaves_no_root() {
        let gate = RenameGate::default();
        let pass = timeout(AT_ONCE, gate.pass(&p("/d/x"))).await.unwrap();
        let cancelled = timeout(STILL_WAITING, gate.begin_rename(&p("/d"))).await;
        assert!(cancelled.is_err(), "the rename waits for the pass below it");
        drop(pass);
        let after = timeout(AT_ONCE, gate.pass(&p("/d/y"))).await;
        assert!(after.is_ok(), "the cancelled rename's root is gone");
    }
}
