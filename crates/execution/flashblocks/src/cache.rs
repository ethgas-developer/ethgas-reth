//! Cache for flashblocks that arrive before their canonical block.

use std::collections::{BTreeMap, HashMap, HashSet};

use alloy_primitives::{B256, BlockNumber};
use alloy_rpc_types_engine::PayloadId;

use crate::payload::FlashBlock;

/// Maximum number of blocks ahead of the latest canonical block for which
/// flashblocks may be cached. Flashblocks further ahead than this are rejected
/// to avoid unbounded memory growth during syncing.
const MAX_CACHE_AHEAD_BLOCKS: u64 = 5;

/// Whether a flashblock belongs to a stream that the node can still apply.
///
/// A stream is the flashblocks of one build: one payload id, from index 0 on. When the builder
/// starts a block again, a new stream starts, and the old build can still send late flashblocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    /// The block's current stream, or a stream the node sees for the first time.
    Open,
    /// A stream seen before that is not the block's current stream: a newer stream of its block,
    /// or of an earlier block, replaced it, or the node lacks its index 0. The node ignores its
    /// flashblocks.
    Closed,
}

/// The streams of one block.
#[derive(Debug, Default)]
struct BlockStreams {
    /// The stream whose index 0 arrived last, unless a newer stream came without its index 0.
    current: Option<PayloadId>,
    /// Every stream seen for this block, `current` included.
    seen: HashSet<PayloadId>,
    /// Flashblocks of `current` that wait for their parent, by index, from index 0 without a gap.
    held: BTreeMap<u64, FlashBlock>,
}

/// Holds the flashblocks of streams whose parent block the node does not have. Once the node has
/// the parent, the caller drains them and feeds them through normal execution.
///
/// It also records the streams of each block, so that a restarted build replaces the old one
/// both here and in the pending state.
#[derive(Debug)]
pub struct FlashblockCache {
    /// The streams of each block number inside the cache window.
    entries: HashMap<BlockNumber, BlockStreams>,

    /// The latest canonical block number we have observed, used to decide
    /// whether a flashblock is close enough to cache.
    latest_canonical: Option<BlockNumber>,
}

impl FlashblockCache {
    /// Creates a new cache initialized with the given canonical block number.
    pub fn new(latest_canonical: BlockNumber) -> Self {
        Self { entries: HashMap::new(), latest_canonical: Some(latest_canonical) }
    }

    /// Returns `true` when the flashblock's block number is within
    /// [`MAX_CACHE_AHEAD_BLOCKS`] of the latest known canonical block and is
    /// therefore eligible for caching.
    pub const fn is_cacheable(&self, block_number: BlockNumber) -> bool {
        match self.latest_canonical {
            Some(canonical) => block_number <= canonical + MAX_CACHE_AHEAD_BLOCKS + 1,
            None => false,
        }
    }

    /// Records the stream of `flashblock` and returns whether the node can still apply it.
    ///
    /// A stream not seen before is newer than every stream seen for the block, so it closes them
    /// and drops their held flashblocks. With index 0 it becomes the block's current stream, and
    /// it closes the streams seen for the later blocks in the same way: the builder built them on
    /// an older stream of this block. With a later index the node lacks its start, so the block
    /// has no current stream until a new one starts, and the stream's next flashblocks are closed
    /// too. Blocks beyond the cache window are not recorded.
    pub fn observe(&mut self, flashblock: &FlashBlock) -> StreamState {
        let block_number = flashblock.metadata.block_number;
        if !self.is_cacheable(block_number) {
            return StreamState::Open;
        }
        let streams = self.entries.entry(block_number).or_default();
        let payload_id = flashblock.payload_id;
        if streams.current == Some(payload_id) {
            return StreamState::Open;
        }
        if !streams.seen.insert(payload_id) {
            return StreamState::Closed;
        }
        streams.current = (flashblock.index == 0).then_some(payload_id);
        streams.held.clear();
        if flashblock.index == 0 {
            for (&number, later) in &mut self.entries {
                if number > block_number {
                    later.current = None;
                    later.held.clear();
                }
            }
        }
        StreamState::Open
    }

    /// Inserts a flashblock into the cache.
    ///
    /// Returns `true` if the flashblock was cached. It is not when its block number exceeds the
    /// cache-ahead limit, when it is not a flashblock of the block's current stream, or when a
    /// later index arrives without the index before it.
    pub fn insert(&mut self, flashblock: FlashBlock) -> bool {
        let block_number = flashblock.metadata.block_number;
        if !self.is_cacheable(block_number) {
            return false;
        }
        self.observe(&flashblock);
        let Some(streams) = self.entries.get_mut(&block_number) else { return false };
        let follows = flashblock.index == 0 || streams.held.contains_key(&(flashblock.index - 1));
        if streams.current != Some(flashblock.payload_id) || !follows {
            return false;
        }
        streams.held.insert(flashblock.index, flashblock);
        true
    }

    /// The parent that each held stream declares in its index 0, in block order.
    pub fn held_parents(&self) -> Vec<(BlockNumber, B256)> {
        let mut parents: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(&block_number, streams)| {
                Some((block_number, streams.held.get(&0)?.base.as_ref()?.parent_hash))
            })
            .collect();
        parents.sort_unstable();
        parents
    }

    /// Takes the cached flashblocks for the given block number, sorted by index. Returns an empty
    /// `Vec` when nothing is cached. The block's streams stay recorded, so that a late flashblock
    /// of an older stream stays closed after the replay.
    pub fn drain(&mut self, block_number: BlockNumber) -> Vec<FlashBlock> {
        self.entries
            .get_mut(&block_number)
            .map(|streams| std::mem::take(&mut streams.held).into_values().collect())
            .unwrap_or_default()
    }

    /// Updates the latest canonical block number and evicts any cached entries
    /// at or below it (they can no longer be useful).
    pub fn update_canonical(&mut self, block_number: BlockNumber) {
        self.latest_canonical = Some(block_number);
        self.entries.retain(|&bn, _| bn > block_number);
    }

    /// Returns the number of distinct block numbers with cached flashblocks.
    pub fn len(&self) -> usize {
        self.entries.values().filter(|streams| !streams.held.is_empty()).count()
    }

    /// Returns `true` when the cache holds no flashblocks.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the total number of individual flashblocks cached across all
    /// block numbers.
    pub fn total_flashblocks(&self) -> usize {
        self.entries.values().map(|streams| streams.held.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use alloy_rpc_types_engine::PayloadId;

    use super::*;
    use crate::payload::{ExecutionPayloadFlashblockDeltaV1, Metadata};

    fn make_flashblock(block_number: u64, index: u64) -> FlashBlock {
        FlashBlock {
            payload_id: PayloadId::default(),
            index,
            base: None,
            diff: ExecutionPayloadFlashblockDeltaV1::default(),
            metadata: Metadata {
                block_number,
                new_account_balances: Default::default(),
                receipts: Default::default(),
                inclusion_fee: None,
                sealed: false,
            },
        }
    }

    #[test]
    fn insert_and_drain() {
        let mut cache = FlashblockCache::new(10);

        assert!(cache.insert(make_flashblock(11, 0)));
        assert!(cache.insert(make_flashblock(11, 1)));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_flashblocks(), 2);

        let drained = cache.drain(11);
        assert_eq!(drained.len(), 2);
        // Should be sorted by index
        assert_eq!(drained[0].index, 0);
        assert_eq!(drained[1].index, 1);
        assert!(cache.is_empty());
    }

    #[test]
    fn a_new_stream_replaces_the_held_stream() {
        let mut cache = FlashblockCache::new(10);
        let of_stream = |payload_id: u8, index| FlashBlock {
            payload_id: PayloadId::new([payload_id; 8]),
            ..make_flashblock(11, index)
        };

        assert!(cache.insert(of_stream(1, 0)));
        assert!(cache.insert(of_stream(1, 1)));
        assert!(cache.insert(of_stream(2, 0)));
        // The replaced stream is closed, and its flashblocks are never held again.
        assert_eq!(cache.observe(&of_stream(1, 2)), StreamState::Closed);
        assert!(!cache.insert(of_stream(1, 0)));

        let drained: Vec<_> = cache
            .drain(11)
            .into_iter()
            .map(|flashblock| (flashblock.payload_id, flashblock.index))
            .collect();
        assert_eq!(drained, vec![(PayloadId::new([2; 8]), 0)]);
    }

    #[test]
    fn a_new_stream_closes_the_streams_of_the_later_blocks() {
        let mut cache = FlashblockCache::new(10);
        let of_stream = |block_number, payload_id: u8, index| FlashBlock {
            payload_id: PayloadId::new([payload_id; 8]),
            ..make_flashblock(block_number, index)
        };

        assert_eq!(cache.observe(&of_stream(12, 1, 0)), StreamState::Open);
        assert!(cache.insert(of_stream(13, 1, 0)));
        // Block 11 starts again. The builder built the streams of blocks 12 and 13 on the old one.
        assert_eq!(cache.observe(&of_stream(11, 2, 0)), StreamState::Open);
        assert_eq!(cache.observe(&of_stream(12, 1, 1)), StreamState::Closed);
        assert!(cache.drain(13).is_empty());
        // A stream of block 12 on the new block 11 is open.
        assert_eq!(cache.observe(&of_stream(12, 3, 0)), StreamState::Open);
    }

    #[test]
    fn drain_empty() {
        let mut cache = FlashblockCache::new(0);
        let drained = cache.drain(42);
        assert!(drained.is_empty());
    }

    #[test]
    fn rejects_beyond_cache_limit() {
        let mut cache = FlashblockCache::new(10);

        // Block 16 is the last cacheable block (10 + 5 + 1)
        assert!(cache.insert(make_flashblock(16, 0)));
        // Block 17 exceeds the limit
        assert!(!cache.insert(make_flashblock(17, 0)));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn update_canonical_evicts_old_entries() {
        let mut cache = FlashblockCache::new(10);

        assert!(cache.insert(make_flashblock(11, 0)));
        assert!(cache.insert(make_flashblock(12, 0)));
        assert!(cache.insert(make_flashblock(13, 0)));
        assert_eq!(cache.len(), 3);

        // Advancing canonical to 12 should evict blocks 11 and 12
        cache.update_canonical(12);
        assert_eq!(cache.len(), 1);
        assert!(cache.drain(11).is_empty());
        assert!(cache.drain(12).is_empty());
        assert_eq!(cache.drain(13).len(), 1);
    }

    #[test]
    fn not_cacheable_without_canonical() {
        let mut cache = FlashblockCache { entries: HashMap::new(), latest_canonical: None };
        assert!(!cache.is_cacheable(1));
        assert!(!cache.insert(make_flashblock(1, 0)));
    }

    #[test]
    fn duplicate_index_keeps_latest() {
        let mut cache = FlashblockCache::new(10);

        let mut fb_old = make_flashblock(11, 0);
        fb_old.diff.state_root = alloy_primitives::B256::ZERO;
        let mut fb_new = make_flashblock(11, 0);
        fb_new.diff.state_root = alloy_primitives::B256::with_last_byte(1);

        assert!(cache.insert(fb_old));
        assert!(cache.insert(fb_new.clone()));
        assert_eq!(cache.total_flashblocks(), 1);

        let drained = cache.drain(11);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].diff.state_root, fb_new.diff.state_root);
    }

    #[test]
    fn multiple_flashblocks_same_block() {
        let mut cache = FlashblockCache::new(10);

        assert!(cache.insert(make_flashblock(11, 0)));
        assert!(cache.insert(make_flashblock(11, 1)));
        assert!(cache.insert(make_flashblock(11, 2)));
        assert_eq!(cache.total_flashblocks(), 3);
        assert_eq!(cache.len(), 1);

        let drained = cache.drain(11);
        assert_eq!(drained.len(), 3);
        assert_eq!(drained[0].index, 0);
        assert_eq!(drained[1].index, 1);
        assert_eq!(drained[2].index, 2);
    }
}
