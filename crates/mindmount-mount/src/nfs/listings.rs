//! Spec "Listings": `READDIR` and `READDIRPLUS` page a snapshot of the folder, taken by the
//! core's `opendir` at cookie 0. NFSv3 has no `opendir` or `releasedir`, so the snapshots
//! are kept here, each named by the cookie verifier the client sends back.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mindmount_nfs::nfs::cookieverf3;

use crate::attr::{DirItem, Ino};
use crate::core::MountCore;
use crate::errno::Errno;

/// The folder snapshots of listings in progress.
#[derive(Clone)]
pub(crate) struct Listings {
    state: Arc<Mutex<State>>,
    /// A snapshot no call used for this long is dropped.
    idle: Duration,
}

#[derive(Default)]
struct State {
    /// The last verifier handed out; zero is never one (a client starts with zeros).
    last_verifier: u64,
    snapshots: HashMap<(Ino, u64), Snapshot>,
}

struct Snapshot {
    items: Arc<Vec<DirItem>>,
    used_at: Instant,
}

/// One page of a listing and the verifier of the snapshot it came from.
pub(crate) struct ListingPage {
    pub items: Vec<DirItem>,
    pub end: bool,
    pub verifier: cookieverf3,
}

impl Listings {
    pub fn new(idle: Duration) -> Self {
        Self {
            state: Arc::default(),
            idle,
        }
    }

    /// Up to `max_entries` items after the one whose offset is `cookie`. Cookie 0 takes a new
    /// snapshot. A verifier whose snapshot is gone (sent to the end, unused for the idle
    /// time, or never handed out) takes a fresh one and continues at the cookie's offset, as
    /// a listing of a changing folder does. A call at or past the end drops the snapshot.
    pub async fn page(
        &self,
        core: &MountCore,
        folder: Ino,
        cookie: u64,
        verifier: cookieverf3,
        max_entries: usize,
    ) -> Result<ListingPage, Errno> {
        let asked = u64::from_be_bytes(verifier);
        let kept = if cookie == 0 {
            None
        } else {
            self.kept(folder, asked)
        };
        let (verifier, items) = match kept {
            Some(items) => (asked, items),
            None => self.take_snapshot(core, folder).await?,
        };
        // Offsets rise through a snapshot: the page starts after the cookie's item.
        let start = items.partition_point(|item| item.offset <= cookie);
        let page: Vec<DirItem> = items
            .iter()
            .skip(start)
            .take(max_entries)
            .cloned()
            .collect();
        let end = start + page.len() >= items.len();
        // The page that reaches the end may still be cut by the reply's byte limit, and the
        // client then resumes inside it: only a call at or past the end shows the listing
        // was received. A finished listing's snapshot goes with the idle sweep.
        if start >= items.len() {
            self.lock().snapshots.remove(&(folder, verifier));
        }
        Ok(ListingPage {
            items: page,
            end,
            verifier: verifier.to_be_bytes(),
        })
    }

    /// The snapshot `verifier` names, if it is still kept.
    fn kept(&self, folder: Ino, verifier: u64) -> Option<Arc<Vec<DirItem>>> {
        let mut state = self.lock_without_expired();
        let snapshot = state.snapshots.get_mut(&(folder, verifier))?;
        snapshot.used_at = Instant::now();
        Some(Arc::clone(&snapshot.items))
    }

    async fn take_snapshot(
        &self,
        core: &MountCore,
        folder: Ino,
    ) -> Result<(u64, Arc<Vec<DirItem>>), Errno> {
        let fh = core.opendir(folder).await?;
        let items = core.readdir(fh, 0);
        core.releasedir(fh);
        let items = Arc::new(items?);
        let mut state = self.lock_without_expired();
        state.last_verifier += 1;
        let verifier = state.last_verifier;
        state.snapshots.insert(
            (folder, verifier),
            Snapshot {
                items: Arc::clone(&items),
                used_at: Instant::now(),
            },
        );
        Ok((verifier, items))
    }

    /// Drops every snapshot (the mount stops).
    pub fn clear(&self) {
        self.lock().snapshots.clear();
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The state, with every snapshot left unused for the idle time dropped: a listing the
    /// client abandoned (an `ls` interrupted) costs nothing past it.
    fn lock_without_expired(&self) -> MutexGuard<'_, State> {
        let now = Instant::now();
        let mut state = self.lock();
        state
            .snapshots
            .retain(|_, snapshot| now.duration_since(snapshot.used_at) < self.idle);
        state
    }
}
