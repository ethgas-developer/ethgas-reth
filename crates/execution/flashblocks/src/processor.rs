//! Flashblocks state processor.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_consensus::{
    Header, Sealable, TxEnvelope, TxReceipt,
    transaction::{Recovered, SignerRecoverable, TransactionMeta},
};
use alloy_hardforks::EthereumHardforks;
use alloy_network::TransactionResponse;
use alloy_primitives::{Address, B256, BlockNumber, map::foldhash::HashMap};
use alloy_rpc_types::TransactionTrait;
use alloy_rpc_types_eth::Log;
use arc_swap::ArcSwapOption;
use evm2::{block::BundleSource, interpreter::Word};
use rayon::prelude::*;
use reth_chainspec::{ChainSpec, ChainSpecProvider, EthChainSpec};
use reth_ethereum_primitives::{Block, TransactionSigned};
use reth_evm::{
    BlockExecutionError, BlockExecutor, BlockExecutorFactory, ConfigureEvm, NextBlockEnvAttributes,
    database::StateProviderDatabase,
};
use reth_evm_ethereum::{EthBlockExecutionCtx, EthEvmConfig};
use reth_primitives_traits::RecoveredBlock;
use reth_provider::{BlockReaderIdExt, StateProvider, StateProviderFactory};
use reth_rpc_convert::transaction::ConvertReceiptInput;
use reth_rpc_eth_types::receipt::build_receipt;
use tokio::sync::{Mutex, broadcast::Sender, mpsc::UnboundedReceiver};
use tracing::{debug, error, warn};

use crate::{
    block_assembler::BlockAssembler,
    cache::{FlashblockCache, StreamState},
    error::{ExecutionError, ProtocolError, ProviderError, StateProcessorError},
    metrics::Metrics,
    payload::FlashBlock,
    pending_blocks::{PendingBlocks, PendingBlocksBuilder},
    validation::{
        CanonicalBlockOracle, CanonicalBlockReconciler, CanonicalMismatch,
        FlashblockSequenceValidator, ReconciliationStrategy, ReorgDetectionResult, ReorgDetector,
        SequenceValidationResult,
    },
};

/// Messages consumed by the state processor.
#[derive(Debug, Clone)]
pub enum StateUpdate {
    /// New canonical block to reconcile against pending state.
    Canonical(RecoveredBlock<Block>),
    /// Incoming flashblock payload to extend pending state.
    Flashblock(FlashBlock),
}

/// Processes flashblocks and canonical blocks to keep pending state updated.
#[derive(Debug, Clone)]
pub struct StateProcessor<Client> {
    rx: Arc<Mutex<UnboundedReceiver<StateUpdate>>>,
    pending_blocks: Arc<ArcSwapOption<PendingBlocks>>,
    max_depth: u64,
    client: Client,
    chain_spec: Arc<ChainSpec>,
    sender: Sender<Arc<PendingBlocks>>,
    cache: Arc<Mutex<FlashblockCache>>,
    last_canonical_block: Arc<AtomicU64>,
    metrics: Metrics,
}

impl<Client> StateProcessor<Client>
where
    Client: StateProviderFactory
        + ChainSpecProvider<ChainSpec: EthChainSpec<Header = Header> + EthereumHardforks>
        + BlockReaderIdExt<Header = Header>
        + Clone
        + 'static,
{
    /// Creates a new state processor wired to the provided channels and state.
    pub fn new(
        client: Client,
        pending_blocks: Arc<ArcSwapOption<PendingBlocks>>,
        max_depth: u64,
        rx: Arc<Mutex<UnboundedReceiver<StateUpdate>>>,
        chain_spec: Arc<ChainSpec>,
        sender: Sender<Arc<PendingBlocks>>,
        last_canonical_block: Arc<AtomicU64>,
    ) -> Self {
        let cache = client
            .best_block_number()
            .map_or_else(|_| FlashblockCache::new(0), FlashblockCache::new);

        Self {
            pending_blocks,
            client,
            max_depth,
            rx,
            chain_spec,
            sender,
            cache: Arc::new(Mutex::new(cache)),
            last_canonical_block,
            metrics: Metrics::default(),
        }
    }

    /// Processes updates from the queue until the channel closes.
    pub async fn start(&self) {
        while let Some(update) = self.rx.lock().await.recv().await {
            let prev_pending_blocks = self.load_pending_or_drop_stale();

            match update {
                StateUpdate::Canonical(block) => {
                    debug!(message = "processing canonical block", block_number = block.number);
                    match self.process_canonical_block(prev_pending_blocks, &block) {
                        Ok(new_pending_blocks) => {
                            let new_pending_blocks = self.publishable(new_pending_blocks);
                            self.record_pending_snapshot(new_pending_blocks.as_deref());
                            self.pending_blocks.swap(new_pending_blocks);
                        }
                        Err(e) => {
                            error!(message = "could not process canonical block", error = %e);
                        }
                    }
                    self.cache.lock().await.update_canonical(block.number);
                }
                StateUpdate::Flashblock(flashblock) => {
                    debug!(
                        message = "processing flashblock",
                        block_number = flashblock.metadata.block_number,
                        flashblock_index = flashblock.index
                    );
                    self.apply_flashblock(prev_pending_blocks, flashblock).await;
                }
            }

            // A canonical notification lost to broadcast lag never arrives, so every update
            // looks for a held stream whose parent the node has now.
            self.replay_held().await;
        }
    }

    /// Runs each held stream whose declared parent the node has, in block order.
    async fn replay_held(&self) {
        let held = self.cache.lock().await.held_parents();
        for (block_number, parent_hash) in held {
            if !self.has_block(parent_hash, block_number.saturating_sub(1)) {
                continue;
            }
            let cached = self.cache.lock().await.drain(block_number);
            debug!(
                message = "replaying cached flashblocks on their parent",
                block_number,
                parent_hash = %parent_hash,
                cached_count = cached.len(),
            );
            for flashblock in cached {
                let prev_pending_blocks = self.load_pending_or_drop_stale();
                self.apply_flashblock(prev_pending_blocks, flashblock).await;
            }
        }
    }

    /// Whether the node has the block `hash` at height `number`. Only canonical blocks count.
    fn has_block(&self, hash: B256, number: BlockNumber) -> bool {
        match self.client.header(hash) {
            Ok(header) => header.is_some_and(|header| header.number == number),
            Err(e) => {
                warn!(message = "could not read a block header", block_hash = %hash, error = %e);
                false
            }
        }
    }

    /// Publishes the pending snapshot gauges; zero means no snapshot.
    fn record_pending_snapshot(&self, pending: Option<&PendingBlocks>) {
        let (height, index) =
            pending.map_or((0, 0), |pb| (pb.latest_block_number(), pb.latest_flashblock_index()));

        self.metrics.pending_snapshot_height.set(height as f64);
        self.metrics.pending_snapshot_fb_index.set(index as f64);
    }

    /// `None` means unknown, and every caller then leaves pending state alone rather than
    /// dropping a snapshot that may well be current. This is the only place that decides that.
    fn canonical_tip(&self) -> Option<BlockNumber> {
        match self.client.best_block_number() {
            Ok(best) => Some(best),
            Err(e) => {
                warn!(message = "could not read canonical tip, leaving pending state alone", error = %e);
                None
            }
        }
    }

    /// Neither height alone is the chain's: the queue is FIFO so a queued entry can trail the
    /// node, and the canonical stream survives lag by skipping notifications so the last one seen
    /// can trail it too. The greater of the two keeps every guard anchored to the real chain.
    fn effective_canonical_number(&self, notified: BlockNumber) -> BlockNumber {
        self.canonical_tip().map_or(notified, |best| notified.max(best))
    }

    /// Whether the flashblock's block is already canonical.
    ///
    /// Applying a superseded flashblock fails sequence validation and clears the healthy
    /// snapshot built for a later block.
    fn is_superseded(&self, flashblock: &FlashBlock) -> bool {
        let canonical =
            self.effective_canonical_number(self.last_canonical_block.load(Ordering::Relaxed));
        flashblock.metadata.block_number <= canonical
    }

    /// Measured from the earliest pending block, which is the bound
    /// [`CanonicalBlockReconciler`] applies, so the two cannot disagree about which snapshots
    /// survive. The anchor is the block below that, so it may sit `max_depth + 1` behind `best`.
    fn is_anchored_near(&self, pending_blocks: &PendingBlocks, best: BlockNumber) -> bool {
        best.saturating_sub(pending_blocks.earliest_block_number()) <= self.max_depth
    }

    /// Usable means anchored near the tip and still extending past it. Heights only: detecting
    /// that the anchor itself was reorged out means comparing hashes against canonical history,
    /// which belongs in payload validation, not in a staleness check on published state.
    fn extends_canonical_tip(&self, pending_blocks: &PendingBlocks) -> bool {
        let Some(best) = self.canonical_tip() else { return true };

        if !self.is_anchored_near(pending_blocks, best) {
            debug!(
                message = "pending snapshot anchored too far behind canonical tip, dropping",
                canonical_tip = best,
                earliest_pending_block = pending_blocks.earliest_block_number(),
                max_depth = self.max_depth,
            );
            return false;
        }

        if pending_blocks.latest_block_number() <= best {
            debug!(
                message = "pending snapshot no longer extends canonical tip, dropping",
                canonical_tip = best,
                latest_pending_block = pending_blocks.latest_block_number(),
            );
            return false;
        }

        true
    }

    /// Every build path funnels through here, so this is the one place that enforces the
    /// invariant: pending state either tracks flashblocks on the node's current canonical tip, or
    /// it is absent. Recovery is then automatic — the next tip-rooted flashblock rebuilds.
    fn publishable(&self, new: Option<Arc<PendingBlocks>>) -> Option<Arc<PendingBlocks>> {
        let candidate = new?;
        if self.extends_canonical_tip(&candidate) {
            return Some(candidate);
        }
        self.metrics.pending_drop_stale.increment(1);
        None
    }

    /// Drops the published snapshot first when it is stranded too far behind the tip.
    ///
    /// [`FlashblocksState`] drops stranded snapshots as notifications arrive; this covers the
    /// advances that path did not report. A snapshot that merely stopped extending the tip is
    /// left for [`Self::process_canonical_block`], so its catch-up path keeps reporting.
    fn load_pending_or_drop_stale(&self) -> Option<Arc<PendingBlocks>> {
        let pending_blocks = self.pending_blocks.load_full()?;

        let Some(best) = self.canonical_tip() else { return Some(pending_blocks) };
        if self.is_anchored_near(&pending_blocks, best) {
            return Some(pending_blocks);
        }

        debug!(
            message = "pending snapshot anchored too far behind canonical tip, dropping",
            canonical_tip = best,
            earliest_pending_block = pending_blocks.earliest_block_number(),
            latest_pending_block = pending_blocks.latest_block_number(),
            max_depth = self.max_depth,
        );
        self.metrics.pending_drop_stale.increment(1);
        self.record_pending_snapshot(None);
        self.pending_blocks.store(None);

        None
    }

    async fn apply_flashblock(
        &self,
        prev_pending_blocks: Option<Arc<PendingBlocks>>,
        flashblock: FlashBlock,
    ) {
        if self.is_superseded(&flashblock) {
            debug!(
                message = "skipping flashblock for an already canonical block",
                block_number = flashblock.metadata.block_number,
                flashblock_index = flashblock.index,
            );
            self.metrics.flashblock_superseded.increment(1);
            return;
        }

        if self.cache.lock().await.observe(&flashblock) == StreamState::Closed {
            debug!(
                message = "ignoring a flashblock of a closed stream",
                block_number = flashblock.metadata.block_number,
                flashblock_index = flashblock.index,
                payload_id = %flashblock.payload_id,
            );
            self.metrics.unexpected_block_order.increment(1);
            return;
        }

        let started = Instant::now();
        let result = self.process_flashblock(prev_pending_blocks.clone(), &flashblock);
        self.metrics.block_processing_duration.record(started.elapsed().as_secs_f64());

        match result {
            Ok(new_pending_blocks) => {
                let new_pending_blocks = self.publishable(new_pending_blocks);
                // A duplicate flashblock leaves the snapshot as it was. Sending it again would
                // stream its transactions and logs to every subscriber a second time.
                let unchanged = prev_pending_blocks
                    .as_ref()
                    .zip(new_pending_blocks.as_ref())
                    .is_some_and(|(prev, new)| Arc::ptr_eq(prev, new));
                if let Some(ref pb) = new_pending_blocks &&
                    !unchanged
                {
                    _ = self.sender.send(Arc::clone(pb));
                }
                self.record_pending_snapshot(new_pending_blocks.as_deref());
                self.pending_blocks.swap(new_pending_blocks);
            }
            Err(e) => match e {
                StateProcessorError::Provider(ProviderError::MissingCanonicalHeader { .. }) => {
                    // The builder builds on a block that the node does not have, so the pending
                    // state is not the chain that the builder extends.
                    if prev_pending_blocks.is_some() {
                        self.metrics.unexpected_block_order.increment(1);
                        warn!(
                            message = "a flashblock builds on a block that the node does not have, dropping pending state",
                            block_number = flashblock.metadata.block_number,
                            flashblock_index = flashblock.index,
                        );
                        self.record_pending_snapshot(None);
                        self.pending_blocks.store(None);
                    }
                    if self.cache.lock().await.insert(flashblock) {
                        debug!(message = "cached flashblock pending canonical block", error = %e);
                    }
                }
                StateProcessorError::MissingFirstFlashblock => {
                    // Held only behind the cached flashblocks of its own stream.
                    self.cache.lock().await.insert(flashblock);
                }
                _ => {
                    self.metrics.block_processing_error.increment(1);
                    error!(message = "could not process Flashblock", error = %e);
                }
            },
        }
    }

    fn process_canonical_block(
        &self,
        prev_pending_blocks: Option<Arc<PendingBlocks>>,
        block: &RecoveredBlock<Block>,
    ) -> crate::error::Result<Option<Arc<PendingBlocks>>> {
        let pending_blocks = match &prev_pending_blocks {
            Some(pb) => pb,
            None => {
                debug!(message = "no pending state to update with canonical block, skipping");
                return Ok(None);
            }
        };

        let mut flashblocks = pending_blocks.get_flashblocks();

        // Check for reorg by comparing transaction sets
        let tracked_txn_hashes: Vec<_> = pending_blocks
            .get_transactions_for_block(block.number)
            .map(|tx| tx.tx_hash())
            .collect();
        let block_txn_hashes: Vec<B256> =
            block.body().transactions().map(|tx| *tx.tx_hash()).collect();

        let reorg_result = ReorgDetector::detect(&tracked_txn_hashes, &block_txn_hashes);
        // Before the strategy, which discards the verdict once canonical catches up.
        self.compare_with_canonical(pending_blocks, &flashblocks, block, &reorg_result);
        // Anything short of an exact match must rebuild from canonical.
        let requires_rebuild = reorg_result.requires_rebuild();

        // Reorg detection compares against the block we were notified about, but reconciliation
        // must use the node's real canonical height, or a lagging queue hides that pending has
        // drifted away from the tip.
        let canonical_number = self.effective_canonical_number(block.number);
        if pending_blocks.latest_block_number() > canonical_number &&
            !self.extends_canonical(pending_blocks, block, canonical_number)
        {
            self.metrics.pending_clear_reorg.increment(1);
            warn!(
                message = "the pending block above the canonical tip declares another parent, dropping pending state",
                canonical_block = canonical_number,
                declared_parent = ?pending_blocks.declared_parent(canonical_number + 1),
            );
            return Ok(None);
        }

        let strategy = CanonicalBlockReconciler::reconcile(
            Some(pending_blocks.earliest_block_number()),
            Some(pending_blocks.latest_block_number()),
            canonical_number,
            self.max_depth,
            requires_rebuild,
        );

        match strategy {
            ReconciliationStrategy::CatchUp => {
                debug!(
                    message = "pending snapshot cleared because canonical caught up",
                    latest_pending_block = pending_blocks.latest_block_number(),
                    canonical_block = block.number,
                );
                self.metrics.pending_clear_catchup.increment(1);
                Ok(None)
            }
            ReconciliationStrategy::HandleReorg => {
                match reorg_result {
                    ReorgDetectionResult::CanonicalExtendsTracked {
                        tracked_count,
                        canonical_count,
                    } => {
                        self.metrics.pending_rebase_canonical_extended.increment(1);
                        debug!(
                            message = "canonical extended the tracked transactions, rebasing pending onto it",
                            canonical_block = block.number,
                            tracked_count,
                            canonical_count,
                        );
                    }
                    ReorgDetectionResult::Untracked { canonical_count } => {
                        self.metrics.pending_rebase_untracked.increment(1);
                        debug!(
                            message = "no transactions tracked for the canonical block, rebasing pending onto it",
                            canonical_block = block.number,
                            canonical_count,
                        );
                    }
                    _ => {
                        self.metrics.pending_clear_reorg.increment(1);
                        warn!(
                            message = "reorg detected, recomputing pending flashblocks going ahead of reorg",
                            tracked_txn_hashes = ?tracked_txn_hashes,
                            block_txn_hashes = ?block_txn_hashes,
                        );
                    }
                }

                // The previous bundle is dropped, not reused: its post-values for this block
                // would shadow the canonical state being rebased onto. Retain against the real
                // tip, since re-executing an already canonical range cannot publish.
                flashblocks
                    .retain(|flashblock| flashblock.metadata.block_number > canonical_number);
                self.build_pending_state(None, &flashblocks)
            }
            ReconciliationStrategy::DepthLimitExceeded { depth, max_depth } => {
                debug!(
                    message = "pending blocks depth exceeds max depth, resetting pending blocks",
                    pending_blocks_depth = depth,
                    max_depth = max_depth,
                );

                flashblocks
                    .retain(|flashblock| flashblock.metadata.block_number > canonical_number);
                self.build_pending_state(None, &flashblocks)
            }
            ReconciliationStrategy::Continue => {
                debug!(
                    message = "canonical block behind latest pending block, continuing with existing pending state",
                    latest_pending_block = pending_blocks.latest_block_number(),
                    earliest_pending_block = pending_blocks.earliest_block_number(),
                    canonical_block = block.number,
                    pending_txns_for_block = ?tracked_txn_hashes.len(),
                    canonical_txns_for_block = ?block_txn_hashes.len(),
                );
                // If no reorg, we can continue building on top of the existing pending state
                // NOTE: We do not retain specific flashblocks here to avoid losing track of our
                // "earliest" pending block number
                self.build_pending_state(prev_pending_blocks, &flashblocks)
            }
            ReconciliationStrategy::NoPendingState => {
                // This case is already handled above, but included for completeness
                debug!(message = "no pending state to update with canonical block, skipping");
                Ok(None)
            }
        }
    }

    /// Whether the pending block above the canonical tip at `canonical_number` declares that tip as
    /// its parent. Pending blocks on another block can never become canonical. When the node cannot
    /// read the tip's hash, the reconciliation decides alone.
    fn extends_canonical(
        &self,
        pending_blocks: &PendingBlocks,
        block: &RecoveredBlock<Block>,
        canonical_number: BlockNumber,
    ) -> bool {
        let canonical_hash = if canonical_number == block.number {
            block.hash()
        } else {
            match self.client.block_hash(canonical_number) {
                Ok(Some(hash)) => hash,
                Ok(None) => return true,
                Err(e) => {
                    warn!(message = "could not read the canonical tip's hash", error = %e);
                    return true;
                }
            }
        };
        pending_blocks.declared_parent(canonical_number + 1) == Some(canonical_hash)
    }

    /// Counts and logs every check on which the header pending assembled for `block` fails
    /// against it. Diagnostics only: pending state is reconciled as before.
    fn compare_with_canonical(
        &self,
        pending_blocks: &PendingBlocks,
        flashblocks: &[FlashBlock],
        block: &RecoveredBlock<Block>,
        reorg_result: &ReorgDetectionResult,
    ) {
        let Some(pending_header) = pending_blocks.header_for_block(block.number) else { return };
        // The block's latest flashblock decides where its requests hash came from.
        let requests_from_producer = flashblocks
            .iter()
            .rev()
            .find(|flashblock| flashblock.metadata.block_number == block.number)
            .is_some_and(|flashblock| flashblock.diff.requests.is_some());

        for mismatch in CanonicalBlockOracle::compare(
            pending_header,
            block.header(),
            requests_from_producer,
            reorg_result,
        ) {
            let counter = match mismatch {
                CanonicalMismatch::WithdrawalsRoot => {
                    &self.metrics.pending_withdrawals_root_mismatch
                }
                CanonicalMismatch::RequestsHash => &self.metrics.pending_requests_hash_mismatch,
                CanonicalMismatch::SlotNumber => &self.metrics.pending_slot_number_mismatch,
                CanonicalMismatch::TransactionPrefix => &self.metrics.pending_tx_prefix_violation,
            };
            counter.increment(1);
            warn!(
                message = "pending block disagrees with the canonical block",
                block_number = block.number,
                ?mismatch,
            );
        }
    }

    fn process_flashblock(
        &self,
        prev_pending_blocks: Option<Arc<PendingBlocks>>,
        flashblock: &FlashBlock,
    ) -> crate::error::Result<Option<Arc<PendingBlocks>>> {
        let pending_blocks = match &prev_pending_blocks {
            Some(pb) => pb,
            None => {
                if flashblock.index == 0 {
                    return self.start_stream(None, flashblock);
                }

                return Err(StateProcessorError::MissingFirstFlashblock);
            }
        };

        let latest_block_number = pending_blocks.latest_block_number();
        if flashblock.metadata.sealed && flashblock.metadata.block_number < latest_block_number {
            // The next block already executes without this block's seal transactions.
            self.metrics.unexpected_block_order.increment(1);
            warn!(
                message = "ignoring a seal flashblock that came after the next block started",
                block_number = flashblock.metadata.block_number,
                latest_pending_block = latest_block_number,
            );
            return Ok(prev_pending_blocks);
        }
        if flashblock.metadata.block_number == latest_block_number &&
            flashblock.payload_id == pending_blocks.payload_id() &&
            pending_blocks.is_sealed(latest_block_number)
        {
            // The seal flashblock is the last flashblock of its stream.
            self.metrics.unexpected_block_order.increment(1);
            warn!(
                message = "ignoring a flashblock that came after the seal flashblock of its stream",
                block_number = flashblock.metadata.block_number,
                flashblock_index = flashblock.index,
            );
            return Ok(prev_pending_blocks);
        }

        let validation_result = FlashblockSequenceValidator::validate(
            pending_blocks.latest_block_number(),
            pending_blocks.latest_flashblock_index(),
            pending_blocks.payload_id(),
            flashblock.metadata.block_number,
            flashblock.index,
            flashblock.payload_id,
        );

        match validation_result {
            SequenceValidationResult::NextInSequence => {
                let mut flashblocks = pending_blocks.get_flashblocks();
                flashblocks.push(flashblock.clone());
                self.build_pending_state(prev_pending_blocks, &flashblocks)
            }
            SequenceValidationResult::FirstOfNextBlock => {
                // Indices are contiguous, so the last one is the count minus one.
                self.metrics
                    .flashblocks_in_block
                    .record(pending_blocks.latest_flashblock_index() as f64 + 1.0);
                self.start_stream(prev_pending_blocks, flashblock)
            }
            SequenceValidationResult::NewPayloadForCurrentBlock => {
                debug!(
                    message = "new payload for the current block, rebuilding from its base",
                    block_number = flashblock.metadata.block_number,
                    payload_id = %flashblock.payload_id,
                );
                self.start_stream(prev_pending_blocks, flashblock)
            }
            SequenceValidationResult::OtherPayloadForCurrentBlock => {
                // The cache ignores the flashblocks of replaced payloads, so this payload is
                // newer than the one the node holds, and the node lacks its base.
                self.metrics.unexpected_block_order.increment(1);
                error!(
                    message = "Received a later Flashblock of another payload for the current block, zeroing Flashblocks until we receive a base Flashblock",
                    curr_block = %pending_blocks.latest_block_number(),
                    flashblock_index = %flashblock.index,
                    payload_id = %flashblock.payload_id,
                );
                Ok(None)
            }
            SequenceValidationResult::Duplicate => {
                // We have received a duplicate flashblock for the current block
                self.metrics.unexpected_block_order.increment(1);
                warn!(
                    message = "Received duplicate Flashblock for current block, ignoring",
                    curr_block = %pending_blocks.latest_block_number(),
                    flashblock_index = %flashblock.index,
                );
                Ok(prev_pending_blocks)
            }
            SequenceValidationResult::InvalidNewBlockIndex { index: 0, .. } => {
                // A new stream of an earlier pending block, or of a block after a gap.
                self.start_stream(prev_pending_blocks, flashblock)
            }
            SequenceValidationResult::InvalidNewBlockIndex { block_number, index: _ } => {
                // We have received a non-zero flashblock for a new block

                self.metrics.unexpected_block_order.increment(1);
                error!(
                    message = "Received non-zero index Flashblock for new block, zeroing Flashblocks until we receive a base Flashblock",
                    curr_block = %pending_blocks.latest_block_number(),
                    new_block = %block_number,
                );
                Ok(None)
            }
            SequenceValidationResult::NonSequentialGap { expected: _, actual: _ } => {
                // We have received a non-sequential Flashblock for the current block

                self.metrics.unexpected_block_order.increment(1);
                error!(
                    message = "Received non-sequential Flashblock for current block, zeroing Flashblocks until we receive a base Flashblock",
                    curr_block = %pending_blocks.latest_block_number(),
                    new_block = %flashblock.metadata.block_number,
                );
                Ok(None)
            }
        }
    }

    /// Starts the stream that `flashblock`, an index 0, opens, on the parent block that it
    /// declares. In this order: the pending block that the builder sealed with that hash; that
    /// block, when the node has it; the pending block at that height without a seal flashblock,
    /// whose hash the node cannot check. Any other parent is a block that the node does not have,
    /// and the stream waits for it in the cache.
    fn start_stream(
        &self,
        prev_pending_blocks: Option<Arc<PendingBlocks>>,
        flashblock: &FlashBlock,
    ) -> crate::error::Result<Option<Arc<PendingBlocks>>> {
        let parent_number = flashblock
            .metadata
            .block_number
            .checked_sub(1)
            .ok_or(ProtocolError::GenesisFlashblock)?;
        let parent_hash = flashblock.base.as_ref().ok_or(ProtocolError::MissingBase)?.parent_hash;
        let pending_parent = prev_pending_blocks
            .as_ref()
            .filter(|pending_blocks| pending_blocks.header_for_block(parent_number).is_some());

        if let Some(pending_blocks) = pending_parent &&
            pending_blocks.sealed_hash(parent_number) == Some(parent_hash)
        {
            return self.build_on_pending(pending_blocks, flashblock);
        }
        if self.has_block(parent_hash, parent_number) {
            return self.build_pending_state(None, &vec![flashblock.clone()]);
        }
        if let Some(pending_blocks) = pending_parent &&
            !pending_blocks.is_sealed(parent_number)
        {
            return self.build_on_pending(pending_blocks, flashblock);
        }
        Err(ProviderError::MissingCanonicalHeader { block_number: parent_number }.into())
    }

    /// Runs `flashblock`, an index 0, on the pending blocks below its block. A stream of the block
    /// after the latest one extends the previous snapshot. Any other stream replaces pending
    /// blocks whose writes the previous bundle holds, so the blocks below it run again from the
    /// anchor.
    fn build_on_pending(
        &self,
        pending_blocks: &Arc<PendingBlocks>,
        flashblock: &FlashBlock,
    ) -> crate::error::Result<Option<Arc<PendingBlocks>>> {
        let block_number = flashblock.metadata.block_number;
        let mut flashblocks: Vec<FlashBlock> = pending_blocks
            .get_flashblocks()
            .into_iter()
            .filter(|pending| pending.metadata.block_number < block_number)
            .collect();
        flashblocks.push(flashblock.clone());
        let extends = block_number == pending_blocks.latest_block_number() + 1;
        self.build_pending_state(extends.then(|| Arc::clone(pending_blocks)), &flashblocks)
    }

    /// Recovers every sender before execution, in parallel: the ECDSA work is the costly part of
    /// a rebuild, and no recovery depends on the transactions before it. A sender the previous
    /// snapshot knows is reused.
    fn recover_senders(
        transactions: &[TransactionSigned],
        cached: impl Fn(&B256) -> Option<Address> + Sync,
    ) -> crate::error::Result<Vec<Address>> {
        transactions
            .par_iter()
            .map(|transaction| match cached(transaction.tx_hash()) {
                Some(sender) => Ok(sender),
                None => Ok(transaction.recover_signer()?),
            })
            .collect()
    }

    fn build_pending_state(
        &self,
        prev_pending_blocks: Option<Arc<PendingBlocks>>,
        flashblocks: &Vec<FlashBlock>,
    ) -> crate::error::Result<Option<Arc<PendingBlocks>>> {
        let mut flashblocks_per_block = BTreeMap::<BlockNumber, Vec<FlashBlock>>::new();
        for flashblock in flashblocks {
            flashblocks_per_block
                .entry(flashblock.metadata.block_number)
                .or_default()
                .push(flashblock.clone());
        }

        // Every build path filters its flashblocks first; an emptied list publishes nothing.
        let (Some((&earliest_block_number, earliest_flashblocks)), Some(&latest_block_number)) =
            (flashblocks_per_block.iter().next(), flashblocks_per_block.keys().next_back())
        else {
            return Ok(None);
        };
        let canonical_block =
            earliest_block_number.checked_sub(1).ok_or(ProtocolError::GenesisFlashblock)?;
        // The anchor is the parent that the earliest block declares, at the height below it. A
        // block at that height with another hash is not that parent.
        let anchor_hash = earliest_flashblocks
            .first()
            .ok_or(ProtocolError::EmptyFlashblocks)?
            .base
            .as_ref()
            .ok_or(ProtocolError::MissingBase)?
            .parent_hash;
        let mut last_block_header = self
            .client
            .header(anchor_hash)
            .map_err(|e| ProviderError::StateProvider(e.to_string()))?
            .filter(|header| header.number == canonical_block)
            .ok_or(ProviderError::MissingCanonicalHeader { block_number: canonical_block })?;

        let anchor = last_block_header.clone().seal_slow();

        let evm_config = EthEvmConfig::ethereum(self.chain_spec.clone());

        let state_provider = self
            .client
            .state_by_block_hash(anchor_hash)
            .map_err(|e| ProviderError::StateProvider(e.to_string()))?
            .into_evm_state_provider();
        let mut pending_blocks_builder = PendingBlocksBuilder::new();

        // State changes since the anchor: the previous snapshot's, extended by each block as it
        // executes. Every block executes on top of it.
        let mut bundle = prev_pending_blocks
            .as_ref()
            .map(|pending_blocks| pending_blocks.get_bundle_state())
            .unwrap_or_default();

        let mut sender_recovery = Duration::ZERO;
        let mut pending_parent_hashes = Vec::new();

        for (block_number, flashblocks) in flashblocks_per_block {
            let base = flashblocks
                .first()
                .ok_or(ProtocolError::EmptyFlashblocks)?
                .base
                .clone()
                .ok_or(ProtocolError::MissingBase)?;

            let receipt_by_hash = flashblocks
                .iter()
                .map(|flashblock| flashblock.metadata.receipts.clone())
                .fold(HashMap::default(), |mut acc, receipts| {
                    acc.extend(receipts);
                    acc
                });

            let updated_balances = flashblocks
                .iter()
                .map(|flashblock| flashblock.metadata.new_account_balances.clone())
                .fold(HashMap::default(), |mut acc, balances| {
                    acc.extend(balances);
                    acc
                });

            let assembled = BlockAssembler::assemble(self.chain_spec.as_ref(), &flashblocks)?;
            let block = assembled.block;
            let header = assembled.header;

            pending_blocks_builder.with_flashblocks(flashblocks.clone());
            pending_blocks_builder.with_header(header.clone());

            let block_env_attributes = NextBlockEnvAttributes {
                timestamp: base.timestamp,
                suggested_fee_recipient: base.fee_recipient,
                prev_randao: base.prev_randao,
                gas_limit: base.gas_limit,
                parent_beacon_block_root: Some(base.parent_beacon_block_root),
                withdrawals: None,
                extra_data: base.extra_data,
                // The header's slot, so execution and the pending header agree on it.
                slot_number: header.slot_number,
            };

            let mut evm_env = evm_config
                .next_evm_env(&last_block_header, &block_env_attributes)
                .map_err(|e| crate::error::ExecutionError::EvmEnv(e.to_string()))?;
            // The producer's base fee: its own execution used it, and the pending header shows it.
            // A base fee computed from a pending parent lacks the gas of the transactions that the
            // builder adds when it seals that parent.
            evm_env.block.basefee = base.base_fee_per_gas;
            let mut evm =
                evm_config.evm_with_env(StateProviderDatabase::new(&state_provider), evm_env);
            evm.overlay_db_mut().commit_source(&BundleSource(&bundle));
            // A cache miss falls through to the provider, which only knows canonical blocks, so
            // a pending parent is unresolvable without this. Separate from the EIP-2935 ring
            // buffer written below; both are needed.
            pending_parent_hashes.push((Word::from(base.block_number - 1), base.parent_hash));
            for (number, hash) in &pending_parent_hashes {
                evm.overlay_db_mut().insert_block_hash(number, hash);
            }

            // From the second iteration on, `last_block_header` is the header this loop assembled
            // a moment ago, whose hash matches no real block. The wire value is authoritative, and
            // is what the assembled header declares as its own parent.
            let ctx = EthBlockExecutionCtx {
                tx_count_hint: Some(block.body.transactions.len()),
                parent_hash: base.parent_hash,
                parent_beacon_block_root: block_env_attributes.parent_beacon_block_root,
                ommers: &[],
                withdrawals: block
                    .body
                    .withdrawals
                    .as_ref()
                    .map(|withdrawals| Cow::Borrowed(withdrawals.as_slice())),
                extra_data: block_env_attributes.extra_data,
                slot_number: block_env_attributes.slot_number,
            };
            let mut executor = evm_config.block_executor_factory().create_executor(evm, ctx);

            // Apply EIP-4788 (beacon root) and EIP-2935 (blockhashes) pre-execution
            // system calls so cached execution matches what the validator computes.
            executor
                .apply_pre_execution_changes()
                .map_err(|e| ExecutionError::EvmEnv(e.to_string()))?;

            let recovery_started = Instant::now();
            let senders = Self::recover_senders(&block.body.transactions, |tx_hash| {
                prev_pending_blocks.as_ref().and_then(|p| p.get_transaction_sender(tx_hash))
            })?;
            sender_recovery += recovery_started.elapsed();

            let mut gas_used = 0;
            let mut next_log_index = 0;

            for (idx, transaction) in block.body.transactions.iter().enumerate() {
                let sender = senders[idx];
                pending_blocks_builder.with_transaction_sender(*transaction.tx_hash(), sender);

                let receipt =
                    receipt_by_hash.get(transaction.tx_hash()).cloned().ok_or_else(|| {
                        crate::error::ExecutionError::TransactionFailed {
                            tx_hash: *transaction.tx_hash(),
                            sender,
                            reason: "missing receipt".to_string(),
                        }
                    })?;
                let tx_gas_used =
                    receipt.cumulative_gas_used().checked_sub(gas_used).ok_or_else(|| {
                        crate::error::ExecutionError::TransactionFailed {
                            tx_hash: *transaction.tx_hash(),
                            sender,
                            reason: "cumulative gas decreased".to_string(),
                        }
                    })?;

                let envelope =
                    Recovered::new_unchecked(transaction.clone(), sender).convert::<TxEnvelope>();

                let effective_gas_price = block
                    .base_fee_per_gas
                    .map(|base_fee| {
                        transaction.effective_tip_per_gas(base_fee).unwrap_or_default() +
                            base_fee as u128
                    })
                    .unwrap_or_else(|| transaction.max_fee_per_gas());

                let rpc_txn = alloy_rpc_types::Transaction {
                    inner: envelope,
                    block_hash: None,
                    block_number: Some(base.block_number),
                    transaction_index: Some(idx as u64),
                    effective_gas_price: Some(effective_gas_price),
                    block_timestamp: Some(base.timestamp),
                };

                pending_blocks_builder.with_transaction(rpc_txn);

                let meta = TransactionMeta {
                    tx_hash: *transaction.tx_hash(),
                    index: idx as u64,
                    // No block hash exists for a flashblock.
                    block_hash: B256::ZERO,
                    block_number: block.number,
                    base_fee: block.base_fee_per_gas,
                    excess_blob_gas: block.excess_blob_gas,
                    timestamp: block.timestamp,
                };

                let input: ConvertReceiptInput<'_, reth_ethereum_primitives::EthPrimitives> =
                    ConvertReceiptInput {
                        receipt: receipt.clone(),
                        tx: Recovered::new_unchecked(transaction, sender),
                        gas_used: tx_gas_used,
                        next_log_index,
                        meta,
                    };

                let blob_params = self.chain_spec.blob_params_at_timestamp(input.meta.timestamp);
                let eth_receipt =
                    build_receipt(input, blob_params, |receipt, next_log_index, meta| {
                        let mut log_index = next_log_index;
                        receipt
                            .map_logs(|log| {
                                let idx = log_index;
                                log_index += 1;
                                Log {
                                    inner: log,
                                    block_hash: Some(meta.block_hash),
                                    block_number: Some(meta.block_number),
                                    block_timestamp: Some(meta.timestamp),
                                    transaction_hash: Some(meta.tx_hash),
                                    transaction_index: Some(meta.index),
                                    log_index: Some(idx as u64),
                                    removed: false,
                                }
                            })
                            .into()
                    });

                pending_blocks_builder.with_receipt(*transaction.tx_hash(), eth_receipt);

                gas_used = receipt.cumulative_gas_used();
                next_log_index += receipt.logs().len();

                let mut should_execute_transaction = false;
                match &prev_pending_blocks {
                    Some(pending_blocks) => {
                        match pending_blocks.get_transaction_state(transaction.tx_hash()) {
                            Some(state) => {
                                pending_blocks_builder
                                    .with_transaction_state(*transaction.tx_hash(), state);
                            }
                            None => {
                                should_execute_transaction = true;
                            }
                        }
                    }
                    None => {
                        should_execute_transaction = true;
                    }
                }

                if should_execute_transaction {
                    let transaction_failed =
                        |e: BlockExecutionError| ExecutionError::TransactionFailed {
                            tx_hash: *transaction.tx_hash(),
                            sender,
                            reason: e.to_string(),
                        };
                    let output = executor
                        .execute_transaction_without_commit(Recovered::new_unchecked(
                            transaction,
                            sender,
                        ))
                        .map_err(transaction_failed)?;
                    let executed = output.result();
                    // Pending serves the producer's receipt beside this node's state. When the
                    // two executions disagree on the outcome, neither story is served.
                    if executed.result.status != receipt.status() {
                        self.metrics.transaction_status_mismatch.increment(1);
                        warn!(
                            message = "flashblock transaction result differs from the producer's receipt",
                            block_number = block.number,
                            tx_hash = %transaction.tx_hash(),
                            producer_success = receipt.status(),
                            producer_gas_used = tx_gas_used,
                            node_gas_used = executed.result.tx_gas_used(),
                            node_stop = ?executed.result.stop,
                            node_output_len = executed.result.output.len(),
                        );
                        return Err(ExecutionError::StatusMismatch {
                            tx_hash: *transaction.tx_hash(),
                            producer_success: receipt.status(),
                        }
                        .into());
                    }
                    pending_blocks_builder.with_transaction_state(
                        *transaction.tx_hash(),
                        executed.pending_state.clone(),
                    );
                    executor.commit_transaction(output).map_err(transaction_failed)?;
                }
            }

            for (address, balance) in updated_balances {
                pending_blocks_builder.with_account_balance(address, balance);
            }

            // A block is finished when the next block executes on it, or when its seal flashblock
            // arrives. Its end-of-block changes (the withdrawals and the post-block system calls)
            // then enter the bundle, once: a previous snapshot that finished the block holds them.
            let finished = block_number < latest_block_number ||
                flashblocks.iter().any(|flashblock| flashblock.metadata.sealed);
            let finished_before =
                prev_pending_blocks.as_ref().is_some_and(|prev| prev.is_finished(block_number));
            let state = if finished && !finished_before {
                executor.finish().map_err(|e| ExecutionError::EvmEnv(e.to_string()))?.state
            } else {
                executor.into_state()
            };
            bundle.extend(state);
            last_block_header = block.header.clone();
        }

        self.metrics.sender_recovery_duration.record(sender_recovery.as_secs_f64());

        pending_blocks_builder.with_bundle_state(bundle);
        pending_blocks_builder.with_anchor(anchor);
        Ok(Some(Arc::new(pending_blocks_builder.build()?)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use alloy_consensus::{TxEip1559, TxLegacy, TxType};
    use alloy_eips::eip2718::{Decodable2718, Encodable2718};
    use alloy_primitives::{Bytes, Signature, TxKind, U256, address, bytes};
    use reth_chainspec::{ChainSpecBuilder, MAINNET};
    use reth_ethereum_primitives::{Receipt, Transaction};
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_testing_utils::generators::{generate_key, rng, sign_tx_with_key_pair};
    use tokio::sync::{broadcast, mpsc};

    use super::*;
    use crate::{
        error::ExecutionError,
        payload::{ExecutionPayloadBaseV1, ExecutionPayloadFlashblockDeltaV1, Metadata},
    };

    /// Alice's transfer from the integration fixtures, with its known sender.
    const SIGNED_TRANSFER: Bytes = bytes!(
        "0x02f86b0180806482520894deadbeefdeadbeefdeadbeefdeadbeefdeadbeef8902b5e3af16b188000080c001a0c18767bf03c514933cfec05f2c9a354bf4e8eaafe2e4e7c86836bfc0fb62ad42a02b291b32c588337b7b45420076433157a440bb97afebb154988986527a6ef535"
    );
    const SIGNED_TRANSFER_SENDER: Address = address!("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266");

    /// A transaction whose signature recovers to nothing.
    fn unrecoverable(nonce: u64) -> TransactionSigned {
        TransactionSigned::new_unhashed(
            Transaction::Legacy(TxLegacy { nonce, ..Default::default() }),
            Signature::new(U256::ZERO, U256::ZERO, false),
        )
    }

    fn processor() -> StateProcessor<MockEthProvider> {
        processor_on(MockEthProvider::new(), MAINNET.clone())
    }

    fn processor_on(
        client: MockEthProvider,
        chain_spec: Arc<ChainSpec>,
    ) -> StateProcessor<MockEthProvider> {
        let (_updates, rx) = mpsc::unbounded_channel();
        let (sender, _) = broadcast::channel(1);
        StateProcessor::new(
            client,
            Arc::new(ArcSwapOption::empty()),
            3,
            Arc::new(Mutex::new(rx)),
            chain_spec,
            sender,
            Arc::new(AtomicU64::new(0)),
        )
    }

    /// `SLOTNUM PUSH0 SSTORE BASEFEE PUSH1 1 SSTORE STOP`. As creation code it leaves a code-less
    /// account whose storage holds the slot number (slot 0) and the base fee (slot 1) that the
    /// transaction ran at.
    const STORE_SLOT_NUMBER_AND_BASE_FEE: Bytes = bytes!("0x4b5f554860015500");

    #[test]
    fn flashblock_transactions_run_in_the_slot_and_at_the_base_fee_the_producer_sent() {
        let spec = Arc::new(ChainSpecBuilder::mainnet().amsterdam_activated().build());
        let parent =
            Header { gas_limit: 30_000_000, base_fee_per_gas: Some(1), ..Default::default() };
        let client = MockEthProvider::new().with_chain_spec(spec.as_ref().clone());
        client.add_header(parent.hash_slow(), parent.clone());

        let creation = sign_tx_with_key_pair(
            generate_key(&mut rng()),
            Transaction::Eip1559(TxEip1559 {
                chain_id: 1,
                gas_limit: 1_000_000,
                max_fee_per_gas: 10,
                to: TxKind::Create,
                input: STORE_SLOT_NUMBER_AND_BASE_FEE,
                ..Default::default()
            }),
        );
        let sender = creation.recover_signer().unwrap();
        client.add_account(sender, ExtendedAccount::new(0, U256::from(10u128.pow(18))));

        let mut receipts = HashMap::default();
        receipts.insert(
            *creation.tx_hash(),
            Receipt {
                tx_type: TxType::Eip1559,
                success: true,
                cumulative_gas_used: 1,
                logs: vec![],
            },
        );
        let flashblock = FlashBlock {
            base: Some(ExecutionPayloadBaseV1 {
                parent_hash: parent.hash_slow(),
                block_number: 1,
                gas_limit: 30_000_000,
                timestamp: 12,
                // Not the base fee that the parent gives.
                base_fee_per_gas: U256::from(7),
                slot_number: Some(4242),
                ..Default::default()
            }),
            diff: ExecutionPayloadFlashblockDeltaV1 {
                transactions: vec![creation.encoded_2718().into()],
                ..Default::default()
            },
            metadata: Metadata { block_number: 1, receipts, ..Default::default() },
            ..Default::default()
        };

        let pending = processor_on(client, spec)
            .build_pending_state(None, &vec![flashblock])
            .unwrap()
            .expect("a snapshot");

        let stored = |slot: u64| {
            pending
                .bundle_state()
                .account(&sender.create(0))
                .and_then(|account| account.storage_slot(U256::from(slot)))
        };
        assert_eq!(stored(0), Some(U256::from(4242)));
        assert_eq!(stored(1), Some(U256::from(7)));
    }

    #[test]
    fn a_rebuild_without_flashblocks_publishes_nothing() {
        assert!(processor().build_pending_state(None, &vec![]).unwrap().is_none());
    }

    #[test]
    fn a_flashblock_for_block_zero_is_rejected_before_the_anchor_lookup() {
        let flashblock = FlashBlock {
            base: Some(ExecutionPayloadBaseV1::default()),
            metadata: Metadata::default(),
            ..Default::default()
        };

        assert!(matches!(
            processor().build_pending_state(None, &vec![flashblock]),
            Err(StateProcessorError::Protocol(ProtocolError::GenesisFlashblock))
        ));
    }

    #[test]
    fn a_pending_block_runs_only_on_the_parent_that_it_declares() {
        // The node has a block at the height below, but not the block that the flashblock
        // declares.
        let other = Header { gas_limit: 30_000_000, ..Default::default() };
        let client = MockEthProvider::new();
        client.add_header(other.hash_slow(), other);
        let flashblock = FlashBlock {
            base: Some(ExecutionPayloadBaseV1 {
                parent_hash: B256::repeat_byte(0xee),
                block_number: 1,
                gas_limit: 30_000_000,
                ..Default::default()
            }),
            metadata: Metadata { block_number: 1, ..Default::default() },
            ..Default::default()
        };

        assert!(matches!(
            processor_on(client, MAINNET.clone()).build_pending_state(None, &vec![flashblock]),
            Err(StateProcessorError::Provider(ProviderError::MissingCanonicalHeader {
                block_number: 0
            }))
        ));
    }

    #[test]
    fn senders_come_back_in_transaction_order_and_known_ones_skip_recovery() {
        let (first, second) = (unrecoverable(0), unrecoverable(1));
        let (first_hash, second_hash) = (*first.tx_hash(), *second.tx_hash());
        let (alice, bob) = (Address::with_last_byte(0xA1), Address::with_last_byte(0xB2));

        let senders =
            StateProcessor::<MockEthProvider>::recover_senders(&[first, second], |tx_hash| {
                if *tx_hash == first_hash {
                    Some(alice)
                } else if *tx_hash == second_hash {
                    Some(bob)
                } else {
                    None
                }
            })
            .unwrap();

        assert_eq!(senders, vec![alice, bob]);
    }

    #[test]
    fn a_sender_the_snapshot_does_not_know_is_recovered() {
        let transfer = TransactionSigned::decode_2718(&mut SIGNED_TRANSFER.as_ref()).unwrap();

        let senders =
            StateProcessor::<MockEthProvider>::recover_senders(&[transfer], |_| None).unwrap();

        assert_eq!(senders, vec![SIGNED_TRANSFER_SENDER]);
    }

    #[test]
    fn an_unrecoverable_signature_fails_the_rebuild() {
        let error =
            StateProcessor::<MockEthProvider>::recover_senders(&[unrecoverable(0)], |_| None)
                .unwrap_err();

        assert!(matches!(error, StateProcessorError::Execution(ExecutionError::SenderRecovery(_))));
    }
}
