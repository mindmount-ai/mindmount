use std::time::SystemTime;

use crate::attr::{
    Attr, ERRORS_FILE_INO, Entry, Ino, Kind, Lookup, ROOT_INO, STATUS_DIR_INO, STATUS_FILE_INO,
};
use crate::errno::Errno;
use crate::names::STATUS_DIR_NAME;

use super::MountCore;

pub(crate) const ERRORS_FILE_NAME: &str = "errors";
pub(crate) const STATUS_FILE_NAME: &str = "status";

impl MountCore {
    pub async fn lookup(&self, parent: Ino, name: &str) -> Result<Lookup, Errno> {
        if parent == STATUS_DIR_INO {
            return Ok(match self.virtual_entry_by_name(name) {
                Some(entry) => Lookup::Found(entry),
                None => Lookup::NotFound {
                    cache_for: self.inner.config.negative_ttl,
                },
            });
        }
        if parent == ROOT_INO && name == STATUS_DIR_NAME {
            return Ok(Lookup::Found(self.virtual_entry(STATUS_DIR_INO)));
        }
        let path = self.child_path(parent, name)?;
        if let Some(entry) = self.local_entry(&path) {
            return Ok(Lookup::Found(entry));
        }
        match self.fetch_meta(&path).await? {
            Some(meta) => Ok(Lookup::Found(self.entry(self.record_meta(&path, meta)))),
            None => Ok(Lookup::NotFound {
                cache_for: self.inner.config.negative_ttl,
            }),
        }
    }

    pub async fn getattr(&self, ino: Ino) -> Result<Entry, Errno> {
        if matches!(ino, STATUS_DIR_INO | ERRORS_FILE_INO | STATUS_FILE_INO) {
            return Ok(self.virtual_entry(ino));
        }
        let path = self.path_of(ino)?;
        if let Some(entry) = self.local_entry(&path) {
            return Ok(entry);
        }
        match self.fetch_meta(&path).await? {
            Some(meta) => Ok(self.entry(self.record_meta(&path, meta))),
            // The mount root may not exist yet: it appears once a file is written below it.
            None if ino == ROOT_INO => Ok(self.entry(Attr::new(
                ROOT_INO,
                Kind::Dir,
                0,
                SystemTime::now(),
                true,
                self.owner(),
            ))),
            None => Err(Errno::ENOENT),
        }
    }

    pub async fn readlink(&self, ino: Ino) -> Result<String, Errno> {
        let path = self.path_of(ino)?;
        let latest = self.inner.meta.lock().unwrap().latest(&path).cloned();
        let meta = match latest {
            Some(meta) => meta,
            None => self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?,
        };
        let target = meta.link_target.ok_or(Errno::EINVAL)?;
        Ok(crate::attr::link_text(
            &path,
            &target,
            &self.inner.config.root,
        ))
    }

    fn virtual_entry_by_name(&self, name: &str) -> Option<Entry> {
        match name {
            ERRORS_FILE_NAME => Some(self.virtual_entry(ERRORS_FILE_INO)),
            STATUS_FILE_NAME => Some(self.virtual_entry(STATUS_FILE_INO)),
            _ => None,
        }
    }

    /// Virtual entries are read-only; a file's size is its current rendering's length.
    pub(crate) fn virtual_entry(&self, ino: Ino) -> Entry {
        let (kind, size) = match ino {
            STATUS_DIR_INO => (Kind::Dir, 0),
            ERRORS_FILE_INO => (Kind::File, self.inner.errors.render().len() as u64),
            _ => (Kind::File, self.render_status().len() as u64),
        };
        self.entry(Attr::new(
            ino,
            kind,
            size,
            SystemTime::now(),
            false,
            self.owner(),
        ))
    }

    /// Replaced by the full status body in Task 10.
    pub(crate) fn render_status(&self) -> String {
        format!("root: {}\n", self.inner.config.root)
    }
}
