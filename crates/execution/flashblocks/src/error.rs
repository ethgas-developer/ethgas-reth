//! Error types for the flashblocks state processor.

use alloy_consensus::crypto::RecoveryError;
use alloy_primitives::{Address, B256};
use thiserror::Error;

/// Errors related to flashblock protocol sequencing and ordering.
#[derive(Debug, Clone, Eq, PartialEq, Error)]
pub enum ProtocolError {
    /// Invalid flashblock sequence or ordering.
    #[error("invalid flashblock sequence: flashblocks must be processed in order")]
    InvalidSequence,

    /// First flashblock in a sequence must contain a base payload.
    #[error("missing base: first flashblock in sequence must contain a base payload")]
    MissingBase,

    /// Cannot build from an empty flashblocks collection.
    #[error("empty flashblocks: cannot build state from zero flashblocks")]
    EmptyFlashblocks,

    /// Genesis has no parent state on which to execute a flashblock.
    #[error("cannot execute a genesis flashblock: block zero has no parent")]
    GenesisFlashblock,

    /// An Amsterdam block's base payload carries no slot number.
    #[error("missing slot number: block {block_number} is an Amsterdam block")]
    MissingSlotNumber {
        /// The block whose base payload lacks the slot number.
        block_number: u64,
    },
}

/// Errors related to state provider and infrastructure operations.
#[derive(Debug, Clone, Eq, PartialEq, Error)]
pub enum ProviderError {
    /// The node has no canonical block at this height with the hash that the flashblock declares.
    #[error(
        "missing canonical header for block {block_number}. This can be ignored if the node has recently restarted, restored from a snapshot or is still syncing."
    )]
    MissingCanonicalHeader {
        /// The block number for which the header is missing.
        block_number: u64,
    },

    /// State provider error with context.
    #[error("state provider error: {0}")]
    StateProvider(String),
}

/// Errors related to transaction execution and processing.
#[derive(Debug, Clone, Eq, PartialEq, Error)]
pub enum ExecutionError {
    /// Transaction execution failed.
    #[error("transaction execution failed for tx {tx_hash} from sender {sender}: {reason}")]
    TransactionFailed {
        /// The hash of the failed transaction.
        tx_hash: B256,
        /// The sender address of the failed transaction.
        sender: Address,
        /// The reason for the execution failure.
        reason: String,
    },
    /// A transaction in the block has no receipt on the wire.
    #[error("missing receipt for tx {tx_hash}")]
    MissingReceipt {
        /// The hash of the transaction whose receipt is absent.
        tx_hash: B256,
    },
    /// The producer's receipt says the transaction succeeded and this node's execution says it
    /// failed, or the other way round.
    #[error(
        "receipt status of tx {tx_hash} contradicts execution: producer success {producer_success}"
    )]
    StatusMismatch {
        /// The hash of the transaction.
        tx_hash: B256,
        /// The status the producer's receipt carries.
        producer_success: bool,
    },

    /// ECDSA signature recovery failed.
    #[error("sender recovery failed: {0}")]
    SenderRecovery(String),

    /// EVM environment setup error.
    #[error("EVM environment error: {0}")]
    EvmEnv(String),

    /// Payload to block conversion error.
    #[error("block conversion error: {0}")]
    BlockConversion(String),
}

impl From<RecoveryError> for ExecutionError {
    fn from(err: RecoveryError) -> Self {
        Self::SenderRecovery(err.to_string())
    }
}

/// Errors related to pending blocks construction.
#[derive(Debug, Clone, Eq, PartialEq, Error)]
pub enum BuildError {
    /// Cannot build pending blocks without headers.
    #[error("missing headers: cannot build pending blocks without header information")]
    MissingHeaders,

    /// Cannot build pending blocks with no flashblocks.
    #[error("no flashblocks: cannot build pending blocks from empty flashblock collection")]
    NoFlashblocks,

    /// Cannot build pending blocks when the same transaction is added twice.
    #[error("duplicate transaction: transaction {tx_hash} was added more than once to the builder")]
    DuplicateTransaction {
        /// The hash of the duplicated transaction.
        tx_hash: B256,
    },
}

/// Errors that can occur during flashblock state processing.
#[derive(Debug, Clone, Eq, PartialEq, Error)]
pub enum StateProcessorError {
    /// Protocol-level errors (sequencing, ordering).
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    /// Provider/infrastructure errors.
    #[error(transparent)]
    Provider(#[from] ProviderError),

    /// Transaction execution errors.
    #[error(transparent)]
    Execution(#[from] ExecutionError),

    /// Pending blocks build errors.
    #[error(transparent)]
    Build(#[from] BuildError),

    /// Missing first flashblock, so this one can't be processed.
    #[error("missing first flashblock: cannot build pending blocks without first flashblock")]
    MissingFirstFlashblock,
}

impl From<RecoveryError> for StateProcessorError {
    fn from(err: RecoveryError) -> Self {
        Self::Execution(ExecutionError::from(err))
    }
}

/// A type alias for `Result<T, StateProcessorError>`.
pub type Result<T> = std::result::Result<T, StateProcessorError>;

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::invalid_sequence(
        ProtocolError::InvalidSequence,
        "invalid flashblock sequence: flashblocks must be processed in order"
    )]
    #[case::missing_base(
        ProtocolError::MissingBase,
        "missing base: first flashblock in sequence must contain a base payload"
    )]
    #[case::empty_flashblocks(
        ProtocolError::EmptyFlashblocks,
        "empty flashblocks: cannot build state from zero flashblocks"
    )]
    #[case::genesis_flashblock(
        ProtocolError::GenesisFlashblock,
        "cannot execute a genesis flashblock: block zero has no parent"
    )]
    #[case::missing_slot_number(
        ProtocolError::MissingSlotNumber { block_number: 7 },
        "missing slot number: block 7 is an Amsterdam block"
    )]
    fn test_protocol_error_display(#[case] error: ProtocolError, #[case] expected: &str) {
        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    #[case::missing_canonical_header(
        ProviderError::MissingCanonicalHeader { block_number: 12345 },
        "missing canonical header for block 12345. This can be ignored if the node has recently restarted, restored from a snapshot or is still syncing."
    )]
    #[case::state_provider(
        ProviderError::StateProvider("connection failed".to_string()),
        "state provider error: connection failed"
    )]
    fn test_provider_error_display(#[case] error: ProviderError, #[case] expected: &str) {
        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    #[case::evm_env(
        ExecutionError::EvmEnv("invalid chain id".to_string()),
        "EVM environment error: invalid chain id"
    )]
    #[case::block_conversion(
        ExecutionError::BlockConversion("invalid payload".to_string()),
        "block conversion error: invalid payload"
    )]
    #[case::sender_recovery(
        ExecutionError::SenderRecovery("invalid signature".to_string()),
        "sender recovery failed: invalid signature"
    )]
    fn test_execution_error_display(#[case] error: ExecutionError, #[case] expected: &str) {
        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    #[case::transaction_failed(
        ExecutionError::TransactionFailed {
            tx_hash: B256::ZERO,
            sender: Address::ZERO,
            reason: "out of gas".to_string(),
        },
        &["transaction execution failed", "out of gas"]
    )]
    fn test_execution_error_display_contains(
        #[case] error: ExecutionError,
        #[case] substrings: &[&str],
    ) {
        let display = error.to_string();
        for substring in substrings {
            assert!(display.contains(substring), "expected '{display}' to contain '{substring}'");
        }
    }

    #[rstest]
    #[case::missing_headers(
        BuildError::MissingHeaders,
        "missing headers: cannot build pending blocks without header information"
    )]
    #[case::no_flashblocks(
        BuildError::NoFlashblocks,
        "no flashblocks: cannot build pending blocks from empty flashblock collection"
    )]
    #[case::duplicate_transaction(
        BuildError::DuplicateTransaction { tx_hash: B256::with_last_byte(1) },
        "duplicate transaction: transaction \
         0x0000000000000000000000000000000000000000000000000000000000000001 was added more than \
         once to the builder"
    )]
    fn test_build_error_display(#[case] error: BuildError, #[case] expected: &str) {
        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    #[case::protocol(StateProcessorError::from(ProtocolError::InvalidSequence))]
    #[case::provider(StateProcessorError::from(ProviderError::MissingCanonicalHeader { block_number: 100 }))]
    #[case::execution(StateProcessorError::from(ExecutionError::EvmEnv("env".to_string())))]
    #[case::build(StateProcessorError::from(BuildError::MissingHeaders))]
    fn test_state_processor_error_from_variants(#[case] error: StateProcessorError) {
        let debug_str = format!("{error:?}");
        assert!(!debug_str.is_empty());
        let display_str = error.to_string();
        assert!(!display_str.is_empty());
    }

    #[test]
    fn test_error_in_result() {
        fn returns_ok() -> Result<u32> {
            Ok(42)
        }

        fn returns_err() -> Result<u32> {
            Err(ExecutionError::EvmEnv("env".to_string()).into())
        }

        assert!(returns_ok().is_ok());
        assert_eq!(returns_ok().unwrap(), 42);
        assert!(returns_err().is_err());
        assert!(matches!(
            returns_err().unwrap_err(),
            StateProcessorError::Execution(ExecutionError::EvmEnv(_))
        ));
    }

    #[test]
    fn test_error_is_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}

        assert_send::<StateProcessorError>();
        assert_sync::<StateProcessorError>();
        assert_send::<ProtocolError>();
        assert_sync::<ProtocolError>();
        assert_send::<ProviderError>();
        assert_sync::<ProviderError>();
        assert_send::<ExecutionError>();
        assert_sync::<ExecutionError>();
        assert_send::<BuildError>();
        assert_sync::<BuildError>();
    }

    #[test]
    fn test_sender_recovery_from_impl() {
        let recovery_err = RecoveryError::new();
        let err: StateProcessorError = recovery_err.into();
        assert!(matches!(err, StateProcessorError::Execution(ExecutionError::SenderRecovery(_))));
        assert!(err.to_string().contains("sender recovery failed"));
    }

    #[test]
    fn test_error_category_matching() {
        let protocol_err: StateProcessorError = ProtocolError::InvalidSequence.into();
        assert!(matches!(protocol_err, StateProcessorError::Protocol(_)));

        let provider_err: StateProcessorError =
            ProviderError::MissingCanonicalHeader { block_number: 1 }.into();
        assert!(matches!(provider_err, StateProcessorError::Provider(_)));

        let execution_err: StateProcessorError = ExecutionError::EvmEnv("env".to_string()).into();
        assert!(matches!(execution_err, StateProcessorError::Execution(_)));

        let build_err: StateProcessorError = BuildError::MissingHeaders.into();
        assert!(matches!(build_err, StateProcessorError::Build(_)));
    }
}
