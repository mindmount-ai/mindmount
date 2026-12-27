//! The change feed in the core (spec "5. The mount"): starting the feed task, and what one
//! line does to the mount's caches (decision 5 and the line-kind table of "2. The wire").

use std::ffi::OsString;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use mindmount_proto::feed::Line;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

use super::MountCore;
use super::listings::ListingChange;
use crate::attr::Ino;
use crate::feed::line_rule::{self, Held, LineAction};
use crate::feed::task::{self, FeedTask, OpenFeed};

/// A kernel cache the feed task drops once it holds no mount lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KernelCall {
    Entry { parent: Ino, name: OsString },
    Inode(Ino),
}

impl MountCore {
    /// Starts the change feed over the mount's own client (spec "Feed task"). The runner calls
    /// it once the kernel session exists.
    pub fn start_feed(&self) -> FeedTask {
        let client = self.inner.remote.client().clone();
        let open: OpenFeed = Arc::new(move || {
            let client = client.clone();
            Box::pin(async move { client.open_feed().await })
        });
        self.start_feed_with(open)
    }

    /// Starts the change feed over connections that `open` makes.
    pub fn start_feed_with(&self, open: OpenFeed) -> FeedTask {
        task::spawn(
            Arc::downgrade(&self.inner),
            Arc::clone(&self.inner.feed),
            Arc::clone(&self.inner.notifier),
            open,
        )
    }

    /// Applies one line that arrived at `now`, and returns the kernel caches to drop. A line
    /// for a folder the mount no longer subscribes is ignored (its unsubscribe may have raced
    /// the server's check). Every request in flight the line covers is marked raced first, so
    /// an answer stored after the line was applied never outlives the freshness window.
    pub(crate) fn apply_feed_line(&self, line: &Line, now: Instant) -> Vec<KernelCall> {
        let feed = &self.inner.feed;
        let Some(folder) = line_folder(line) else {
            return Vec::new();
        };
        if !feed.is_subscribed(&folder) {
            return Vec::new();
        }
        feed.in_flight().line_arrived(line);
        match line {
            Line::Entry { path, meta } => self.apply_name_line(path, Some(meta), now),
            Line::Gone { path } => self.apply_name_line(path, None, now),
            Line::Relist { folder } => {
                self.inner.meta.lock().note_names_changed(folder.clone());
                feed.state().on_relist(folder, now);
                self.inner.recent_listings.relist(folder);
                self.inner.prefetcher.drop_folder(folder, false);
                Vec::new()
            }
            Line::Ended { folder, reason } => {
                feed.state().on_ended(folder, *reason);
                self.drop_cached_at_and_below(folder);
                Vec::new()
            }
        }
    }

    /// An `entry` (`meta`) or `gone` line for `path`, through the line rule.
    fn apply_name_line(
        &self,
        path: &FsPath,
        meta: Option<&EntryMeta>,
        now: Instant,
    ) -> Vec<KernelCall> {
        let line = match meta {
            Some(meta) => Line::Entry {
                path: path.clone(),
                meta: meta.clone(),
            },
            None => Line::Gone { path: path.clone() },
        };
        // Subtree reads first: a record stored from one checks, under the record lock, that
        // its folder was not dropped (`entries_from_snapshot`).
        let parent = path.parent();
        if let Some(parent) = &parent {
            self.inner.prefetcher.drop_folder(parent, false);
        }
        if meta.is_none() {
            self.inner.prefetcher.drop_folder(path, true);
        }
        let listed_without = self.inner.recent_listings.lists_without(path, now);
        let action = {
            let mut cache = self.inner.meta.lock();
            let held = cache.held_for_line(path, now).map(|held| match held {
                Held::Nothing if listed_without => Held::ListedWithout,
                held => held,
            });
            let action = held.map_or(LineAction::Drop, |held| line_rule::decide(&held, &line));
            match (action, meta) {
                (LineAction::Ignore, _) => {}
                (LineAction::Apply, Some(meta)) => cache.put_line(path.clone(), meta.clone(), now),
                (LineAction::Apply, None) => cache.absent_line(path, now),
                (LineAction::Drop, _) => {
                    // The change is not known here, so the folder's names may have changed.
                    if let Some(parent) = &parent {
                        cache.note_names_changed(parent.clone());
                    }
                    cache.invalidate(path);
                    if meta.is_none() {
                        cache.drop_below(path);
                    }
                }
            }
            action
        };
        if action == LineAction::Ignore {
            return Vec::new();
        }
        // Spec "Local-only names": a server entry wins over a local-only one of its name, and
        // a folder gone from the server takes the local-only entries below it.
        match meta {
            Some(_) => self.server_entry_wins(path),
            None => self.drop_local_only_below(path),
        }
        let listings = &self.inner.recent_listings;
        match (action, meta) {
            (LineAction::Apply, Some(_)) => {
                listings.line_added(path);
                self.listings_changed(ListingChange::Added(path.clone()));
            }
            (LineAction::Apply, None) => {
                listings.line_removed(path);
                listings.forget_at_and_below(path);
            }
            _ => {
                listings.line_unknown(path);
                if meta.is_none() {
                    listings.forget_at_and_below(path);
                }
            }
        }
        self.kernel_calls_for(path, meta)
    }

    /// `ended`: everything cached at and below `folder` goes, the folder's own entry too (a
    /// link or an access change there may change it).
    fn drop_cached_at_and_below(&self, folder: &FsPath) {
        self.inner.meta.lock().drop_at_and_below(folder);
        self.inner.recent_listings.forget_at_and_below(folder);
        self.inner.prefetcher.drop_folder(folder, true);
    }

    /// The kernel's name for `path` and its inode's attributes, when this mount has them. A
    /// name that still leads to the same folder stays: once it is dropped, Linux tells every
    /// program standing in the folder that it was deleted.
    fn kernel_calls_for(&self, path: &FsPath, meta: Option<&EntryMeta>) -> Vec<KernelCall> {
        let inodes = self.inner.inodes.lock();
        let mut calls = Vec::new();
        let on_server = meta.map(|meta| meta.kind);
        if !inodes.still_names_folder(path, on_server)
            && let Some(parent) = path.parent().and_then(|parent| inodes.find(&parent))
        {
            calls.push(KernelCall::Entry {
                parent,
                name: OsString::from(path.name()),
            });
        }
        if let Some(ino) = inodes.find(path) {
            calls.push(KernelCall::Inode(ino));
        }
        calls
    }

    /// Spec "What the client caches" (NFS): whether every change to the names of folder
    /// `ino` reaches this mount as a feed line now, and under which run of the folder's trust
    /// (`Feed::vouches_for`).
    pub fn feed_vouch_for_folder(&self, ino: Ino) -> Option<u64> {
        let folder = self.path_of(ino).ok()?;
        self.inner.feed.vouches_for(&folder, Instant::now())
    }

    /// Spec "What the client caches" (NFS): when this mount last saw the names of folder
    /// `ino` change, through a record or a feed line (`MetaCache::names_changed_at`). This
    /// mount's own changes show in the folder's time already (`attr_of`).
    pub fn names_changed_at(&self, ino: Ino) -> Option<SystemTime> {
        let folder = self.path_of(ino).ok()?;
        self.inner.meta.lock().names_changed_at(&folder)
    }

    /// Test seam: whether the feed confirmed `folder` on its connection.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn feed_confirmed(&self, folder: &FsPath) -> bool {
        self.inner.feed.is_confirmed(folder)
    }

    /// Test seam: the feed's state for `folder`.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn feed_folder(&self, folder: &FsPath) -> Option<crate::feed::FolderFeed> {
        self.inner.feed.state().folder(folder).cloned()
    }

    /// Test seam: lines the feed received so far.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn feed_lines_received(&self) -> u64 {
        self.inner.feed.lines_received()
    }
}

/// The folder whose subscription a line belongs to.
fn line_folder(line: &Line) -> Option<FsPath> {
    match line {
        Line::Entry { path, .. } | Line::Gone { path } => path.parent(),
        Line::Relist { folder } | Line::Ended { folder, .. } => Some(folder.clone()),
    }
}
