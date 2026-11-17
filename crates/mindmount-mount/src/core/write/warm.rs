//! Own saves keep the cache warm (chunked-storage spec, "6. The mount"): a save of a file over
//! `whole_file_max_bytes` is answered with the new version's manifest, which is kept, and off
//! the reply path the mount caches every range of the new version it fully holds: written
//! bytes, plus base bytes it holds in the content cache for the buffer's holes. A range it
//! does not hold is not cached; a range of a chunk the save did not change is cached already.

use std::ops::Range;
use std::sync::Arc;

use mindmount_proto::ids::{NodeId, Version};
use mindmount_proto::types::{EntryMeta, Manifest};

use crate::attr::file_size;
use crate::buffer::{WriteBuffer, WriteState};
use crate::content::ContentKey;
use crate::core::read::read_piece;
use crate::core::{Layout, MountCore, Piece};

/// A save warms at most the cache's capacity divided by this (256 MiB of the 1 GiB default),
/// in file order, then stops. Local disk is cheaper than another download, so a file up to
/// that size stays fully warm after this mount saves it; and one save cannot flush the rest of
/// the cache.
const WARM_SHARE_OF_CAPACITY: u64 = 4;

/// A range of the saved version to cache, and where its bytes are.
pub(super) struct WarmRange {
    key: ContentKey,
    start: u64,
    end: u64,
    /// The buffer's holes in it, read from the base's cached pieces.
    from_base: Vec<BaseBytes>,
}

/// Bytes `at` of the file, held by the cached base piece `key` that starts at `piece_start`.
struct BaseBytes {
    at: Range<u64>,
    key: ContentKey,
    piece_start: u64,
}

/// Where the base's bytes are cached.
enum BasePieces {
    Whole(Piece),
    Layout(Layout),
}

impl BasePieces {
    fn piece_at(&self, offset: u64) -> Piece {
        match self {
            BasePieces::Whole(piece) => *piece,
            BasePieces::Layout(layout) => layout.piece(layout.number_at(offset)),
        }
    }
}

impl MountCore {
    /// Keeps the manifest a save answered as its version's, if it describes that version;
    /// the version's layout, to warm the cache with.
    pub(in crate::core) fn keep_saved_manifest(
        &self,
        meta: &EntryMeta,
        manifest: Manifest,
    ) -> Option<Layout> {
        let (node_id, version) = meta.node_id.zip(meta.version)?;
        let manifest = Arc::new(manifest);
        match Layout::new(Arc::clone(&manifest), node_id, version, file_size(meta)) {
            Ok(layout) => {
                self.inner.manifests.insert(node_id, version, manifest);
                Some(layout)
            }
            Err(detail) => {
                // The next read fetches the manifest again and reports it.
                tracing::debug!(%detail, path = %meta.path, "a save's manifest was not kept");
                None
            }
        }
    }

    /// The ranges of the saved version (`layout`) to cache, from the buffer as it was saved;
    /// called before the buffer is rebased, while its base is still the version its holes
    /// are of. At most `1 / WARM_SHARE_OF_CAPACITY` of the cache is planned, in file order.
    /// A buffer of another size than the saved version holds none of it: nothing is planned.
    pub(super) fn plan_warm(&self, state: &WriteState, layout: &Layout) -> Vec<WarmRange> {
        if state.size() != layout.size() {
            return Vec::new();
        }
        let content = &self.inner.content;
        let base = self.base_pieces(state);
        let mut budget = content.capacity() / WARM_SHARE_OF_CAPACITY;
        let mut plan = Vec::new();
        for number in 0..layout.count() {
            let piece = layout.piece(number);
            if content.contains(&piece.key) {
                continue;
            }
            if piece.len() > budget {
                break;
            }
            let holes = state.holes_in(piece.start..piece.end);
            let from_base = match (&base, holes.is_empty()) {
                (_, true) => Vec::new(),
                (Some(base), false) => {
                    match base_bytes(base, &holes, |key| content.contains(key)) {
                        Some(from_base) => from_base,
                        None => continue,
                    }
                }
                (None, false) => continue,
            };
            budget -= piece.len();
            plan.push(WarmRange {
                key: piece.key,
                start: piece.start,
                end: piece.end,
                from_base,
            });
        }
        plan
    }

    /// Copies the planned ranges into the content cache off the reply path, a bounded number
    /// of saves at a time. A change to the buffer during the copy stops it: a range is cached
    /// only with the bytes of the version its key names.
    pub(super) fn warm_saved(&self, state: &WriteState, plan: Vec<WarmRange>) {
        if plan.is_empty() {
            return;
        }
        let source = match state.buffer().try_clone() {
            Ok(source) => source,
            Err(error) => {
                tracing::debug!(%error, "warming the cache after a save failed");
                return;
            }
        };
        let facts = state.facts();
        let saved = facts.changes();
        let core = self.clone();
        tokio::spawn(async move {
            let Ok(_permit) = core.inner.save_warms.acquire().await else {
                return;
            };
            let worker = core.clone();
            let _ = tokio::task::spawn_blocking(move || {
                worker.copy_saved_ranges(&source, plan, || facts.changes() == saved);
            })
            .await;
        });
    }

    fn copy_saved_ranges(
        &self,
        source: &WriteBuffer,
        plan: Vec<WarmRange>,
        unchanged: impl Fn() -> bool,
    ) {
        let content = &self.inner.content;
        for range in plan {
            let Some(bytes) = self.saved_range_bytes(source, &range) else {
                continue;
            };
            if !unchanged() {
                return;
            }
            // A read may have cached it since the plan was made.
            if content.contains(&range.key) {
                continue;
            }
            if let Err(error) = content.insert(range.key, &bytes) {
                tracing::debug!(%error, key = ?range.key, "caching a saved range failed");
            }
        }
    }

    /// The range's bytes: the buffer's, with its holes from the base's cached pieces. None
    /// when a piece was evicted meanwhile or a read falls short.
    fn saved_range_bytes(&self, source: &WriteBuffer, range: &WarmRange) -> Option<Vec<u8>> {
        let len = range.end - range.start;
        let buffered = source.read_at(range.start, u32::try_from(len).ok()?).ok()?;
        if buffered.len() as u64 != len {
            return None;
        }
        let mut bytes = buffered.to_vec();
        for base in &range.from_base {
            let file = self.inner.content.get(&base.key)?;
            let want = base.at.end - base.at.start;
            let part = read_piece(&file, base.at.start - base.piece_start, want).ok()?;
            if part.len() as u64 != want {
                return None;
            }
            let at = usize::try_from(base.at.start - range.start).ok()?;
            bytes[at..at + part.len()].copy_from_slice(&part);
        }
        Some(bytes)
    }

    /// Where the state's base is cached: whole, or by its kept manifest. None when neither.
    fn base_pieces(&self, state: &WriteState) -> Option<BasePieces> {
        let (node_id, version): (NodeId, Version) = state.base_etag()?.current_version()?;
        let size = state.base_size()?;
        let whole = ContentKey::whole(node_id, version);
        if self.inner.content.contains(&whole) {
            return Some(BasePieces::Whole(Piece {
                key: whole,
                start: 0,
                end: size,
            }));
        }
        let manifest = self.inner.manifests.kept(node_id, version)?;
        let layout = Layout::new(manifest, node_id, version, size).ok()?;
        Some(BasePieces::Layout(layout))
    }
}

/// The base pieces that hold `holes`, if every one is cached.
fn base_bytes(
    base: &BasePieces,
    holes: &[Range<u64>],
    cached: impl Fn(&ContentKey) -> bool,
) -> Option<Vec<BaseBytes>> {
    let mut out = Vec::new();
    for hole in holes {
        let mut at = hole.start;
        while at < hole.end {
            let piece = base.piece_at(at);
            if piece.end <= at || !cached(&piece.key) {
                return None;
            }
            let to = hole.end.min(piece.end);
            out.push(BaseBytes {
                at: at..to,
                key: piece.key,
                piece_start: piece.start,
            });
            at = to;
        }
    }
    Some(out)
}
