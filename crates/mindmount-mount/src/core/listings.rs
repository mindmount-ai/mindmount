//! Spec "The queue in the mount's view": what each folder's last listing held, so `rmdir` of
//! a folder `rm -r` emptied answers without a request.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::time::Instant;

use mindmount_proto::path::FsPath;

use super::MountCore;

/// Folders whose last listing is remembered; the oldest is forgotten past this. `rm -r`
/// lists a folder shortly before it empties it, so only recent listings matter.
const REMEMBERED_LISTINGS: usize = 4_096;

/// For each implicit server folder this mount listed, the names of that listing this mount
/// has not removed since (a queued or sent delete, or a folder removed by `rmdir`).
#[derive(Default)]
pub(crate) struct LastListings {
    inner: Mutex<Listings>,
}

#[derive(Default)]
struct Listings {
    next: u64,
    folders: HashMap<FsPath, Listing>,
    /// The folders in the order they were listed, by `Listing::number`.
    oldest_first: BTreeMap<u64, FsPath>,
}

struct Listing {
    number: u64,
    left: HashSet<String>,
}

impl Listings {
    fn forget(&mut self, folder: &FsPath) {
        if let Some(listing) = self.folders.remove(folder) {
            self.oldest_first.remove(&listing.number);
        }
    }
}

impl LastListings {
    /// `folder` (an implicit server folder) was just listed with these server entries. An
    /// anchor is not recorded: removing its files leaves it on the server.
    pub fn record(&self, folder: &FsPath, names: impl IntoIterator<Item = String>) {
        let mut listings = self.inner.lock().unwrap();
        listings.forget(folder);
        let number = listings.next;
        listings.next += 1;
        let left = names.into_iter().collect();
        listings
            .folders
            .insert(folder.clone(), Listing { number, left });
        listings.oldest_first.insert(number, folder.clone());
        if listings.folders.len() > REMEMBERED_LISTINGS
            && let Some((_, oldest)) = listings.oldest_first.pop_first()
        {
            listings.folders.remove(&oldest);
        }
    }

    /// `folder`'s listing is no longer one `rmdir` may answer from (an anchor).
    pub fn forget(&self, folder: &FsPath) {
        self.inner.lock().unwrap().forget(folder);
    }

    /// This mount removed `path` (a delete queued, or a folder removed): its name leaves
    /// its folder's listing, and its own listing, if any, is forgotten.
    pub fn removed(&self, path: &FsPath) {
        let mut listings = self.inner.lock().unwrap();
        listings.forget(path);
        if let Some(parent) = path.parent()
            && let Some(listing) = listings.folders.get_mut(&parent)
        {
            listing.left.remove(path.name());
        }
    }

    /// Every entry of `folder`'s last listing was removed by this mount.
    pub fn all_removed(&self, folder: &FsPath) -> bool {
        let listings = self.inner.lock().unwrap();
        listings
            .folders
            .get(folder)
            .is_some_and(|listing| listing.left.is_empty())
    }

    /// This mount put something at `path` (a save, a create, a move): a folder above it
    /// whose listing does not name the way down holds an entry its listing never had, so
    /// that listing is forgotten.
    pub fn added(&self, path: &FsPath) {
        let mut listings = self.inner.lock().unwrap();
        if listings.folders.is_empty() {
            return;
        }
        for entry in path.ancestors_and_self() {
            let Some(folder) = entry.parent() else {
                continue;
            };
            let names_it = listings
                .folders
                .get(&folder)
                .is_none_or(|listing| listing.left.contains(entry.name()));
            if !names_it {
                listings.forget(&folder);
            }
        }
    }

    /// A delete of `path` failed: the file shows again, so no folder above it is empty.
    pub fn forget_above(&self, path: &FsPath) {
        let mut listings = self.inner.lock().unwrap();
        for folder in path.ancestors() {
            listings.forget(&folder);
        }
    }
}

/// A change that folder listings must follow. Every change reaches both stores through
/// `MountCore::listings_changed`, so what each store does with each change is in one place.
pub(crate) enum ListingChange {
    /// A file or folder now exists at the path.
    Added(FsPath),
    /// Nothing exists at the path any more.
    Removed(FsPath),
    /// A folder moved: what a recent listing said about either folder describes neither now.
    FolderMoved { from: FsPath, to: FsPath },
    /// `rmdir` of a server folder: it is out of the inode table.
    FolderForgotten(FsPath),
    /// The server refused a delete: the file shows again, so no folder above it is empty.
    DeleteRefused(FsPath),
}

impl ListingChange {
    /// Where the change puts an entry, if it does.
    fn added_path(&self) -> Option<&FsPath> {
        match self {
            Self::Added(path) | Self::FolderMoved { to: path, .. } => Some(path),
            Self::Removed(_) | Self::FolderForgotten(_) | Self::DeleteRefused(_) => None,
        }
    }
}

impl MountCore {
    /// The lookup store's half of `change` that a `readdir` must see before the entry shows
    /// anywhere else: a kept listing that lacks the added entry stops answering. An own change
    /// calls it before its inodes change (the server applied the change already), so a
    /// `readdir` on another thread never finds the new entry gone from the inodes' local
    /// entries yet missing from a kept listing. `listings_changed` notes it again, which only
    /// moves the time later.
    pub(crate) fn note_added_entry(&self, change: &ListingChange) {
        if let Some(path) = change.added_path() {
            self.inner.recent_listings.added_here(path, Instant::now());
        }
    }

    /// The rmdir store (`listings`) keeps each listed folder's names this mount has not
    /// removed; the lookup store (`recent_listings`) is checked against this mount's changes
    /// when a lookup reads it, so only a change that makes a folder's listing describe another
    /// folder forgets it there. `readdir` answers from a kept listing as a whole, so an added
    /// entry is noted there too: a listing sent before it is not kept. Forgotten or noted
    /// after the change took effect, so a listing sent before it is never installed or kept.
    pub(crate) fn listings_changed(&self, change: ListingChange) {
        self.note_added_entry(&change);
        let rmdir_store = &self.inner.listings;
        let lookup_store = &self.inner.recent_listings;
        match change {
            ListingChange::Added(path) => rmdir_store.added(&path),
            ListingChange::Removed(path) => rmdir_store.removed(&path),
            ListingChange::FolderMoved { from, to } => {
                lookup_store.forget(&from);
                lookup_store.forget(&to);
                rmdir_store.added(&to);
            }
            ListingChange::FolderForgotten(path) => {
                rmdir_store.removed(&path);
                lookup_store.forget(&path);
            }
            ListingChange::DeleteRefused(path) => rmdir_store.forget_above(&path),
        }
    }
}

#[cfg(test)]
mod tests {
    use mindmount_testkit::p;

    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_folder_is_all_removed_once_each_listed_name_is() {
        let listings = LastListings::default();
        assert!(!listings.all_removed(&p("/d")), "no listing");
        listings.record(&p("/d"), names(&["a", "b"]));
        listings.removed(&p("/d/a"));
        assert!(!listings.all_removed(&p("/d")));
        listings.removed(&p("/d/b"));
        assert!(listings.all_removed(&p("/d")));
        listings.removed(&p("/d"));
        assert!(
            !listings.all_removed(&p("/d")),
            "a removed folder is forgotten"
        );
    }

    #[test]
    fn a_new_entry_below_forgets_the_listings_that_lack_it() {
        let listings = LastListings::default();
        listings.record(&p("/d"), names(&["e"]));
        listings.record(&p("/d/e"), names(&["f"]));
        listings.removed(&p("/d/e/f"));
        listings.added(&p("/d/e/f"));
        assert!(!listings.all_removed(&p("/d/e")), "f is back");
        listings.record(&p("/d/e"), Vec::new());
        listings.removed(&p("/d/e"));
        listings.added(&p("/d/e/g"));
        assert!(!listings.all_removed(&p("/d")), "e is back");
    }

    #[test]
    fn a_failed_delete_forgets_every_folder_above() {
        let listings = LastListings::default();
        listings.record(&p("/d"), Vec::new());
        listings.record(&p("/d/e"), Vec::new());
        listings.forget_above(&p("/d/e/f"));
        assert!(!listings.all_removed(&p("/d")));
        assert!(!listings.all_removed(&p("/d/e")));
    }

    #[test]
    fn the_oldest_listing_is_forgotten_past_the_cap() {
        let listings = LastListings::default();
        for i in 0..=REMEMBERED_LISTINGS {
            listings.record(&p(&format!("/d{i}")), Vec::new());
        }
        assert!(!listings.all_removed(&p("/d0")));
        assert!(listings.all_removed(&p(&format!("/d{REMEMBERED_LISTINGS}"))));
    }
}
