//! Fixtures shared by the unit tests.

use std::sync::Arc;

use agent_fs_client::{Auth, Client};
use agent_fs_proto::api::ReadBatchItem;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, NodeKind};
use agent_fs_testkit::p;

use crate::config::{EntryOwner, MountConfig};
use crate::core::MountCore;
use crate::notify::RecordingNotifier;
use crate::remote::Fresh;

const TEST_OWNER: EntryOwner = EntryOwner {
    uid: 1000,
    gid: 1000,
};

/// Nothing listens here: an offline core's tests send no request.
const UNUSED_SERVER: &str = "http://127.0.0.1:9";

/// A core over `cache` whose client is never used, for tests that only map, record and
/// install without a server.
pub(crate) fn offline_core(cache: &tempfile::TempDir) -> MountCore {
    let config = MountConfig::new(FsPath::root(), cache.path().join("mount"), TEST_OWNER);
    let client = Client::new(UNUSED_SERVER, Auth::Bearer("unused".to_owned())).unwrap();
    MountCore::new(config, client, Arc::new(RecordingNotifier::default())).unwrap()
}

/// A subtree-read item for a plain file at `path`, without inline content.
pub(crate) fn file_item(path: &str) -> Fresh<ReadBatchItem> {
    let path = p(path);
    let mut meta = EntryMeta::implicit_dir(path.clone(), true);
    meta.kind = NodeKind::File;
    meta.implicit = false;
    Fresh::assumed(ReadBatchItem {
        path,
        meta: Some(meta),
        content: None,
        error: None,
    })
}
