use std::time::Instant;

use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

use crate::attr::{Attr, DirItem, Fh, Ino, Kind, ROOT_INO};
use crate::errno::{Errno, Op, is_no_answer, is_not_found};
use crate::feed::Asks;
use crate::inodes::Origin;
use crate::names::STATUS_DIR_NAME;
use crate::remote::Fresh;

use super::prefetcher::WalkStep;
use super::recent_listings::{Covers, ListTicket};
use super::{Binding, MountCore, RecordOnFailure, VirtualNode};
use crate::feed::InFlightGuard;
use crate::prefetch::SubtreeSnapshot;

/// One entry of a folder listing, before `opendir` numbers it.
struct Listed {
    name: String,
    attr: Attr,
    /// The kind the server listed at this name, `None` for an entry only this mount has.
    /// It differs from `attr.kind` where a local entry of another kind wins.
    server_kind: Option<Kind>,
}

impl MountCore {
    /// Lists the folder now (spec: each `opendir` re-lists) and keeps the result for
    /// `readdir`/`readdirplus`, which page through it by offset.
    pub async fn opendir(&self, ino: Ino) -> Result<Fh, Errno> {
        let mut entries = if VirtualNode::from_ino(ino) == Some(VirtualNode::StatusDir) {
            VirtualNode::STATUS_DIR_FILES
                .into_iter()
                .map(|node| Listed {
                    name: node.name().to_owned(),
                    attr: self.virtual_entry(node).attr,
                    server_kind: None,
                })
                .collect()
        } else {
            self.folder_entries(ino).await?
        };
        entries.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));

        let dot = self.local_attr(ino, Kind::Dir, 0);
        let dotdot = Attr {
            ino: self.parent_ino(ino),
            ..dot
        };
        let dots = [
            Listed {
                name: ".".to_owned(),
                attr: dot,
                server_kind: None,
            },
            Listed {
                name: "..".to_owned(),
                attr: dotdot,
                server_kind: None,
            },
        ];
        let items = dots
            .into_iter()
            .chain(entries)
            .enumerate()
            .map(|(index, Listed { name, attr, .. })| DirItem {
                offset: index as u64 + 1,
                name,
                attr,
            })
            .collect();
        let fh = self.new_fh();
        self.inner.dirs.insert(fh, items);
        Ok(fh)
    }

    /// Every item from `offset` on (tests and small listings; the adapter pages with
    /// `readdir_each`).
    pub fn readdir(&self, fh: Fh, offset: u64) -> Result<Vec<DirItem>, Errno> {
        let mut items = Vec::new();
        self.readdir_each(fh, offset, |item| {
            items.push(item.clone());
            false
        })?;
        Ok(items)
    }

    /// Hands the items from `offset` on to `add` until it answers `true` (the kernel's
    /// reply buffer is full), so one call copies only what fits in one reply.
    pub fn readdir_each(
        &self,
        fh: Fh,
        offset: u64,
        mut add: impl FnMut(&DirItem) -> bool,
    ) -> Result<(), Errno> {
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        self.inner
            .dirs
            .visit(fh, |items| {
                for item in items.iter().skip(start) {
                    if add(item) {
                        break;
                    }
                }
            })
            .ok_or(Errno::EBADF)
    }

    pub fn releasedir(&self, fh: Fh) {
        self.inner.dirs.remove(fh);
    }

    async fn folder_entries(&self, ino: Ino) -> Result<Vec<Listed>, Errno> {
        let (path, kind, origin) = {
            let inodes = self.inner.inodes.lock();
            let inode = inodes.get(ino).ok_or(Errno::ENOENT)?;
            (inode.path.clone(), inode.kind, inode.origin)
        };
        if kind != Kind::Dir {
            return Err(Errno::ENOTDIR);
        }
        let locals_before = {
            let mut inodes = self.inner.inodes.lock();
            inodes.end_note(ino);
            inodes.local_children(&path)
        };
        // A folder only this mount has lists its local entries alone.
        let only_here = matches!(origin, Origin::LocalFolder | Origin::LocalOnly);
        // When the server's answer was asked for: this mount's own changes since then are
        // not in it.
        let mut answered_from = Instant::now();
        let mut entries = if only_here {
            Vec::new()
        } else {
            // A listing uses the folder itself (spec "Subscribing").
            self.inner.feed.use_folder(&path);
            // Every opendir of a server folder counts toward a recursive walk, a kept listing's
            // or not (spec "Recursive reads"): a walk whose upper folders answer from kept
            // listings and whose lower ones do not is still one walk, and its read must start
            // before the walk's first delete.
            match self.entries_from_kept_listing(&path) {
                Some(entries) => {
                    self.prefetch_for_walk(&path, WalkStep::KeptListing).await;
                    entries
                }
                None => {
                    self.prefetch_for_walk(&path, WalkStep::Listed).await;
                    let (entries, sent_at) = self.list_server_folder(&path).await?;
                    answered_from = sent_at;
                    entries
                }
            }
        };
        if !only_here {
            self.remember_listing(&path, &entries);
        }
        if self.lists_anything_on_server(&path, &entries) {
            // The folder, and so every folder above it, holds something on the server now:
            // should another client empty them later, they vanish (spec "Folders").
            self.inner.inodes.lock().forget_emptied_up_to(&path);
        }
        self.keep_emptied_children(&path, &entries);
        if !only_here {
            self.drop_local_only_in_vanished_folders(
                &path,
                &entries,
                &locals_before,
                answered_from,
            );
        }
        self.adopt_local_folders_on_server(&path, &entries);
        self.merge_local_children(&path, &mut entries, locals_before);
        Ok(entries)
    }

    /// Spec "The queue in the mount's view": the server entries of an implicit folder's
    /// listing, so `rmdir` answers locally once this mount removed each of them. An anchor
    /// (or a folder whose record is not known) is not remembered.
    fn remember_listing(&self, folder: &FsPath, entries: &[Listed]) {
        let implicit = self
            .inner
            .meta
            .lock()
            .latest(folder)
            .is_some_and(|meta| meta.implicit);
        if !implicit {
            self.inner.listings.forget(folder);
            return;
        }
        let names = entries
            .iter()
            .filter(|listed| listed.server_kind.is_some())
            .map(|listed| listed.name.clone());
        self.inner.listings.record(folder, names);
    }

    /// Spec "Folder prefetch": one page of `folder`, stored as an opendir listing stores its
    /// entries, and its names reported on the ticket so lookups in the folder answer from it.
    /// A `404` is a listing without names (spec "A missing folder answers not found"): the
    /// server answers it only when the caller can see nothing at or below the folder. A
    /// listing that got no answer is the lookup's error, the one a stat would get: a stat
    /// after it would only wait for the same timeout again. After any other HTTP error the
    /// lookups stat, and report what fails for them.
    pub(crate) async fn prefetch_folder(
        &self,
        folder: &FsPath,
        ticket: ListTicket,
    ) -> Result<(), Errno> {
        self.count_repeat_listing(folder);
        let in_flight = self.inner.feed.track(Asks::Listing(folder.clone()));
        let sent_at = Instant::now();
        let page = match self.inner.remote.list_page(folder, None).await {
            Ok(page) => page,
            Err(error) if is_no_answer(&error) => {
                let errno = self.remote_failure(Op::List, folder, &error, RecordOnFailure::Keep);
                ticket.got_no_answer(errno);
                return Err(errno);
            }
            Err(error) if is_not_found(&error) => {
                ticket.listed(sent_at, Vec::new(), Covers::All, in_flight.raced());
                self.mark_listing_raced(folder, sent_at, &in_flight);
                return Ok(());
            }
            Err(_) => {
                ticket.failed();
                return Ok(());
            }
        };
        let names: Vec<String> = page.entries.iter().map(|meta| meta.name.clone()).collect();
        let covers = match (&page.next_cursor, names.last()) {
            (None, _) => Covers::All,
            (Some(_), last) => Covers::UpTo(last.cloned().unwrap_or_default()),
        };
        let mut entries = Vec::with_capacity(names.len());
        for meta in page.map(|page| page.entries) {
            if self
                .push_listed(folder, meta, sent_at, &in_flight, &mut entries)
                .is_err()
            {
                ticket.failed();
                return Ok(());
            }
        }
        ticket.listed(sent_at, names, covers, in_flight.raced());
        self.mark_listing_raced(folder, sent_at, &in_flight);
        Ok(())
    }

    /// Whether a line raced the listing of `folder` sent at `sent_at` is read again once it
    /// is installed: a line marked before the install is seen here, one marked after it
    /// changed the installed listing.
    fn mark_listing_raced(&self, folder: &FsPath, sent_at: Instant, in_flight: &InFlightGuard) {
        if in_flight.raced() {
            self.inner.recent_listings.mark_raced(folder, sent_at);
        }
    }

    /// A listing request for a confirmed folder whose listing this mount held: a repeat the
    /// feed did not save.
    fn count_repeat_listing(&self, folder: &FsPath) {
        if self.inner.feed.is_confirmed(folder) && self.inner.recent_listings.has_listing(folder) {
            self.inner.feed.count_repeat();
        }
    }

    /// Spec "Listings": a confirmed folder's listing that the feed kept valid, with a valid
    /// record for each name, answers `readdir` with no request. `None` when any of it is
    /// missing: the folder is listed from the server.
    fn entries_from_kept_listing(&self, folder: &FsPath) -> Option<Vec<Listed>> {
        if !self.inner.feed.is_confirmed(folder) {
            return None;
        }
        let kept = self.inner.recent_listings.kept(folder, Instant::now())?;
        let validity = kept.validity;
        let mut entries = Vec::with_capacity(kept.names.len());
        for name in kept.names {
            if self.is_status_folder(folder, &name) {
                continue;
            }
            let child = folder.join(&name).ok()?;
            if self.inner.group_commit.hides(&child) {
                continue;
            }
            let meta = self.inner.meta.lock().fresh(&child).cloned()?;
            let server_kind = Some(Kind::of(&meta));
            self.server_entry_wins(&child);
            let attr = match self.local_entry(&child) {
                Some(local) if Some(local.attr.kind) != server_kind => local.attr,
                _ => self.attr_of(&child, &meta),
            };
            entries.push(Listed {
                name,
                attr,
                server_kind,
            });
        }
        self.inner.feed.count_trusted(validity);
        Some(entries)
    }

    /// Every entry of a server folder, page by page, recording metadata (READDIRPLUS). A
    /// complete listing also answers lookups in the folder for a while (spec "Folder
    /// prefetch"), from when its first page was asked for; so does a `404` on the first page,
    /// as a listing without names. A `404` on a later page says nothing about the pages
    /// before it, and answers nothing. Also returns when the answer was asked for: the first
    /// page's request, or the subtree read's.
    async fn list_server_folder(&self, path: &FsPath) -> Result<(Vec<Listed>, Instant), Errno> {
        if let Some(snapshot) = self.inner.prefetcher.fresh_snapshot(path)
            && let Some(children) = snapshot.children(path)
        {
            let entries = self.entries_from_snapshot(path, children, &snapshot)?;
            return Ok((entries, snapshot.taken()));
        }
        self.count_repeat_listing(path);
        // A listing of several pages counts from its first page's request (decision 5).
        let in_flight = self.inner.feed.track(Asks::Listing(path.clone()));
        let mut entries = Vec::new();
        let mut names = Vec::new();
        let mut cursor: Option<String> = None;
        let first_sent_at = Instant::now();
        loop {
            let sent_at = Instant::now();
            let page = match self.inner.remote.list_page(path, cursor.as_deref()).await {
                Ok(page) => page,
                // A folder removed remotely lists as empty instead of failing `ls`.
                Err(error) if is_not_found(&error) => {
                    if cursor.is_none() {
                        self.inner.recent_listings.record(
                            path,
                            first_sent_at,
                            Vec::new(),
                            Covers::All,
                            in_flight.raced(),
                        );
                        self.mark_listing_raced(path, first_sent_at, &in_flight);
                    }
                    return Ok((entries, first_sent_at));
                }
                Err(error) => {
                    return Err(self.remote_failure(Op::List, path, &error, RecordOnFailure::Keep));
                }
            };
            let next_cursor = page.next_cursor.clone();
            names.extend(page.entries.iter().map(|meta| meta.name.clone()));
            for meta in page.map(|page| page.entries) {
                self.push_listed(path, meta, sent_at, &in_flight, &mut entries)?;
            }
            match next_cursor {
                Some(next) => cursor = Some(next),
                None => {
                    self.inner.recent_listings.record(
                        path,
                        first_sent_at,
                        names,
                        Covers::All,
                        in_flight.raced(),
                    );
                    self.mark_listing_raced(path, first_sent_at, &in_flight);
                    return Ok((entries, first_sent_at));
                }
            }
        }
    }

    fn entries_from_snapshot(
        &self,
        path: &FsPath,
        children: &[Fresh<EntryMeta>],
        snapshot: &SubtreeSnapshot,
    ) -> Result<Vec<Listed>, Errno> {
        let taken = snapshot.taken();
        let validity = self
            .inner
            .feed
            .validity(&snapshot.facts(), Some(path), Instant::now());
        self.inner.feed.count_trusted(validity);
        let mut entries = Vec::with_capacity(children.len());
        // A line for the folder after this point drops it from the snapshot before it changes
        // a record, so a record stored from the snapshot is checked against that under the
        // record lock.
        let raced = || snapshot.raced || snapshot.children(path).is_none();
        for meta in children.iter().cloned() {
            self.push_listed_answer(path, meta, taken, &raced, &mut entries)?;
        }
        let names = children.iter().map(|meta| meta.name.clone()).collect();
        self.inner
            .recent_listings
            .record(path, taken, names, Covers::All, snapshot.raced);
        Ok(entries)
    }

    /// Adds one server entry of `folder` to `entries`, storing its record as answered to a
    /// request sent at `sent_at`. The status folder's name in the mount root is the mount's
    /// own and is never listed from the server. A local entry of another kind at that name
    /// wins, as in `lookup`: its unsaved data stays, and the conflict surfaces at its save.
    fn push_listed(
        &self,
        folder: &FsPath,
        meta: Fresh<EntryMeta>,
        sent_at: Instant,
        in_flight: &InFlightGuard,
        entries: &mut Vec<Listed>,
    ) -> Result<(), Errno> {
        self.push_listed_answer(folder, meta, sent_at, &|| in_flight.raced(), entries)
    }

    /// `push_listed` for an answer whose race with a feed line `raced` tells, asked under the
    /// record lock as the record is stored.
    fn push_listed_answer(
        &self,
        folder: &FsPath,
        meta: Fresh<EntryMeta>,
        sent_at: Instant,
        raced: &dyn Fn() -> bool,
        entries: &mut Vec<Listed>,
    ) -> Result<(), Errno> {
        if self.is_status_folder(folder, &meta.name) {
            return Ok(());
        }
        let child = folder.join(&meta.name)?;
        // Removed by this mount, not applied yet (spec "The queue in the mount's view"), or
        // removed after this listing was asked for: a delete applied while it was answered.
        if self.inner.group_commit.hides(&child) || self.removed_since(&child, sent_at) {
            return Ok(());
        }
        let name = meta.name.clone();
        let server_kind = Some(Kind::of(&meta));
        self.server_entry_wins(&child);
        if let Some(local) = self.local_entry(&child)
            && Some(local.attr.kind) != server_kind
        {
            entries.push(Listed {
                name,
                attr: local.attr,
                server_kind,
            });
            return Ok(());
        }
        let attr = self.record_meta(&child, meta, sent_at, raced);
        entries.push(Listed {
            name,
            attr,
            server_kind,
        });
        Ok(())
    }

    /// This mount removed (or moved away) `path` after `sent_at` and holds no newer record.
    fn removed_since(&self, path: &FsPath, sent_at: Instant) -> bool {
        let meta = self.inner.meta.lock();
        meta.own_changes().path_changed_since(path, sent_at) && meta.latest(path).is_none()
    }

    fn is_status_folder(&self, folder: &FsPath, name: &str) -> bool {
        folder == &self.inner.config.root && name == STATUS_DIR_NAME
    }

    /// A listing is complete: a folder this mount emptied that is missing from it has
    /// vanished and is kept as a local folder (spec "Folders"); one listed with a record
    /// stored is on the server, so its note goes. A listed one without a record was answered
    /// before this mount's own change, which may have emptied it since: the note stays.
    fn keep_emptied_children(&self, folder: &FsPath, entries: &[Listed]) {
        let noted = self.inner.inodes.lock().emptied_children(folder);
        for child in noted {
            if !entries.iter().any(|listed| listed.name == child.name()) {
                self.keep_emptied_folder(&child);
                continue;
            }
            if self.has_record(&child) {
                self.forget_emptied_unless_deleting(&child);
            }
        }
    }

    /// A listed entry whose record was stored was answered after this mount's own changes
    /// (an outdated answer is not stored), so it is on the server now.
    fn has_record(&self, path: &FsPath) -> bool {
        self.inner.meta.lock().latest(path).is_some()
    }

    /// An entry stays on the server: listed with a record stored, and no delete of this
    /// mount's queued at or below it. A folder whose files this mount is deleting may vanish
    /// once they are applied: `rm -r` lists each folder again on its way back up (the kernel
    /// opens `..`), and that listing must not drop the notes of the folders it is emptying.
    fn lists_anything_on_server(&self, folder: &FsPath, entries: &[Listed]) -> bool {
        entries.iter().any(|listed| {
            folder.join(&listed.name).is_ok_and(|child| {
                self.has_record(&child) && !self.inner.group_commit.deletes_at_or_below(&child)
            })
        })
    }

    /// Spec "Local-only names": a server folder inside `folder` that its complete listing
    /// lacks was removed elsewhere, and the local-only entries below it go with it. A folder
    /// that was local when the listing was asked for (`locals_before`) is skipped: its first
    /// save may have landed after the server answered. So is one this mount changed (moved
    /// in, say) after the answer was asked for at `answered_from`: the answer cannot show it.
    fn drop_local_only_in_vanished_folders(
        &self,
        folder: &FsPath,
        entries: &[Listed],
        locals_before: &[Ino],
        answered_from: Instant,
    ) {
        if !self.keeps_local_only_names() {
            return;
        }
        let holding = self
            .inner
            .inodes
            .lock()
            .server_folders_holding_local_only(folder);
        for child in holding {
            let listed = entries.iter().any(|listed| listed.name == child.name());
            let was_local = self
                .inner
                .inodes
                .lock()
                .find(&child)
                .is_some_and(|ino| locals_before.contains(&ino));
            let changed_here = self
                .inner
                .meta
                .lock()
                .own_changes()
                .path_changed_since(&child, answered_from);
            if !listed && !was_local && !changed_here {
                self.drop_local_only_below(&child);
            }
        }
    }

    /// A local folder the server lists as a folder (another client wrote inside it) is listed
    /// from the server from now on, so their files show up. The server's own kind decides,
    /// not the merged one: where the server has a file, the local folder wins the listing and
    /// stays local, so the unsaved files below it fail loudly at their save.
    fn adopt_local_folders_on_server(&self, folder: &FsPath, entries: &[Listed]) {
        let locals = self.inner.inodes.lock().local_children(folder);
        for ino in locals {
            let Ok(child) = self.path_of(ino) else {
                continue;
            };
            let listed_as_folder = entries
                .iter()
                .any(|listed| listed.name == child.name() && listed.server_kind == Some(Kind::Dir));
            if listed_as_folder && self.has_record(&child) {
                self.inner.inodes.lock().mark_folder_on_server(&child);
            }
        }
    }

    /// Adds the local entries the server listing lacks: those local now, and those that were
    /// local when the listing was asked for. A new folder (or a pending create) whose first
    /// save lands while the listing is on its way is in neither half otherwise: the server
    /// answered without it, and it is no longer local once the save is applied.
    fn merge_local_children(&self, path: &FsPath, entries: &mut Vec<Listed>, before: Vec<Ino>) {
        let mut locals = self.inner.inodes.lock().local_children(path);
        for ino in before {
            if !locals.contains(&ino) {
                locals.push(ino);
            }
        }
        for ino in locals {
            let Binding::Live { path: child, .. } = self.binding(ino) else {
                continue;
            };
            if child.parent().as_ref() != Some(path)
                || entries.iter().any(|listed| listed.name == child.name())
                || self.inner.group_commit.hides(&child)
            {
                continue;
            }
            let attr = match self.local_entry(&child) {
                Some(entry) => entry.attr,
                // Landed on the server during the listing: its last known attributes.
                None => match self.orphan_attr(ino) {
                    Ok(attr) => attr,
                    Err(_) => continue,
                },
            };
            entries.push(Listed {
                name: child.name().to_owned(),
                attr,
                server_kind: None,
            });
        }
    }

    /// The `..` entry. The root and the status folder have the root as parent, and so does an
    /// inode whose parent this mount no longer knows.
    pub(crate) fn parent_ino(&self, ino: Ino) -> Ino {
        if ino == ROOT_INO || VirtualNode::from_ino(ino) == Some(VirtualNode::StatusDir) {
            return ROOT_INO;
        }
        let inodes = self.inner.inodes.lock();
        inodes
            .get(ino)
            .and_then(|inode| inode.path.parent())
            .and_then(|parent| inodes.find(&parent))
            .unwrap_or(ROOT_INO)
    }
}
