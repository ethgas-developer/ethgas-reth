//! Flashblock sequence validation and reorganization detection.
//!
//! Provides stateless validation logic for flashblock sequencing and chain reorg detection.

use alloy_consensus::Header;
use alloy_primitives::B256;
use alloy_rpc_types_engine::PayloadId;

/// Result of validating a flashblock's position in the sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SequenceValidationResult {
    /// Next consecutive flashblock within the current block (same block, index + 1).
    NextInSequence,
    /// First flashblock (index 0) of the next block (block + 1).
    FirstOfNextBlock,
    /// First flashblock (index 0) of a new payload for the current block. After an empty slot
    /// the builder builds the same block number again, with a new base.
    NewPayloadForCurrentBlock,
    /// A later flashblock (index above 0) of a payload other than the current block's. It cannot
    /// join the current block's flashblocks, and its own base is not applied.
    OtherPayloadForCurrentBlock,
    /// Duplicate flashblock (same block and index) - should be ignored.
    Duplicate,
    /// Non-sequential index within the same block - indicates missed flashblocks.
    NonSequentialGap {
        /// Expected flashblock index.
        expected: u64,
        /// Actual incoming flashblock index.
        actual: u64,
    },
    /// New block received with non-zero index - missed the base flashblock.
    InvalidNewBlockIndex {
        /// Block number of the incoming flashblock.
        block_number: u64,
        /// The invalid (non-zero) index received.
        index: u64,
    },
}

/// Stateless validator for flashblock sequence ordering.
#[derive(Debug, Clone, Copy, Default)]
pub struct FlashblockSequenceValidator;

impl FlashblockSequenceValidator {
    /// Validates whether an incoming flashblock follows the expected sequence.
    ///
    /// Returns the appropriate [`SequenceValidationResult`] based on:
    /// - Same block, index 0, new payload → `NewPayloadForCurrentBlock`
    /// - Same block, later index, other payload → `OtherPayloadForCurrentBlock`
    /// - Same block, index + 1 → `NextInSequence`
    /// - Next block, index 0 → `FirstOfNextBlock`
    /// - Same block and index → `Duplicate`
    /// - Same block, wrong index → `NonSequentialGap`
    /// - Different block, non-zero index or block gap → `InvalidNewBlockIndex`
    pub fn validate(
        latest_block_number: u64,
        latest_flashblock_index: u64,
        latest_payload_id: PayloadId,
        incoming_block_number: u64,
        incoming_index: u64,
        incoming_payload_id: PayloadId,
    ) -> SequenceValidationResult {
        // First flashblock of a new payload for the current block
        if incoming_block_number == latest_block_number &&
            incoming_index == 0 &&
            incoming_payload_id != latest_payload_id
        {
            SequenceValidationResult::NewPayloadForCurrentBlock
        // A later flashblock of another payload for the current block
        } else if incoming_block_number == latest_block_number &&
            incoming_payload_id != latest_payload_id
        {
            SequenceValidationResult::OtherPayloadForCurrentBlock
        // Next flashblock within the current block
        } else if incoming_block_number == latest_block_number &&
            incoming_index == latest_flashblock_index + 1
        {
            SequenceValidationResult::NextInSequence
        // First flashblock of the next block
        } else if incoming_block_number == latest_block_number + 1 && incoming_index == 0 {
            SequenceValidationResult::FirstOfNextBlock
        // New block with non-zero index or block gap
        } else if incoming_block_number != latest_block_number {
            SequenceValidationResult::InvalidNewBlockIndex {
                block_number: incoming_block_number,
                index: incoming_index,
            }
        } else if incoming_index == latest_flashblock_index {
            // Duplicate flashblock
            SequenceValidationResult::Duplicate
        } else {
            // Non-sequential index within the same block
            SequenceValidationResult::NonSequentialGap {
                expected: latest_flashblock_index + 1,
                actual: incoming_index,
            }
        }
    }
}

/// Result of a reorganization detection check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReorgDetectionResult {
    /// Transaction sets match exactly.
    NoReorg,
    /// Pending tracked no transactions for a canonical block that has some.
    Untracked {
        /// Number of transactions in the canonical chain set.
        canonical_count: usize,
    },
    /// Canonical starts with everything tracked and appends more, such as the builder's payout.
    CanonicalExtendsTracked {
        /// Number of transactions in the tracked (pending) set.
        tracked_count: usize,
        /// Number of transactions in the canonical chain set.
        canonical_count: usize,
    },
    /// Transaction sets diverge (counts included for diagnostics).
    ReorgDetected {
        /// Number of transactions in the tracked (pending) set.
        tracked_count: usize,
        /// Number of transactions in the canonical chain set.
        canonical_count: usize,
    },
}

impl ReorgDetectionResult {
    /// Returns `true` if a reorganization was detected.
    #[inline]
    pub const fn is_reorg(&self) -> bool {
        matches!(self, Self::ReorgDetected { .. })
    }

    /// Returns `true` if no reorganization was detected.
    #[inline]
    pub const fn is_no_reorg(&self) -> bool {
        matches!(self, Self::NoReorg)
    }

    /// Returns `true` if pending must be rebuilt from the canonical block.
    #[inline]
    pub const fn requires_rebuild(&self) -> bool {
        !matches!(self, Self::NoReorg)
    }
}

/// Detects chain reorganizations by comparing transaction hash sets.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReorgDetector;

impl ReorgDetector {
    /// Compares tracked vs canonical transaction hashes.
    ///
    /// Returns `NoReorg` only on an exact match; the other variants say how they differ.
    pub fn detect(
        tracked_tx_hashes: &[B256],
        canonical_tx_hashes: &[B256],
    ) -> ReorgDetectionResult {
        // The empty check runs first because every empty slice satisfies the prefix test, and
        // excludes an empty canonical block so that empty-vs-empty still matches exactly.
        if tracked_tx_hashes.is_empty() && !canonical_tx_hashes.is_empty() {
            ReorgDetectionResult::Untracked { canonical_count: canonical_tx_hashes.len() }
        } else if tracked_tx_hashes == canonical_tx_hashes {
            ReorgDetectionResult::NoReorg
        } else if canonical_tx_hashes.starts_with(tracked_tx_hashes) {
            ReorgDetectionResult::CanonicalExtendsTracked {
                tracked_count: tracked_tx_hashes.len(),
                canonical_count: canonical_tx_hashes.len(),
            }
        } else {
            ReorgDetectionResult::ReorgDetected {
                tracked_count: tracked_tx_hashes.len(),
                canonical_count: canonical_tx_hashes.len(),
            }
        }
    }
}

/// A check on which the header pending assembled for a block disagreed with the canonical header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanonicalMismatch {
    /// The withdrawals roots differ.
    WithdrawalsRoot,
    /// The requests hashes differ, and pending's commits to the producer's requests list.
    RequestsHash,
    /// The slot numbers differ.
    SlotNumber,
    /// Canonical's transactions do not start with pending's.
    TransactionPrefix,
}

/// Compares the header pending assembled for a block with the canonical header of that block.
///
/// The block hash, the state root and the gas used are not compared. They can match only after
/// the block's seal flashblock, which carries the transactions that the builder adds when it
/// seals the block; without it, canonical's transactions extend pending's by that suffix only.
/// The fields below come from the flashblocks alone. Pending carries no block access list hash,
/// so that field is not compared either.
#[derive(Debug, Clone, Copy, Default)]
pub struct CanonicalBlockOracle;

impl CanonicalBlockOracle {
    /// Returns every check `pending` fails against `canonical`.
    ///
    /// `requests_from_producer` says whether pending's requests hash commits to the producer's
    /// list; the fallback derivation sees deposits only, so it is not compared. `reorg` is
    /// [`ReorgDetector::detect`]'s verdict on the same block, so the prefix check and the reorg
    /// classification cannot disagree.
    pub fn compare(
        pending: &Header,
        canonical: &Header,
        requests_from_producer: bool,
        reorg: &ReorgDetectionResult,
    ) -> Vec<CanonicalMismatch> {
        let mut mismatches = Vec::new();
        if pending.withdrawals_root != canonical.withdrawals_root {
            mismatches.push(CanonicalMismatch::WithdrawalsRoot);
        }
        if requests_from_producer && pending.requests_hash != canonical.requests_hash {
            mismatches.push(CanonicalMismatch::RequestsHash);
        }
        if pending.slot_number != canonical.slot_number {
            mismatches.push(CanonicalMismatch::SlotNumber);
        }
        if reorg.is_reorg() {
            mismatches.push(CanonicalMismatch::TransactionPrefix);
        }
        mismatches
    }
}

/// Strategy for reconciling pending state with canonical state on new canonical blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconciliationStrategy {
    /// Canonical caught up or passed pending (canonical >= latest pending). Clear pending state.
    CatchUp,
    /// Reorg detected (tx mismatch). Rebuild pending from canonical.
    HandleReorg,
    /// Pending too far ahead of canonical.
    DepthLimitExceeded {
        /// Current depth of pending blocks.
        depth: u64,
        /// Configured maximum depth.
        max_depth: u64,
    },
    /// No issues - continue building on pending state.
    Continue,
    /// No pending state exists (startup or after clear).
    NoPendingState,
}

/// Determines reconciliation strategy for canonical block updates.
#[derive(Debug, Clone, Copy, Default)]
pub struct CanonicalBlockReconciler;

impl CanonicalBlockReconciler {
    /// Returns the appropriate [`ReconciliationStrategy`] based on pending vs canonical state.
    ///
    /// `canonical_block_number` must be the node's effective canonical height, not merely the
    /// height of the block being reconciled. A caller that passes a queued notification height
    /// evaluates every guard here in whatever frame of reference the queue has fallen behind to,
    /// so neither `CatchUp` nor `DepthLimitExceeded` fires while pending drifts from the tip.
    ///
    /// Priority: `NoPendingState` → `CatchUp` → `HandleReorg` → `DepthLimitExceeded` → `Continue`
    pub const fn reconcile(
        pending_earliest_block: Option<u64>,
        pending_latest_block: Option<u64>,
        canonical_block_number: u64,
        max_depth: u64,
        requires_rebuild: bool,
    ) -> ReconciliationStrategy {
        // Check if pending state exists
        let (earliest, latest) = match (pending_earliest_block, pending_latest_block) {
            (Some(e), Some(l)) => (e, l),
            _ => return ReconciliationStrategy::NoPendingState,
        };

        // Check if canonical has caught up or passed pending
        if latest <= canonical_block_number {
            return ReconciliationStrategy::CatchUp;
        }

        // Rebuild from canonical unless pending's view of the block matched it exactly
        if requires_rebuild {
            return ReconciliationStrategy::HandleReorg;
        }

        // Check depth limit
        let depth = canonical_block_number.saturating_sub(earliest);
        if depth > max_depth {
            return ReconciliationStrategy::DepthLimitExceeded { depth, max_depth };
        }

        // No issues, continue building
        ReconciliationStrategy::Continue
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    // ==================== FlashblockSequenceValidator Tests ====================

    #[rstest]
    // NextInSequence: consecutive indices within the same block
    #[case(100, 2, 100, 3, SequenceValidationResult::NextInSequence)]
    #[case(100, 0, 100, 1, SequenceValidationResult::NextInSequence)]
    #[case(100, 999, 100, 1000, SequenceValidationResult::NextInSequence)]
    #[case(0, 0, 0, 1, SequenceValidationResult::NextInSequence)]
    #[case(100, u64::MAX - 1, 100, u64::MAX, SequenceValidationResult::NextInSequence)]
    // FirstOfNextBlock: index 0 of the next block
    #[case(0, 0, 1, 0, SequenceValidationResult::FirstOfNextBlock)]
    #[case(100, 5, 101, 0, SequenceValidationResult::FirstOfNextBlock)]
    #[case(100, 0, 101, 0, SequenceValidationResult::FirstOfNextBlock)]
    #[case(999999, 10, 1000000, 0, SequenceValidationResult::FirstOfNextBlock)]
    #[case(0, 5, 1, 0, SequenceValidationResult::FirstOfNextBlock)]
    #[case(u64::MAX - 1, 0, u64::MAX, 0, SequenceValidationResult::FirstOfNextBlock)]
    // Duplicate: same block and index
    #[case(100, 5, 100, 5, SequenceValidationResult::Duplicate)]
    #[case(100, 0, 100, 0, SequenceValidationResult::Duplicate)]
    // NonSequentialGap: non-consecutive indices within the same block
    #[case(100, 2, 100, 4, SequenceValidationResult::NonSequentialGap { expected: 3, actual: 4 })]
    #[case(100, 0, 100, 10, SequenceValidationResult::NonSequentialGap { expected: 1, actual: 10 })]
    #[case(100, 5, 100, 3, SequenceValidationResult::NonSequentialGap { expected: 6, actual: 3 })]
    // InvalidNewBlockIndex: new block with non-zero index or block gap
    #[case(100, 5, 101, 1, SequenceValidationResult::InvalidNewBlockIndex { block_number: 101, index: 1 })]
    #[case(100, 5, 105, 3, SequenceValidationResult::InvalidNewBlockIndex { block_number: 105, index: 3 })]
    #[case(100, 5, 102, 0, SequenceValidationResult::InvalidNewBlockIndex { block_number: 102, index: 0 })]
    #[case(100, 5, 99, 0, SequenceValidationResult::InvalidNewBlockIndex { block_number: 99, index: 0 })]
    #[case(100, 5, 99, 5, SequenceValidationResult::InvalidNewBlockIndex { block_number: 99, index: 5 })]
    fn test_sequence_validator(
        #[case] latest_block: u64,
        #[case] latest_idx: u64,
        #[case] incoming_block: u64,
        #[case] incoming_idx: u64,
        #[case] expected: SequenceValidationResult,
    ) {
        let result = FlashblockSequenceValidator::validate(
            latest_block,
            latest_idx,
            PayloadId::default(),
            incoming_block,
            incoming_idx,
            PayloadId::default(),
        );
        assert_eq!(result, expected);
    }

    // ==================== ReorgDetector Tests ====================

    #[rstest]
    // No reorg cases - identical sequences
    #[case(&[], &[], ReorgDetectionResult::NoReorg)]
    #[case(&[0x01], &[0x01], ReorgDetectionResult::NoReorg)]
    #[case(&[0x01, 0x02, 0x03], &[0x01, 0x02, 0x03], ReorgDetectionResult::NoReorg)]
    #[case(&[0x01, 0x01, 0x02], &[0x01, 0x01, 0x02], ReorgDetectionResult::NoReorg)]
    // Reorg cases - different order (order matters!)
    #[case(&[0x01, 0x02, 0x03], &[0x03, 0x01, 0x02], ReorgDetectionResult::ReorgDetected { tracked_count: 3, canonical_count: 3 })]
    #[case(&[0x01, 0x02], &[0x02, 0x01], ReorgDetectionResult::ReorgDetected { tracked_count: 2, canonical_count: 2 })]
    // Reorg cases - different counts
    #[case(&[0x01, 0x02, 0x03], &[0x01, 0x02], ReorgDetectionResult::ReorgDetected { tracked_count: 3, canonical_count: 2 })]
    #[case(&[0x01], &[0x01, 0x02, 0x03], ReorgDetectionResult::CanonicalExtendsTracked { tracked_count: 1, canonical_count: 3 })]
    #[case(&[], &[0x01], ReorgDetectionResult::Untracked { canonical_count: 1 })]
    #[case(&[0x01], &[], ReorgDetectionResult::ReorgDetected { tracked_count: 1, canonical_count: 0 })]
    #[case(&[0x01, 0x01, 0x02], &[0x01, 0x02], ReorgDetectionResult::ReorgDetected { tracked_count: 3, canonical_count: 2 })]
    // Canonical extends the tracked prefix - the builder's payout and refund suffix
    #[case(&[0x01, 0x02], &[0x01, 0x02, 0x03], ReorgDetectionResult::CanonicalExtendsTracked { tracked_count: 2, canonical_count: 3 })]
    #[case(&[0x01, 0x02], &[0x01, 0x02, 0x03, 0x04], ReorgDetectionResult::CanonicalExtendsTracked { tracked_count: 2, canonical_count: 4 })]
    // A suffix that reorders the tracked prefix is a genuine divergence, not an extension
    #[case(&[0x01, 0x02], &[0x01, 0x03, 0x02], ReorgDetectionResult::ReorgDetected { tracked_count: 2, canonical_count: 3 })]
    // Reorg cases - same count, different hashes
    #[case(&[0x01, 0x02], &[0x03, 0x04], ReorgDetectionResult::ReorgDetected { tracked_count: 2, canonical_count: 2 })]
    #[case(&[0x01, 0x02], &[0x01, 0x03], ReorgDetectionResult::ReorgDetected { tracked_count: 2, canonical_count: 2 })]
    #[case(&[0x42], &[0x43], ReorgDetectionResult::ReorgDetected { tracked_count: 1, canonical_count: 1 })]
    fn test_reorg_detector(
        #[case] tracked_bytes: &[u8],
        #[case] canonical_bytes: &[u8],
        #[case] expected: ReorgDetectionResult,
    ) {
        let tracked: Vec<B256> = tracked_bytes.iter().map(|b| B256::repeat_byte(*b)).collect();
        let canonical: Vec<B256> = canonical_bytes.iter().map(|b| B256::repeat_byte(*b)).collect();
        let result = ReorgDetector::detect(&tracked, &canonical);
        assert_eq!(result, expected);
        assert_eq!(
            result.is_reorg(),
            matches!(expected, ReorgDetectionResult::ReorgDetected { .. })
        );
        assert_eq!(result.requires_rebuild(), !matches!(expected, ReorgDetectionResult::NoReorg));
        // Every difference gates the rebuild, an extension included.
        assert_eq!(result.requires_rebuild(), tracked != canonical);
    }

    // ==================== CanonicalBlockReconciler Tests ====================

    #[rstest]
    // NoPendingState
    #[case(None, None, 100, 10, false, ReconciliationStrategy::NoPendingState)]
    #[case(Some(100), None, 100, 10, false, ReconciliationStrategy::NoPendingState)]
    #[case(None, Some(100), 100, 10, false, ReconciliationStrategy::NoPendingState)]
    // CatchUp: canonical >= latest pending
    #[case(Some(100), Some(105), 105, 10, false, ReconciliationStrategy::CatchUp)]
    #[case(Some(100), Some(105), 110, 10, false, ReconciliationStrategy::CatchUp)]
    #[case(Some(100), Some(100), 100, 10, false, ReconciliationStrategy::CatchUp)]
    #[case(Some(100), Some(105), 105, 10, true, ReconciliationStrategy::CatchUp)] // catchup > reorg priority
    // HandleReorg
    #[case(Some(100), Some(110), 102, 10, true, ReconciliationStrategy::HandleReorg)]
    #[case(Some(100), Some(130), 120, 10, true, ReconciliationStrategy::HandleReorg)] // reorg > depth priority
    // DepthLimitExceeded
    #[case(Some(100), Some(120), 115, 10, false, ReconciliationStrategy::DepthLimitExceeded { depth: 15, max_depth: 10 })]
    #[case(Some(100), Some(105), 101, 0, false, ReconciliationStrategy::DepthLimitExceeded { depth: 1, max_depth: 0 })]
    // Continue
    #[case(Some(100), Some(110), 105, 10, false, ReconciliationStrategy::Continue)]
    #[case(Some(100), Some(120), 110, 10, false, ReconciliationStrategy::Continue)] // depth exactly at limit
    #[case(Some(100), Some(105), 100, 10, false, ReconciliationStrategy::Continue)]
    #[case(Some(100), Some(105), 100, 0, false, ReconciliationStrategy::Continue)] // zero depth ok with max_depth=0
    #[case(Some(100), Some(100), 99, 10, false, ReconciliationStrategy::Continue)] // single pending block
    fn test_reconciler(
        #[case] earliest: Option<u64>,
        #[case] latest: Option<u64>,
        #[case] canonical: u64,
        #[case] max_depth: u64,
        #[case] reorg: bool,
        #[case] expected: ReconciliationStrategy,
    ) {
        let result =
            CanonicalBlockReconciler::reconcile(earliest, latest, canonical, max_depth, reorg);
        assert_eq!(result, expected);
    }

    // ==================== CanonicalBlockOracle Tests ====================

    /// A canonical header, and a pending header that differs from it only where the payout
    /// transaction lands: the state root and the gas used.
    fn agreeing_headers() -> (Header, Header) {
        let canonical = Header {
            number: 7,
            withdrawals_root: Some(B256::repeat_byte(0x11)),
            requests_hash: Some(B256::repeat_byte(0x22)),
            slot_number: Some(33),
            state_root: B256::repeat_byte(0x44),
            gas_used: 50_000,
            ..Default::default()
        };
        let pending =
            Header { state_root: B256::repeat_byte(0x55), gas_used: 21_000, ..canonical.clone() };
        (pending, canonical)
    }

    const EXTENDED: ReorgDetectionResult =
        ReorgDetectionResult::CanonicalExtendsTracked { tracked_count: 1, canonical_count: 2 };

    #[test]
    fn the_oracle_passes_a_pending_header_that_differs_only_where_the_payout_lands() {
        let (pending, canonical) = agreeing_headers();
        assert_eq!(CanonicalBlockOracle::compare(&pending, &canonical, true, &EXTENDED), vec![]);
    }

    #[rstest]
    #[case::withdrawals_root(
        |header: &mut Header| header.withdrawals_root = Some(B256::ZERO),
        CanonicalMismatch::WithdrawalsRoot
    )]
    #[case::requests_hash(
        |header: &mut Header| header.requests_hash = Some(B256::ZERO),
        CanonicalMismatch::RequestsHash
    )]
    #[case::slot_number(|header: &mut Header| header.slot_number = None, CanonicalMismatch::SlotNumber)]
    fn the_oracle_reports_a_field_that_differs(
        #[case] diverge: fn(&mut Header),
        #[case] expected: CanonicalMismatch,
    ) {
        let (mut pending, canonical) = agreeing_headers();
        diverge(&mut pending);
        assert_eq!(
            CanonicalBlockOracle::compare(&pending, &canonical, true, &EXTENDED),
            vec![expected]
        );
    }

    #[test]
    fn the_oracle_skips_a_requests_hash_the_producer_did_not_send() {
        let (mut pending, canonical) = agreeing_headers();
        pending.requests_hash = Some(B256::ZERO);
        assert_eq!(CanonicalBlockOracle::compare(&pending, &canonical, false, &EXTENDED), vec![]);
    }

    #[rstest]
    #[case(ReorgDetectionResult::NoReorg, vec![])]
    #[case(ReorgDetectionResult::Untracked { canonical_count: 1 }, vec![])]
    #[case(EXTENDED, vec![])]
    #[case(
        ReorgDetectionResult::ReorgDetected { tracked_count: 1, canonical_count: 1 },
        vec![CanonicalMismatch::TransactionPrefix]
    )]
    fn the_oracle_takes_the_prefix_check_from_the_reorg_verdict(
        #[case] reorg: ReorgDetectionResult,
        #[case] expected: Vec<CanonicalMismatch>,
    ) {
        let (pending, canonical) = agreeing_headers();
        assert_eq!(CanonicalBlockOracle::compare(&pending, &canonical, true, &reorg), expected);
    }
}
