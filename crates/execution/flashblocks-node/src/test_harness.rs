//! Flashblocks test harness module.
//!
//! Provides test utilities for flashblocks including:
//! - [`FlashblocksHarness`] - High-level test harness wrapping [`TestHarness`]
//! - [`FlashblocksParts`] - Components for interacting with flashblocks worker tasks
//! - [`FlashblocksTestExtension`] - Node extension for wiring up flashblocks in tests
//! - [`FlashblockBuilder`] - Test helper for building flashblocks

use std::{
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::FlashblocksPendingState;
use alloy_consensus::Transaction;
use alloy_eips::{BlockHashOrNumber, Encodable2718};
use alloy_primitives::{
    Address, B256, BlockNumber, Bytes, U256, hex::FromHex, map::foldhash::HashMap,
};
use alloy_rpc_types_engine::PayloadId;
use derive_more::Deref;
use ethgas_node_runner::{
    EthgasNodeExtension, NodeHooks, PendingStateSource,
    test_utils::{
        Account, LocalNode, LocalNodeOptions, LocalNodeProvider, NODE_STARTUP_DELAY_MS,
        TestHarness, build_test_genesis, init_silenced_tracing, slot_number_at,
    },
};
use eyre::Result;
use reth_chainspec::{ChainSpec, EthChainSpec};
use reth_ethereum_primitives::{Block, Receipt, TransactionSigned};
use reth_primitives_traits::{Account as RethAccount, Block as BlockT, RecoveredBlock};
use reth_provider::{
    AccountReader, BlockHashReader, BlockNumReader, BlockReader, CanonStateSubscriptions,
    ChainSpecProvider, StateProviderFactory,
};
use reth_transaction_pool::test_utils::TransactionBuilder;
use tokio::{
    sync::{mpsc, oneshot},
    time::sleep,
};
use tokio_stream::{
    StreamExt,
    wrappers::{BroadcastStream, errors::BroadcastStreamRecvError},
};

use ethgas_reth_flashblocks::{
    EthApiExt, EthApiOverrideServer, EthFeeOverrideServer, EthPubSub, EthPubSubApiServer,
    EthgasApiExt, EthgasApiServer, FlashblocksAPI, FlashblocksReceiver, FlashblocksState,
    PendingBlocksAPI,
    config::{DEFAULT_INCLUSION_FEE_CEILING, DEFAULT_INCLUSION_FEE_MAX_AGE},
    payload::{
        ExecutionPayloadBaseV1, ExecutionPayloadFlashblockDeltaV1, FlashBlock, InclusionFee,
        Metadata,
    },
};

// The amount of time to wait (in milliseconds) after sending a new flashblock or canonical block
// so it can be processed by the state processor
const SLEEP_TIME: u64 = 10;

/// The parent that a base flashblock declares when the node does not have its parent block, such
/// as a pending block.
pub const UNKNOWN_PARENT: B256 = B256::repeat_byte(0xee);

/// The hash of the test genesis block: the parent that block 1 declares.
pub fn genesis_hash() -> B256 {
    ChainSpec::from(build_test_genesis()).genesis_hash()
}

/// Components that allow tests to interact with the Flashblocks worker tasks.
#[derive(Clone)]
pub struct FlashblocksParts {
    sender: mpsc::Sender<(FlashBlock, oneshot::Sender<()>)>,
    state: Arc<FlashblocksState>,
}

impl fmt::Debug for FlashblocksParts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlashblocksParts").finish_non_exhaustive()
    }
}

impl FlashblocksParts {
    /// Clone the shared [`FlashblocksState`] handle.
    pub fn state(&self) -> Arc<FlashblocksState> {
        Arc::clone(&self.state)
    }

    /// Send a flashblock to the background processor and wait until it is handled.
    pub async fn send(&self, flashblock: FlashBlock) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sender.send((flashblock, tx)).await.map_err(|err| eyre::eyre!(err))?;
        rx.await.map_err(|err| eyre::eyre!(err))?;
        Ok(())
    }
}

/// Test extension for flashblocks functionality.
///
/// This extension wires up the flashblocks canonical subscription and RPC modules for testing,
/// with optional control over canonical block processing.
#[derive(Clone, Debug)]
pub struct FlashblocksTestExtension {
    inner: Arc<FlashblocksTestExtensionInner>,
}

struct FlashblocksTestExtensionInner {
    sender: mpsc::Sender<(FlashBlock, oneshot::Sender<()>)>,
    #[allow(clippy::type_complexity)]
    receiver: Arc<Mutex<Option<mpsc::Receiver<(FlashBlock, oneshot::Sender<()>)>>>>,
    state: Arc<FlashblocksState>,
    process_canonical: bool,
}

impl fmt::Debug for FlashblocksTestExtensionInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlashblocksTestExtensionInner")
            .field("process_canonical", &self.process_canonical)
            .finish_non_exhaustive()
    }
}

impl FlashblocksTestExtension {
    /// Create a new flashblocks test extension.
    ///
    /// If `process_canonical` is true, canonical blocks are automatically processed.
    /// Set to false for tests that need manual control over canonical block timing.
    pub fn new(process_canonical: bool) -> Self {
        let (sender, receiver) = mpsc::channel::<(FlashBlock, oneshot::Sender<()>)>(100);
        let inner = FlashblocksTestExtensionInner {
            sender,
            receiver: Arc::new(Mutex::new(Some(receiver))),
            state: Arc::new(FlashblocksState::new(5)),
            process_canonical,
        };
        Self { inner: Arc::new(inner) }
    }

    /// Get the flashblocks parts after the node has been launched.
    pub fn parts(&self) -> Result<FlashblocksParts> {
        Ok(FlashblocksParts {
            sender: self.inner.sender.clone(),
            state: Arc::clone(&self.inner.state),
        })
    }
}

impl EthgasNodeExtension for FlashblocksTestExtension {
    fn apply(self: Box<Self>, hooks: NodeHooks) -> NodeHooks {
        let state = Arc::clone(&self.inner.state);
        let receiver = Arc::clone(&self.inner.receiver);
        let process_canonical = self.inner.process_canonical;

        let state_for_start = Arc::clone(&state);
        let state_for_rpc = state;

        // Start state processor and subscriptions after node is started
        let hooks = hooks.add_node_started_hook(move |ctx| {
            let provider = ctx.provider().clone();

            // Start the state processor with the provider and the node's sync state, as the
            // production `FlashblocksExtension` does.
            state_for_start.start(provider, ctx.network.clone());

            // If process_canonical is enabled, spawn a task to process canonical blocks
            if process_canonical {
                let state_for_canonical = state_for_start;
                let mut canonical_stream =
                    BroadcastStream::new(ctx.provider().subscribe_to_canonical_state());
                tokio::spawn(async move {
                    while let Some(result) = canonical_stream.next().await {
                        match result {
                            Ok(notification) => {
                                let committed = notification.committed();
                                for block in committed.blocks_iter() {
                                    state_for_canonical.on_canonical_block_received(block);
                                }
                            }
                            // Mirrors the production site in extension.rs.
                            Err(BroadcastStreamRecvError::Lagged(_)) => {}
                        }
                    }
                });
            }

            Ok(())
        });

        hooks.add_rpc_module(move |ctx| {
            let fb = state_for_rpc;

            let api_ext = EthApiExt::new(
                ctx.registry.eth_api().clone(),
                ctx.registry.eth_handlers().filter.clone(),
                Arc::clone(&fb),
            );
            ctx.modules.replace_configured(api_ext.into_rpc())?;

            let ethgas_api = EthgasApiExt::new(
                ctx.registry.eth_api().clone(),
                Arc::clone(&fb),
                DEFAULT_INCLUSION_FEE_MAX_AGE,
                DEFAULT_INCLUSION_FEE_CEILING,
            );
            ctx.modules.replace_configured(EthFeeOverrideServer::into_rpc(ethgas_api.clone()))?;
            ctx.modules.merge_configured(EthgasApiServer::into_rpc(ethgas_api))?;

            // Register the flashblocks-aware eth_subscribe endpoint (mirrors the production
            // `FlashblocksExtension`); otherwise reth's default eth_subscribe rejects the
            // flashblocks subscription kinds. One instance per transport, as in production.
            let eth_api = ctx.registry.eth_api().clone();
            let task_executor = ctx.node().task_executor.clone();
            let eth_pubsub =
                || EthPubSub::new(eth_api.clone(), task_executor.clone(), Arc::clone(&fb));
            ctx.modules.replace_http(eth_pubsub().into_rpc())?;
            ctx.modules.replace_ws(eth_pubsub().into_rpc())?;
            ctx.modules.replace_ipc(eth_pubsub().into_rpc())?;

            let fb_for_task = fb;
            let mut receiver = receiver
                .lock()
                .expect("flashblock receiver mutex poisoned")
                .take()
                .expect("flashblock receiver should only be initialized once");
            tokio::spawn(async move {
                while let Some((payload, tx)) = receiver.recv().await {
                    fb_for_task.on_flashblock_received(payload);
                    let _ = tx.send(());
                }
            });

            Ok(())
        })
    }
}

/// Helper that exposes [`TestHarness`] conveniences plus Flashblocks helpers.
#[derive(Debug, Deref)]
pub struct FlashblocksHarness {
    #[deref]
    inner: TestHarness,
    parts: FlashblocksParts,
}

impl FlashblocksHarness {
    /// Launch a flashblocks-enabled harness with automatic canonical processing.
    pub async fn new() -> Result<Self> {
        Self::with_options(true, LocalNodeOptions::default()).await
    }

    /// Launch the harness configured for manual canonical progression.
    pub async fn manual_canonical() -> Result<Self> {
        Self::with_options(false, LocalNodeOptions::default()).await
    }

    /// Launch the harness with the HTTP and WS modules chosen as `--http.api` chooses them, for
    /// example `"eth,net,web3,ots,debug,trace"`.
    pub async fn with_rpc_modules(rpc_modules: &str) -> Result<Self> {
        let options =
            LocalNodeOptions { rpc_modules: Some(rpc_modules.to_owned()), ..Default::default() };
        Self::with_options(true, options).await
    }

    /// Launch the harness for manual canonical progression with `--engine.persistence-threshold`
    /// set, so a test can put the canonical tip in the database above a snapshot's anchor.
    pub async fn manual_canonical_with_persistence_threshold(
        persistence_threshold: u64,
    ) -> Result<Self> {
        let options = LocalNodeOptions {
            persistence_threshold: Some(persistence_threshold),
            ..Default::default()
        };
        Self::with_options(false, options).await
    }

    /// Launch the harness with `--rpc.send-raw-transaction-sync-timeout` set: the longest
    /// `eth_sendRawTransactionSync` waits, which a requested timeout is clamped to.
    pub async fn with_send_raw_transaction_sync_timeout(timeout: Duration) -> Result<Self> {
        let options = LocalNodeOptions {
            send_raw_transaction_sync_timeout: Some(timeout),
            ..Default::default()
        };
        Self::with_options(true, options).await
    }

    /// Launch the harness with automatic canonical processing on another chain than the default
    /// test genesis, for example one from `build_test_genesis_with_amsterdam_at`.
    pub async fn with_chain_spec(chain_spec: Arc<ChainSpec>) -> Result<Self> {
        Self::launch(true, LocalNodeOptions::default(), chain_spec).await
    }

    /// Get a handle to the in-memory Flashblocks state backing the harness.
    pub fn flashblocks_state(&self) -> Arc<FlashblocksState> {
        self.parts.state()
    }

    /// Send a single flashblock through the harness.
    pub async fn send_flashblock(&self, flashblock: FlashBlock) -> Result<()> {
        self.parts.send(flashblock).await
    }

    async fn with_options(process_canonical: bool, options: LocalNodeOptions) -> Result<Self> {
        Self::launch(process_canonical, options, Arc::new(ChainSpec::from(build_test_genesis())))
            .await
    }

    async fn launch(
        process_canonical: bool,
        options: LocalNodeOptions,
        chain_spec: Arc<ChainSpec>,
    ) -> Result<Self> {
        init_silenced_tracing();

        // Create the extension and keep a reference to get parts after launch
        let extension = FlashblocksTestExtension::new(process_canonical);
        let parts_source = extension.clone();

        let pending_state: Arc<dyn PendingStateSource> =
            Arc::new(FlashblocksPendingState::new(parts_source.parts()?.state()));

        // Launch the node with the flashblocks extension
        let node = LocalNode::with_options(
            vec![Box::new(extension)],
            chain_spec,
            Some(pending_state),
            options,
        )
        .await?;
        let engine = node.engine_api()?;

        tokio::time::sleep(Duration::from_millis(NODE_STARTUP_DELAY_MS)).await;

        // Get the parts from the extension after node launch
        let parts = parts_source.parts()?;

        // Create harness by building it directly
        let inner = TestHarness::from_parts(node, engine);

        Ok(Self { inner, parts })
    }
}

/// Test harness builder for building flashblocks with manual canonical control.
#[derive(Debug)]
pub struct FlashblocksBuilderTestHarness {
    /// The flashblocks harness.
    pub node: FlashblocksHarness,
    /// The blockchain provider.
    pub provider: LocalNodeProvider,
    /// The flashblocks state.
    pub flashblocks: Arc<FlashblocksState>,
}

impl FlashblocksBuilderTestHarness {
    /// Launch a new flashblocks builder test harness.
    pub async fn new() -> Self {
        // These tests simulate pathological timing (missing receipts, reorgs, etc.), so we disable
        // the automatic canonical listener and only apply blocks when the test explicitly requests
        // it.
        let node = FlashblocksHarness::manual_canonical()
            .await
            .expect("able to launch flashblocks harness");
        Self::from_harness(node)
    }

    /// Like [`Self::new`], on another chain than the default test genesis.
    pub async fn with_chain_spec(chain_spec: Arc<ChainSpec>) -> Self {
        let node = FlashblocksHarness::launch(false, LocalNodeOptions::default(), chain_spec)
            .await
            .expect("able to launch flashblocks harness");
        Self::from_harness(node)
    }

    /// Like [`Self::new`], with `--engine.persistence-threshold` set.
    pub async fn with_persistence_threshold(persistence_threshold: u64) -> Self {
        let node =
            FlashblocksHarness::manual_canonical_with_persistence_threshold(persistence_threshold)
                .await
                .expect("able to launch flashblocks harness");
        Self::from_harness(node)
    }

    fn from_harness(node: FlashblocksHarness) -> Self {
        let provider = node.blockchain_provider();
        let flashblocks = node.flashblocks_state();

        let genesis_block = provider
            .block(BlockHashOrNumber::Number(0))
            .expect("able to load block")
            .expect("block exists")
            .try_into_recovered()
            .expect("able to recover block");
        flashblocks.on_canonical_block_received(&genesis_block);

        Self { node, provider, flashblocks }
    }

    /// Decode a private key from an account.
    pub fn decode_private_key(account: Account) -> B256 {
        B256::from_hex(account.private_key()).expect("valid hex-encoded key")
    }

    /// Get the canonical account state.
    pub fn canonical_account(&self, account: Account) -> RethAccount {
        self.provider
            .latest()
            .expect("can get latest state provider")
            .basic_account(&account.address())
            .expect("can lookup account state")
            .expect("should be existing account state")
    }

    /// Get the canonical account balance.
    pub fn canonical_balance(&self, account: Account) -> U256 {
        self.canonical_account(account).balance
    }

    /// Get the expected pending balance.
    pub fn expected_pending_balance(&self, account: Account, delta: u128) -> U256 {
        self.canonical_balance(account) + U256::from(delta)
    }

    /// Get the account state including pending flashblock state.
    pub fn account_state(&self, account: Account) -> RethAccount {
        let basic_account = self.canonical_account(account);
        let pending = self.flashblocks.get_pending_blocks();

        let nonce = pending
            .as_ref()
            .and_then(|pending| pending.bundle_state().account(&account.address())?.account_info())
            .map_or(basic_account.nonce, |info| info.nonce);
        let balance = pending.get_balance(account.address()).unwrap_or(basic_account.balance);

        RethAccount { nonce, balance, bytecode_hash: basic_account.bytecode_hash }
    }

    /// Build a transaction to send ETH from one account to another.
    pub fn build_transaction_to_send_eth(
        &self,
        from: Account,
        to: Account,
        amount: u128,
    ) -> TransactionSigned {
        TransactionBuilder::default()
            .signer(Self::decode_private_key(from))
            .chain_id(self.provider.chain_spec().chain_id())
            .to(to.address())
            .nonce(self.account_state(from).nonce)
            .value(amount)
            .gas_limit(21_000)
            .max_fee_per_gas(1_000_000_000)
            .max_priority_fee_per_gas(1_000_000_000)
            .into_eip1559()
    }

    /// Build a transaction to send ETH from one account to another with a specific nonce.
    pub fn build_transaction_to_send_eth_with_nonce(
        &self,
        from: Account,
        to: Account,
        amount: u128,
        nonce: u64,
    ) -> TransactionSigned {
        TransactionBuilder::default()
            .signer(Self::decode_private_key(from))
            .chain_id(self.provider.chain_spec().chain_id())
            .to(to.address())
            .nonce(nonce)
            .value(amount)
            .gas_limit(21_000)
            .max_fee_per_gas(1_000_000_000)
            .max_priority_fee_per_gas(1_000_000_000)
            .into_eip1559()
    }

    /// Send a flashblock through the harness.
    pub async fn send_flashblock(&self, flashblock: FlashBlock) {
        self.node
            .send_flashblock(flashblock)
            .await
            .expect("flashblocks channel should accept payload");
        sleep(Duration::from_millis(SLEEP_TIME)).await;
    }

    /// Build a new canonical block without processing.
    pub async fn new_canonical_block_without_processing(
        &mut self,
        user_transactions: Vec<TransactionSigned>,
    ) -> RecoveredBlock<Block> {
        let previous_tip =
            self.provider.best_block_number().expect("able to read best block number");
        let txs: Vec<Bytes> =
            user_transactions.into_iter().map(|tx| tx.encoded_2718().into()).collect();
        self.node.build_block_from_transactions(txs).await.expect("able to build block");
        let target_block_number = previous_tip + 1;

        let block = self
            .provider
            .block(BlockHashOrNumber::Number(target_block_number))
            .expect("able to load block")
            .expect("new canonical block should be available after building payload");

        block.try_into_recovered().expect("able to recover newly built block")
    }

    /// Build a new canonical block with processing.
    pub async fn new_canonical_block(&mut self, user_transactions: Vec<TransactionSigned>) {
        let block = self.new_canonical_block_without_processing(user_transactions).await;
        self.flashblocks.on_canonical_block_received(&block);
        sleep(Duration::from_millis(SLEEP_TIME)).await;
    }
}

/// Test helper for building flashblocks.
#[derive(Debug)]
pub struct FlashblockBuilder<'a> {
    /// The transactions to include in the flashblock.
    transactions: Vec<Bytes>,
    /// The receipts to include in the flashblock.
    receipts: HashMap<B256, Receipt>,
    /// The harness to use for building the flashblock.
    harness: &'a FlashblocksBuilderTestHarness,
    /// The canonical block number to use for the flashblock.
    canonical_block_number: Option<BlockNumber>,
    /// The index of the flashblock.
    index: u64,
    /// The builder's inclusion fee to carry in the metadata.
    inclusion_fee: Option<InclusionFee>,
}

impl<'a> FlashblockBuilder<'a> {
    /// Create a new base flashblock builder (index 0).
    pub fn new_base(harness: &'a FlashblocksBuilderTestHarness) -> Self {
        Self::new(harness, 0)
    }

    /// Create a new flashblock builder for a given index.
    pub fn new(harness: &'a FlashblocksBuilderTestHarness, index: u64) -> Self {
        Self {
            canonical_block_number: None,
            transactions: Vec::new(),
            receipts: HashMap::default(),
            harness,
            index,
            inclusion_fee: None,
        }
    }

    /// Carry the builder's inclusion fee in the flashblock metadata.
    pub const fn with_inclusion_fee(&mut self, inclusion_fee: InclusionFee) -> &mut Self {
        self.inclusion_fee = Some(inclusion_fee);
        self
    }

    /// Set the receipts for the flashblock.
    pub fn with_receipts(&mut self, receipts: HashMap<B256, Receipt>) -> &mut Self {
        self.receipts = receipts;
        self
    }

    /// Set the transactions for the flashblock.
    pub fn with_transactions(&mut self, transactions: Vec<TransactionSigned>) -> &mut Self {
        assert_ne!(self.index, 0, "Cannot set txns for initial flashblock");
        self.transactions.clear();

        let mut cumulative_gas_used = 0;
        for txn in &transactions {
            cumulative_gas_used += txn.gas_limit();
            self.transactions.push(txn.encoded_2718().into());
            self.receipts.insert(
                *txn.tx_hash(),
                Receipt {
                    tx_type: alloy_consensus::TxType::Eip1559,
                    success: true,
                    cumulative_gas_used,
                    logs: vec![],
                },
            );
        }
        self
    }

    /// Set the canonical block number for the flashblock.
    pub const fn with_canonical_block_number(&mut self, num: BlockNumber) -> &mut Self {
        self.canonical_block_number = Some(num);
        self
    }

    /// Build the flashblock.
    pub fn build(&self) -> FlashBlock {
        let current_block = self.harness.node.latest_block();
        let canonical_block_num =
            self.canonical_block_number.unwrap_or_else(|| current_block.number) + 1;
        let timestamp = current_block.timestamp + 2;

        let base = (self.index == 0).then(|| ExecutionPayloadBaseV1 {
            parent_beacon_block_root: current_block.parent_beacon_block_root.unwrap_or_default(),
            parent_hash: self
                .harness
                .provider
                .block_hash(canonical_block_num - 1)
                .expect("able to read a block hash")
                .unwrap_or(UNKNOWN_PARENT),
            fee_recipient: Address::random(),
            prev_randao: B256::random(),
            block_number: canonical_block_num,
            gas_limit: current_block.gas_limit,
            timestamp,
            extra_data: Bytes::new(),
            base_fee_per_gas: U256::from(100),
            slot_number: Some(slot_number_at(timestamp)),
        });

        FlashBlock {
            payload_id: PayloadId::default(),
            index: self.index,
            base,
            diff: ExecutionPayloadFlashblockDeltaV1 {
                state_root: B256::default(),
                receipts_root: B256::default(),
                block_hash: B256::default(),
                gas_used: 0,
                withdrawals: Vec::new(),
                logs_bloom: Default::default(),
                transactions: self.transactions.clone(),
                blob_gas_used: 0,
                excess_blob_gas: 0,
                requests: None,
            },
            metadata: Metadata {
                block_number: canonical_block_num,
                receipts: self.receipts.clone(),
                new_account_balances: HashMap::default(),
                inclusion_fee: self.inclusion_fee.clone(),
                sealed: false,
            },
        }
    }
}
