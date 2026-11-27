//! Wire types for the flashblock payloads published by the sequencer.

use alloy_eips::{eip4895::Withdrawal, eip7685::Requests};
use alloy_primitives::{Address, B256, Bloom, Bytes, U256, map::foldhash::HashMap};
use alloy_rpc_types_engine::PayloadId;
use reth_ethereum_primitives::Receipt;
use serde::{Deserialize, Serialize};

/// Represents a Flashblock, a real-time block-like structure received from helix relay.
#[derive(Default, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct FlashBlock {
    /// The unique payload ID as assigned by the execution engine for this block.
    pub payload_id: PayloadId,
    /// A sequential index that identifies the order of this Flashblock.
    pub index: u64,
    /// A subset of block header fields.
    pub base: Option<ExecutionPayloadBaseV1>,
    /// The execution diff representing state transitions and transactions.
    pub diff: ExecutionPayloadFlashblockDeltaV1,
    /// Additional metadata about the block such as receipts and balances.
    pub metadata: Metadata,
}

impl FlashBlock {
    /// Returns the block number of this flashblock.
    pub const fn _block_number(&self) -> u64 {
        self.metadata.block_number
    }

    /// Returns the first parent hash of this flashblock.
    pub fn _parent_hash(&self) -> Option<B256> {
        Some(self.base.as_ref()?.parent_hash)
    }
}

/// Provides metadata about the block that may be useful for indexing or analysis.
#[derive(Default, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    /// The number of the block in the L2 chain.
    pub block_number: u64,
    /// A map of addresses to their updated balances after the block execution.
    /// This represents balance changes due to transactions, rewards, or system transfers.
    pub new_account_balances: HashMap<Address, U256>,
    /// Execution receipts for all transactions in the block.
    /// Contains logs, gas usage, and other EVM-level metadata.
    pub receipts: HashMap<B256, Receipt>,
    /// Absent when the builder's price state is disabled or stale
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inclusion_fee: Option<InclusionFee>,
    /// Marks the seal flashblock: the block's last flashblock, after the builder sealed the block.
    /// It carries the transactions that the seal adds, and the diff of the sealed block. Absent,
    /// and so `false`, from a producer that sends no seal flashblock.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sealed: bool,
}

/// The builder's inclusion fee for the next flashblock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InclusionFee {
    pub priority_fee: U256,
}

/// Represents the base configuration of an execution payload that remains constant
/// throughout block construction. This includes fundamental block properties like
/// parent hash, block number, and other header fields that are determined at
/// block creation and cannot be modified.
#[derive(Clone, Debug, Eq, PartialEq, Default, Deserialize, Serialize)]
pub struct ExecutionPayloadBaseV1 {
    /// Ecotone parent beacon block root
    pub parent_beacon_block_root: B256,
    /// The parent hash of the block.
    pub parent_hash: B256,
    /// The fee recipient of the block.
    pub fee_recipient: Address,
    /// The previous randao of the block.
    pub prev_randao: B256,
    /// The block number.
    #[serde(with = "alloy_serde::quantity")]
    pub block_number: u64,
    /// The gas limit of the block.
    #[serde(with = "alloy_serde::quantity")]
    pub gas_limit: u64,
    /// The timestamp of the block.
    #[serde(with = "alloy_serde::quantity")]
    pub timestamp: u64,
    /// The extra data of the block.
    pub extra_data: Bytes,
    /// The base fee per gas of the block.
    pub base_fee_per_gas: U256,
    /// The EIP-7843 slot number of the block. Required once Amsterdam is active, and
    /// [`crate::BlockAssembler::assemble`] rejects a base payload without it then. `None` from a
    /// producer that predates the field.
    #[serde(default, with = "alloy_serde::quantity::opt")]
    pub slot_number: Option<u64>,
}

/// Represents the modified portions of an execution payload within a flashblock.
/// This structure contains only the fields that can be updated during block construction,
/// such as state root, receipts, logs, and new transactions. Other immutable block fields
/// like parent hash and block number are excluded since they remain constant throughout
/// the block's construction.
#[derive(Clone, Debug, Eq, PartialEq, Default, Deserialize, Serialize)]
pub struct ExecutionPayloadFlashblockDeltaV1 {
    /// The state root of the block.
    pub state_root: B256,
    /// The receipts root of the block.
    pub receipts_root: B256,
    /// The logs bloom of the block.
    pub logs_bloom: Bloom,
    /// The gas used of the block.
    #[serde(with = "alloy_serde::quantity")]
    pub gas_used: u64,
    /// The block hash of the block.
    pub block_hash: B256,
    /// The transactions of the block.
    pub transactions: Vec<Bytes>,
    /// Array of [`Withdrawal`] enabled with V2
    pub withdrawals: Vec<Withdrawal>,
    /// The blob gas used of the block
    #[serde(with = "alloy_serde::quantity")]
    pub blob_gas_used: u64,
    /// Execess blob gas used
    #[serde(with = "alloy_serde::quantity")]
    pub excess_blob_gas: u64,
    /// The EIP-7685 requests of the block through this flashblock, each one a type byte followed
    /// by its data. Cumulative, like `state_root`. `None` from a producer that predates the
    /// field, which is not the same as an empty list.
    pub requests: Option<Requests>,
}

/// Internal helper for decoding
#[derive(Clone, Debug, PartialEq, Eq, Default, Deserialize, Serialize)]
pub struct FlashblocksPayloadV1 {
    /// The payload id of the flashblock
    pub payload_id: PayloadId,
    /// The index of the flashblock in the block
    pub index: u64,
    /// The base execution payload configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<ExecutionPayloadBaseV1>,
    /// The delta/diff containing modified portions of the execution payload
    pub diff: ExecutionPayloadFlashblockDeltaV1,
    /// Additional metadata associated with the flashblock
    pub metadata: serde_json::Value,
}
