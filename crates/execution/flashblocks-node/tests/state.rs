//! Canonical-block / flashblock state reconciliation tests.

#[cfg(test)]
mod tests {
    use alloy_consensus::{
        BlockBody, BlockHeader, Header, Transaction, TxType, transaction::SignerRecoverable,
    };
    use alloy_eips::{
        BlockHashOrNumber, BlockNumberOrTag, Encodable2718, eip4895::Withdrawal,
        eip7685::EMPTY_REQUESTS_HASH, eip7928::EMPTY_BLOCK_ACCESS_LIST_HASH,
    };
    use alloy_genesis::Genesis;
    use alloy_primitives::{
        Address, B256, BlockNumber, Bytes, TxKind, U256, address, b256, map::foldhash::HashMap,
    };
    use alloy_provider::network::BlockResponse;
    use alloy_rpc_types_engine::PayloadId;
    use alloy_sol_types::SolCall;
    use ethgas_flashblocks_node::test_harness::UNKNOWN_PARENT;
    use ethgas_node_runner::test_utils::{PendingProbe, slot_number_at};
    use ethgas_reth_flashblocks::{
        FlashblocksAPI, FlashblocksReceiver, FlashblocksState, PendingBlocksAPI,
        payload::{
            ExecutionPayloadBaseV1, ExecutionPayloadFlashblockDeltaV1, FlashBlock, Metadata,
        },
    };
    use evm2::evm::AccountInfo;
    use reth_chain_state::{ExecutedBlock, NewCanonicalChain};
    use reth_chainspec::{ChainSpec, EthChainSpec, EthereumHardforks};
    use reth_db::{DatabaseEnv, test_utils::TempDatabase};
    use reth_evm::database::StateProviderDatabase;
    use reth_network_p2p::sync::NoopSyncStateUpdater;
    use reth_node_api::NodeTypesWithDBAdapter;
    use reth_provider::{AccountReader, BlockHashReader, BlockNumReader, BlockReader};
    use reth_transaction_pool::test_utils::TransactionBuilder;
    use reth_trie_common::{
        HashedPostState, KeccakKeyHasher, SortedTrieData, updates::TrieUpdates,
    };
    use std::str::FromStr;

    use reth_ethereum_primitives::{Block as EthBlock, Receipt, TransactionSigned};
    use reth_evm::{ConfigureEvm, execute::Executor};
    use reth_evm_ethereum::EthEvmConfig;
    use reth_node_ethereum::EthereumNode;
    use reth_primitives_traits::{Account, Block, RecoveredBlock, SealedHeader};
    use reth_provider::{
        BlockWriter, ChainSpecProvider, ExecutionOutcome, LatestStateProviderRef, ProviderFactory,
        StateProvider, StateProviderFactory, providers::BlockchainProvider,
        test_utils::create_test_provider_factory_with_node_types,
    };
    use std::{sync::Arc, time::Duration};
    use tokio::time::sleep;

    /// Sign the one transaction every base flashblock carries, a key per block number, so no
    /// transaction repeats across the blocks of a pending span and each stays valid whichever of
    /// those blocks the chain keeps. The first four accounts of the standard test mnemonic, funded
    /// at genesis and never a `User`.
    const BASE_SIGNERS: [B256; 4] = [
        b256!("0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"),
        b256!("0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d"),
        b256!("0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a"),
        b256!("0x7c852118294e51e653712a81e05800f419141751be58f605c371e15141b007a6"),
    ];

    const BASE_TRANSFER_RECIPIENT: Address = address!("0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef");

    /// Signs for an account that genesis does not fund.
    const UNFUNDED_SIGNER: B256 = B256::repeat_byte(0x42);

    // The amount of time to wait (in milliseconds) after sending a new flashblock or canonical
    // block so it can be processed by the state processor
    const SLEEP_TIME: u64 = 10;

    #[derive(Eq, PartialEq, Debug, Hash, Clone, Copy)]
    enum User {
        Alice,
        Bob,
        Charlie,
    }

    type NodeTypes = NodeTypesWithDBAdapter<EthereumNode, Arc<TempDatabase<DatabaseEnv>>>;

    #[derive(Debug, Clone)]
    struct TestHarness {
        flashblocks: Arc<FlashblocksState>,
        provider: BlockchainProvider<NodeTypes>,
        factory: ProviderFactory<NodeTypes>,
        user_to_address: HashMap<User, Address>,
        user_to_private_key: HashMap<User, B256>,
    }

    impl TestHarness {
        fn address(&self, u: User) -> Address {
            assert!(self.user_to_address.contains_key(&u));
            self.user_to_address[&u]
        }

        fn signer(&self, u: User) -> B256 {
            assert!(self.user_to_private_key.contains_key(&u));
            self.user_to_private_key[&u]
        }

        fn current_canonical_block(&self) -> RecoveredBlock<EthBlock> {
            let latest_block_num =
                self.provider.last_block_number().expect("should be a latest block");

            self.provider
                .block(BlockHashOrNumber::Number(latest_block_num))
                .expect("able to load block")
                .expect("block exists")
                .try_into_recovered()
                .expect("able to recover block")
        }

        fn canonical_account(&self, u: User) -> Account {
            let latest_block_num =
                self.provider.last_block_number().expect("should be a latest block");

            self.provider
                .state_by_block_number_or_tag(BlockNumberOrTag::Number(latest_block_num))
                .expect("can get state at canonical tip")
                .basic_account(&self.address(u))
                .expect("can lookup account state")
                .expect("should be existing account state")
        }

        fn account_state(&self, u: User) -> Account {
            let basic_account = self.canonical_account(u);
            let pending = self.flashblocks.get_pending_blocks();

            let nonce = pending
                .as_ref()
                .and_then(|pending| {
                    pending.bundle_state().account(&self.address(u))?.account_info()
                })
                .map_or(basic_account.nonce, |info| info.nonce);
            let balance = pending.get_balance(self.address(u)).unwrap_or(basic_account.balance);

            Account { nonce, balance, bytecode_hash: basic_account.bytecode_hash }
        }

        fn pending_account(&self, u: User) -> Option<AccountInfo> {
            self.pending_account_at(self.address(u))
        }

        /// The account as pending execution left it; `None` when pending execution never touched
        /// it.
        fn pending_account_at(&self, address: Address) -> Option<AccountInfo> {
            let pending = self.flashblocks.get_pending_blocks();
            let bundle = pending.as_ref().expect("a snapshot is published").bundle_state();
            bundle.account(&address).and_then(|account| account.account_info())
        }

        fn pending_storage(&self, address: Address, slot: U256) -> Option<U256> {
            let pending = self.flashblocks.get_pending_blocks();
            let bundle = pending.as_ref().expect("a snapshot is published").bundle_state();
            bundle.account(&address).and_then(|account| account.storage_slot(slot))
        }

        fn build_base_transaction(&self, block_number: BlockNumber) -> TransactionSigned {
            TransactionBuilder::default()
                .signer(BASE_SIGNERS[block_number as usize % BASE_SIGNERS.len()])
                .chain_id(self.provider.chain_spec().chain_id())
                .to(BASE_TRANSFER_RECIPIENT)
                .nonce(0)
                // No value: on this chain's rules a value transfer that creates the recipient's
                // account costs more than 21,000 gas, and the fixture's receipt says it succeeds.
                .value(0)
                .gas_limit(21_000)
                .max_fee_per_gas(2_000_000_000)
                .into_eip1559()
        }

        fn build_transaction_to_send_eth(
            &self,
            from: User,
            to: User,
            amount: u128,
        ) -> TransactionSigned {
            TransactionBuilder::default()
                .signer(self.signer(from))
                .chain_id(self.provider.chain_spec().chain_id())
                .to(self.address(to))
                .nonce(self.account_state(from).nonce)
                .value(amount)
                .gas_limit(21_000)
                .max_fee_per_gas(2_000_000_000) // 2 gwei
                .into_eip1559()
        }

        fn build_transaction_to_send_eth_with_nonce(
            &self,
            from: User,
            to: User,
            amount: u128,
            nonce: u64,
        ) -> TransactionSigned {
            TransactionBuilder::default()
                .signer(self.signer(from))
                .chain_id(self.provider.chain_spec().chain_id())
                .to(self.address(to))
                .nonce(nonce)
                .value(amount)
                .gas_limit(21_000)
                .max_fee_per_gas(2_000_000_000) // 2 gwei
                .into_eip1559()
        }

        fn build_deployment_transaction(
            &self,
            from: User,
            bytecode: Bytes,
            nonce: u64,
        ) -> TransactionSigned {
            let mut builder = TransactionBuilder::default()
                .signer(self.signer(from))
                .chain_id(self.provider.chain_spec().chain_id())
                .nonce(nonce)
                .value(0)
                .gas_limit(1_000_000)
                .max_fee_per_gas(2_000_000_000)
                .input(bytecode);
            builder.to = TxKind::Create;
            builder.into_eip1559()
        }

        fn build_contract_call(
            &self,
            from: User,
            to: Address,
            calldata: Bytes,
            nonce: u64,
        ) -> TransactionSigned {
            TransactionBuilder::default()
                .signer(self.signer(from))
                .chain_id(self.provider.chain_spec().chain_id())
                .to(to)
                .nonce(nonce)
                .value(0)
                .gas_limit(1_000_000)
                .max_fee_per_gas(2_000_000_000)
                .input(calldata)
                .into_eip1559()
        }

        async fn send_flashblock(&self, flashblock: FlashBlock) {
            self.flashblocks.on_flashblock_received(flashblock);
            sleep(Duration::from_millis(SLEEP_TIME)).await;
        }

        /// A child of `parent`. A test knows its hash before the node has the block.
        fn build_canonical_block(
            &self,
            parent: &RecoveredBlock<EthBlock>,
            transactions: Vec<TransactionSigned>,
        ) -> RecoveredBlock<EthBlock> {
            let timestamp = parent.header().timestamp() + 2;
            let chain_spec = self.provider.chain_spec();
            let amsterdam = chain_spec.is_amsterdam_active_at_timestamp(timestamp);

            EthBlock::new_sealed(
                SealedHeader::new_unhashed(Header {
                    parent_beacon_block_root: Some(parent.hash()),
                    parent_hash: parent.hash(),
                    number: parent.number() + 1,
                    timestamp,
                    gas_limit: parent.header().gas_limit(),
                    excess_blob_gas: parent.header().excess_blob_gas,
                    requests_hash: chain_spec
                        .is_prague_active_at_timestamp(timestamp)
                        .then_some(EMPTY_REQUESTS_HASH),
                    // A placeholder: nothing here validates the hash, and an Amsterdam header must
                    // carry one.
                    block_access_list_hash: amsterdam.then_some(EMPTY_BLOCK_ACCESS_LIST_HASH),
                    slot_number: amsterdam.then(|| slot_number_at(timestamp)),
                    ..Header::default()
                }),
                BlockBody { transactions, ommers: vec![], withdrawals: None },
            )
            .try_recover()
            .expect("able to recover block")
        }

        /// Executes `block` on the canonical tip, which must be its parent, and makes `block` the
        /// canonical tip. The state processor is not notified.
        fn commit_canonical_block(&self, block: &RecoveredBlock<EthBlock>) {
            let provider = self.factory.provider().unwrap();

            // Execute the block to produce a block execution output
            let mut block_execution_output = EthEvmConfig::ethereum(self.provider.chain_spec())
                .batch_executor(StateProviderDatabase::new(
                    LatestStateProviderRef::new(&provider).into_evm_state_provider(),
                ))
                .execute(block)
                .unwrap();

            block_execution_output.state.reverts.sort();

            let execution_outcome = ExecutionOutcome {
                bundle: block_execution_output.state.clone(),
                receipts: vec![block_execution_output.receipts.clone()],
                first_block: block.number,
                requests: vec![block_execution_output.requests.clone()],
            };

            let hashed_state = HashedPostState::from_bundle_state::<KeccakKeyHasher>(
                block_execution_output.state.state(),
            );

            // Commit the block's execution outcome to the database
            let provider_rw = self.factory.provider_rw().unwrap();
            provider_rw
                .append_blocks_with_state(
                    vec![block.clone()],
                    &execution_outcome,
                    hashed_state.clone().into_sorted(),
                )
                .unwrap();
            provider_rw.commit().unwrap();

            // Advance the `BlockchainProvider`'s in-memory canonical state so `latest()` (and hence
            // `basic_account`) reflects the new block. Under reth v2 the manual `provider_rw`
            // commit alone does not update the in-memory head, leaving canonical reads
            // stale at genesis.
            let executed = ExecutedBlock::new(
                Arc::new(block.clone()),
                Arc::new(block_execution_output),
                SortedTrieData::new(
                    Arc::new(hashed_state.into_sorted()),
                    Arc::new(TrieUpdates::default().into_sorted()),
                ),
            );
            self.provider
                .canonical_in_memory_state()
                .update_chain(NewCanonicalChain::Commit { new: vec![executed] });

            // `update_chain` only fills the in-memory block map. The canonical head lives in the
            // chain info tracker, which is what `best_block_number()` reports, so set it too or
            // every tip read stays at genesis.
            self.provider
                .canonical_in_memory_state()
                .set_canonical_head(block.clone_sealed_header());
        }

        #[allow(clippy::needless_pass_by_ref_mut)]
        async fn new_canonical_block_without_processing(
            &mut self,
            user_transactions: Vec<TransactionSigned>,
        ) -> RecoveredBlock<EthBlock> {
            let block =
                self.build_canonical_block(&self.current_canonical_block(), user_transactions);
            self.commit_canonical_block(&block);

            // NOTE: this method intentionally does NOT notify the StateProcessor
            // (`on_canonical_block_received`). It only commits the block to the underlying chain so
            // tests can reproduce the race where `latest` advanced but pending state is not yet
            // reconciled. The `new_canonical_block` wrapper performs the notification.
            block
        }

        /// Tells the state processor that `block` is canonical.
        async fn notify_canonical_block(&self, block: &RecoveredBlock<EthBlock>) {
            self.flashblocks.on_canonical_block_received(block);
            sleep(Duration::from_millis(SLEEP_TIME)).await;
        }

        async fn new_canonical_block(&mut self, user_transactions: Vec<TransactionSigned>) {
            let block = self.new_canonical_block_without_processing(user_transactions).await;
            self.notify_canonical_block(&block).await;
        }

        fn new() -> Self {
            // Use correct private keys from standard test mnemonic: "test test test test test test
            // test test test test test junk"
            let alice_signer =
                b256!("0x47e179ec197488593b187f80a00eb0da91f1b9d0b13f8733639f19c30a34926a"); // Account 4: 0x15d34aaf54267db7d7c367839aaf71a00a2c6a65
            let bob_signer =
                b256!("0x47c99abed3324a2707c28affff1267e45918ec8c3f20b8aa892e8b065d2942dd"); // Account 13: 0x1cbd3b2770909d4e10f157cabc84c7264073c9ec
            let charlie_signer =
                b256!("0xdbda1821b80551c9d65939329250298aa3472ba22feea921c0cf5d620ea67b97"); // Account 8: 0x23618e81e3f5cdf7f54c3d65f7fbc0abf5b21e8f

            let alice = address!("15d34aaf54267db7d7c367839aaf71a00a2c6a65");
            let bob = address!("1cbd3b2770909d4e10f157cabc84c7264073c9ec");
            let charlie = address!("23618e81e3f5cdf7f54c3d65f7fbc0abf5b21e8f");

            let genesis: Genesis =
                serde_json::from_str(include_str!("assets/genesis.json")).unwrap();
            let chainspec = Arc::new(ChainSpec::from_genesis(genesis));
            let factory = create_test_provider_factory_with_node_types::<EthereumNode>(chainspec);
            assert!(reth_db_common::init::init_genesis(&factory).is_ok());

            let provider =
                BlockchainProvider::new(factory.clone()).expect("able to setup provider");

            let block = provider
                .block(BlockHashOrNumber::Number(0))
                .expect("able to load block")
                .expect("block exists")
                .try_into_recovered()
                .expect("able to recover block");

            let flashblocks = Arc::new(FlashblocksState::new(3));
            flashblocks.start(provider.clone(), NoopSyncStateUpdater::default());

            flashblocks.on_canonical_block_received(&block);

            Self {
                factory,
                flashblocks,
                provider,
                user_to_address: {
                    let mut res = HashMap::default();
                    res.insert(User::Alice, alice);
                    res.insert(User::Bob, bob);
                    res.insert(User::Charlie, charlie);
                    res
                },
                user_to_private_key: {
                    let mut res = HashMap::default();
                    res.insert(User::Alice, alice_signer);
                    res.insert(User::Bob, bob_signer);
                    res.insert(User::Charlie, charlie_signer);
                    res
                },
            }
        }
    }

    struct FlashblockBuilder {
        transactions: Vec<Bytes>,
        receipts: HashMap<B256, Receipt>,
        withdrawals: Vec<Withdrawal>,
        harness: TestHarness,
        canonical_block_number: Option<BlockNumber>,
        parent_hash: Option<B256>,
        index: u64,
        payload_id: PayloadId,
        sealed: bool,
        block_hash: B256,
    }

    impl FlashblockBuilder {
        fn new_base(harness: &TestHarness) -> Self {
            Self::new(harness, 0)
        }
        fn new(harness: &TestHarness, index: u64) -> Self {
            Self {
                canonical_block_number: None,
                parent_hash: None,
                transactions: Vec::new(),
                receipts: HashMap::default(),
                withdrawals: Vec::new(),
                harness: harness.clone(),
                index,
                payload_id: PayloadId::default(),
                sealed: false,
                block_hash: B256::ZERO,
            }
        }

        fn with_receipts(&mut self, receipts: HashMap<B256, Receipt>) -> &mut Self {
            self.receipts = receipts;
            self
        }

        /// The block's withdrawals. The producer sends all of them in every flashblock.
        fn with_withdrawals(&mut self, withdrawals: Vec<Withdrawal>) -> &mut Self {
            self.withdrawals = withdrawals;
            self
        }

        /// Makes this the seal flashblock of its block, which the builder sealed as `block_hash`.
        const fn sealed(&mut self, block_hash: B256) -> &mut Self {
            self.sealed = true;
            self.block_hash = block_hash;
            self
        }

        fn with_transactions(&mut self, transactions: Vec<TransactionSigned>) -> &mut Self {
            assert_ne!(self.index, 0, "Cannot set txns for initial flashblock");
            self.transactions.clear();

            let mut cumulative_gas_used = 21000;
            for txn in &transactions {
                cumulative_gas_used += txn.gas_limit();
                self.transactions.push(txn.encoded_2718().into());
                self.receipts.insert(
                    *txn.hash(),
                    Receipt {
                        tx_type: TxType::Eip1559,
                        success: true,
                        cumulative_gas_used,
                        logs: vec![],
                    },
                );
            }
            self
        }

        fn with_canonical_block_number(&mut self, num: BlockNumber) -> &mut Self {
            self.canonical_block_number = Some(num);
            self
        }

        const fn with_payload_id(&mut self, payload_id: PayloadId) -> &mut Self {
            self.payload_id = payload_id;
            self
        }

        /// The parent that the base declares. Without it, the base declares the canonical block
        /// below its block, or [`UNKNOWN_PARENT`] when the node does not have that block.
        const fn with_parent_hash(&mut self, parent_hash: B256) -> &mut Self {
            self.parent_hash = Some(parent_hash);
            self
        }

        fn build(&self) -> FlashBlock {
            let current_block = self.harness.current_canonical_block();
            let canonical_block_num =
                self.canonical_block_number.unwrap_or_else(|| current_block.number) + 1;

            let mut transactions = self.transactions.clone();
            let mut receipts = self.receipts.clone();
            if self.index == 0 {
                let base_tx = self.harness.build_base_transaction(canonical_block_num);
                receipts.insert(
                    *base_tx.tx_hash(),
                    Receipt {
                        tx_type: TxType::Eip1559,
                        success: true,
                        cumulative_gas_used: 21000,
                        logs: vec![],
                    },
                );
                transactions.insert(0, base_tx.encoded_2718().into());
            }

            let timestamp = current_block.timestamp + 2;
            let base = (self.index == 0).then(|| ExecutionPayloadBaseV1 {
                parent_beacon_block_root: current_block.hash(),
                parent_hash: self.parent_hash.unwrap_or_else(|| {
                    self.harness
                        .provider
                        .block_hash(canonical_block_num - 1)
                        .expect("able to read a block hash")
                        .unwrap_or(UNKNOWN_PARENT)
                }),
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
                payload_id: self.payload_id,
                index: self.index,
                base,
                diff: ExecutionPayloadFlashblockDeltaV1 {
                    state_root: B256::default(),
                    receipts_root: B256::default(),
                    block_hash: self.block_hash,
                    gas_used: 0,
                    withdrawals: self.withdrawals.clone(),
                    logs_bloom: Default::default(),
                    transactions,
                    blob_gas_used: 0,
                    excess_blob_gas: 0,
                    requests: None,
                },
                metadata: Metadata {
                    block_number: canonical_block_num,
                    receipts,
                    new_account_balances: HashMap::default(),
                    inclusion_fee: None,
                    sealed: self.sealed,
                },
            }
        }
    }

    #[tokio::test]
    async fn test_pending_state_persisted_across_flashblocks() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;
        assert_eq!(
            test.flashblocks
                .get_pending_blocks()
                .get_block(true)
                .expect("block is built")
                .transactions
                .len(),
            1
        );

        assert!(test.pending_account(User::Alice).is_none());

        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    100_000,
                )])
                .build(),
        )
        .await;

        let pending = test.flashblocks.get_pending_blocks().get_block(true);
        assert!(pending.is_some());
        let pending = pending.unwrap();
        assert_eq!(pending.transactions.len(), 2);

        assert_eq!(test.pending_account(User::Alice).expect("the sender is touched").nonce, 1);
        assert_eq!(
            test.pending_account(User::Bob).expect("the receiver is touched").balance,
            U256::from_str("1000000000000000000100000").unwrap() /* Genesis balance (1M ETH) +
                                                                  * 100k wei received */
        );

        test.send_flashblock(FlashblockBuilder::new(&test, 2).build()).await;

        assert_eq!(test.pending_account(User::Alice).expect("the sender is touched").nonce, 1);
        assert_eq!(
            test.pending_account(User::Bob).expect("the receiver is touched").balance,
            U256::from_str("1000000000000000000100000").unwrap() /* Genesis balance (1M ETH) +
                                                                  * 100k wei received */
        );
    }

    #[tokio::test]
    async fn test_pending_state_persisted_across_blocks() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        // Funded only by a withdrawal of the first block. Its tip equals its fee cap, so it pays
        // the cap, 1,000 wei, for each unit of gas at every base fee up to the cap.
        let spend = TransactionBuilder::default()
            .signer(UNFUNDED_SIGNER)
            .chain_id(test.provider.chain_spec().chain_id())
            .to(test.address(User::Charlie))
            .nonce(0)
            .value(1_000)
            .gas_limit(21_000)
            .max_fee_per_gas(1_000)
            .max_priority_fee_per_gas(1_000)
            .into_eip1559();
        let withdrawn = spend.recover_signer().expect("a signed transaction");
        let withdrawal =
            Withdrawal { index: 0, validator_index: 0, address: withdrawn, amount: 1_000_000 };

        let initial_base =
            FlashblockBuilder::new_base(&test).with_withdrawals(vec![withdrawal]).build();
        let initial_block_number = initial_base.metadata.block_number;
        test.send_flashblock(initial_base).await;
        assert_eq!(
            test.flashblocks
                .get_pending_blocks()
                .get_block(true)
                .expect("block is built")
                .transactions
                .len(),
            1
        );

        assert!(test.pending_account(User::Alice).is_none());

        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_withdrawals(vec![withdrawal])
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    100_000,
                )])
                .build(),
        )
        .await;

        let pending = test.flashblocks.get_pending_blocks().get_block(true);
        assert!(pending.is_some());
        let pending = pending.unwrap();
        assert_eq!(pending.transactions.len(), 2);

        assert_eq!(test.pending_account(User::Alice).expect("the sender is touched").nonce, 1);
        assert_eq!(
            test.pending_account(User::Bob).expect("the receiver is touched").balance,
            U256::from_str("1000000000000000000100000").unwrap() /* Genesis balance (1M ETH) +
                                                                  * 100k wei received */
        );
        assert_eq!(
            test.pending_account_at(withdrawn),
            None,
            "a block's withdrawals come after its last transaction"
        );

        let sealed_hash = B256::repeat_byte(0x01);
        test.send_flashblock(
            FlashblockBuilder::new(&test, 2)
                .with_withdrawals(vec![withdrawal])
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Charlie,
                    User::Alice,
                    1_000,
                )])
                .sealed(sealed_hash)
                .build(),
        )
        .await;
        assert_eq!(
            test.pending_account_at(withdrawn).map(|account| account.balance),
            Some(withdrawal.amount_wei()),
            "the seal flashblock finishes its block"
        );

        test.send_flashblock(
            FlashblockBuilder::new(&test, 3)
                .with_withdrawals(vec![withdrawal])
                .with_transactions(vec![test.build_transaction_to_send_eth_with_nonce(
                    User::Charlie,
                    User::Alice,
                    1_000,
                    1,
                )])
                .build(),
        )
        .await;
        assert_eq!(
            test.flashblocks
                .get_pending_blocks()
                .get_block(true)
                .expect("block")
                .transactions
                .len(),
            3,
            "a flashblock after the seal flashblock of its stream changes nothing"
        );

        // The second block declares the sealed first block, which the node does not have yet.
        test.send_flashblock(
            FlashblockBuilder::new_base(&test)
                .with_canonical_block_number(initial_block_number)
                .with_parent_hash(sealed_hash)
                .build(),
        )
        .await;

        assert_eq!(
            test.flashblocks
                .get_pending_blocks()
                .get_block(true)
                .expect("the second block runs at once on the sealed first block")
                .transactions
                .len(),
            1
        );
        assert_eq!(
            test.flashblocks
                .get_pending_blocks()
                .get_block(true)
                .expect("block is built")
                .header
                .number,
            initial_block_number + 1
        );

        assert_eq!(
            test.pending_account(User::Alice).expect("the first block touched the sender").nonce,
            1,
            "the second block's base carries the first block's state"
        );
        assert_eq!(
            test.pending_account_at(withdrawn).map(|account| account.balance),
            Some(withdrawal.amount_wei()),
            "the second block executes on the first block's withdrawals"
        );

        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_canonical_block_number(initial_block_number)
                .with_transactions(vec![
                    test.build_transaction_to_send_eth(User::Alice, User::Bob, 100_000),
                    spend,
                ])
                .build(),
        )
        .await;

        assert_eq!(test.pending_account(User::Alice).expect("the sender is touched").nonce, 2);
        assert_eq!(
            test.pending_account(User::Bob).expect("the receiver is touched").balance,
            // Pending blocks stack: Bob received 100k in block N and another 100k in block N+1.
            U256::from(1000000000000000000200000u128)
        );
        let spent = test.pending_account_at(withdrawn).expect("the withdrawal funded the account");
        assert_eq!(spent.nonce, 1);
        assert_eq!(spent.balance, withdrawal.amount_wei() - U256::from(1_000 + 21_000 * 1_000));

        test.send_flashblock(
            FlashblockBuilder::new(&test, 2)
                .with_canonical_block_number(initial_block_number)
                .build(),
        )
        .await;

        assert_eq!(
            test.pending_account_at(withdrawn),
            Some(spent),
            "a later flashblock does not pay the withdrawal again"
        );
    }

    /// A canonical block 1 replaces our pending block 1. The pending block 2 declares our block 1,
    /// so it can never land on the canonical one, and the node drops the whole pending state.
    #[tokio::test]
    async fn test_a_reorg_drops_the_pending_state_on_the_replaced_block() {
        reth_tracing::init_test_tracing();
        let mut test = TestHarness::new();

        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;
        assert_eq!(
            test.flashblocks
                .get_pending_blocks()
                .get_block(true)
                .expect("block is built")
                .transactions
                .len(),
            1
        );
        assert!(test.pending_account(User::Alice).is_none());

        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    100_000,
                )])
                .build(),
        )
        .await;
        let pending = test.flashblocks.get_pending_blocks().get_block(true);
        assert!(pending.is_some());
        let pending = pending.unwrap();
        assert_eq!(pending.transactions.len(), 2);

        assert_eq!(test.pending_account(User::Alice).expect("the sender is touched").nonce, 1);
        assert_eq!(
            test.pending_account(User::Bob).expect("the receiver is touched").balance,
            U256::from_str("1000000000000000000100000").unwrap() /* Genesis balance (1M ETH) +
                                                                  * 100k wei received */
        );

        // Block 2 declares our block 1, which the node does not have.
        test.send_flashblock(
            FlashblockBuilder::new_base(&test).with_canonical_block_number(1).build(),
        )
        .await;
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_canonical_block_number(1)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    100_000,
                )])
                .build(),
        )
        .await;
        let pending = test.flashblocks.get_pending_blocks().get_block(true);
        assert!(pending.is_some());
        let pending = pending.unwrap();
        assert_eq!(pending.transactions.len(), 2);

        assert_eq!(test.pending_account(User::Alice).expect("the sender is touched").nonce, 2);
        assert_eq!(
            test.pending_account(User::Bob).expect("the receiver is touched").balance,
            // Pending blocks stack: Bob received 100k in block N and another 100k in block N+1.
            U256::from(1000000000000000000200000u128)
        );

        test.new_canonical_block(vec![test.build_transaction_to_send_eth_with_nonce(
            User::Alice,
            User::Bob,
            100,
            0,
        )])
        .await;

        assert!(
            test.flashblocks.get_pending_blocks().is_none(),
            "block 2 declares our block 1, not the canonical block 1"
        );
    }

    #[tokio::test]
    async fn test_missing_receipts_will_not_process() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;

        let current_block = test.flashblocks.get_pending_blocks().get_block(true);

        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    100,
                )])
                .with_receipts(HashMap::default()) // Clear the receipts
                .build(),
        )
        .await;

        let pending_block = test.flashblocks.get_pending_blocks().get_block(true);

        // When the flashblock is invalid, the chain doesn't progress
        let current = current_block.unwrap();
        let pending = pending_block.unwrap();
        assert_eq!(pending.header.number, current.header.number);
        assert_eq!(pending.transactions, current.transactions);
    }

    /// A flashblock whose wire receipts report a falling cumulative gas is rejected, and the
    /// processor goes on to apply the next valid flashblock.
    #[tokio::test]
    async fn test_a_falling_cumulative_gas_rejects_the_flashblock() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();
        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;

        let transfer = test.build_transaction_to_send_eth(User::Alice, User::Bob, 100);
        let mut receipts = HashMap::default();
        receipts.insert(
            *transfer.tx_hash(),
            Receipt {
                tx_type: TxType::Eip1559,
                success: true,
                // Below the base transaction's 21000.
                cumulative_gas_used: 20_000,
                logs: vec![],
            },
        );
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_transactions(vec![transfer.clone()])
                .with_receipts(receipts)
                .build(),
        )
        .await;
        let pending = test.flashblocks.get_pending_blocks().get_block(true).expect("block");
        assert_eq!(pending.transactions.len(), 1, "the flashblock must be rejected");

        test.send_flashblock(
            FlashblockBuilder::new(&test, 1).with_transactions(vec![transfer]).build(),
        )
        .await;
        let pending = test.flashblocks.get_pending_blocks().get_block(true).expect("block");
        assert_eq!(pending.transactions.len(), 2, "the next valid flashblock must still apply");
    }

    #[tokio::test]
    async fn test_flashblock_for_new_canonical_block_clears_older_flashblocks_if_non_zero_index() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;

        let current_block =
            test.flashblocks.get_pending_blocks().get_block(true).expect("should be a block");

        assert_eq!(current_block.header().number, 1);
        assert_eq!(current_block.transactions.len(), 1);

        test.send_flashblock(
            FlashblockBuilder::new(&test, 1).with_canonical_block_number(100).build(),
        )
        .await;

        let current_block = test.flashblocks.get_pending_blocks().get_block(true);
        assert!(current_block.is_none());
    }

    #[tokio::test]
    async fn test_flashblock_for_new_canonical_block_works_if_sequential() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;

        let current_block =
            test.flashblocks.get_pending_blocks().get_block(true).expect("should be a block");

        assert_eq!(current_block.header().number, 1);
        assert_eq!(current_block.transactions.len(), 1);

        test.send_flashblock(
            FlashblockBuilder::new_base(&test).with_canonical_block_number(1).build(),
        )
        .await;

        let current_block =
            test.flashblocks.get_pending_blocks().get_block(true).expect("should be a block");

        assert_eq!(current_block.header().number, 2);
        assert_eq!(current_block.transactions.len(), 1);

        // Block 2 runs without the seal transactions of block 1, so a seal that comes now
        // cannot join block 1.
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1).sealed(B256::repeat_byte(0x01)).build(),
        )
        .await;

        let current_block = test
            .flashblocks
            .get_pending_blocks()
            .get_block(true)
            .expect("a late seal flashblock changes nothing");
        assert_eq!(current_block.header().number, 2);
    }

    #[tokio::test]
    async fn test_non_sequential_payload_clears_pending_state() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        assert!(test.flashblocks.get_pending_blocks().get_block(true).is_none());

        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;

        // Just the block info transaction
        assert_eq!(
            test.flashblocks
                .get_pending_blocks()
                .get_block(true)
                .expect("should be set")
                .transactions
                .len(),
            1
        );

        test.send_flashblock(
            FlashblockBuilder::new(&test, 3)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    100,
                )])
                .build(),
        )
        .await;

        assert!(test.flashblocks.get_pending_blocks().is_none());
    }

    #[tokio::test]
    async fn test_new_payload_for_the_same_block_replaces_pending_state() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    100,
                )])
                .build(),
        )
        .await;
        assert_eq!(test.pending_account(User::Alice).expect("the sender is touched").nonce, 1);

        let new_base =
            FlashblockBuilder::new_base(&test).with_payload_id(PayloadId::new([1; 8])).build();
        let new_fee_recipient = new_base.base.as_ref().expect("index 0 has a base").fee_recipient;
        test.send_flashblock(new_base).await;

        let pending = test.flashblocks.get_pending_blocks().get_block(true).expect("block");
        assert_eq!(pending.header.number, 1);
        assert_eq!(pending.header.beneficiary, new_fee_recipient);
        assert_eq!(pending.transactions.len(), 1);
        assert!(test.pending_account(User::Alice).is_none());

        // A late flashblock of the replaced payload changes nothing.
        test.send_flashblock(
            FlashblockBuilder::new(&test, 2)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Charlie,
                    User::Bob,
                    300,
                )])
                .build(),
        )
        .await;
        let pending = test.flashblocks.get_pending_blocks().get_block(true).expect("block");
        assert_eq!(
            pending.transactions.len(),
            1,
            "the late flashblock of the old payload is ignored"
        );

        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_payload_id(PayloadId::new([1; 8]))
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    200,
                )])
                .build(),
        )
        .await;
        assert_eq!(test.pending_account(User::Alice).expect("the new payload goes on").nonce, 1);

        // The node never saw the first flashblock of this payload. Its next flashblock must not
        // join the payload the node holds, and the builder has left that payload.
        test.send_flashblock(
            FlashblockBuilder::new(&test, 2)
                .with_payload_id(PayloadId::new([2; 8]))
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Charlie,
                    User::Bob,
                    400,
                )])
                .build(),
        )
        .await;
        assert!(test.flashblocks.get_pending_blocks().is_none());

        // Block 2 runs on the pending block 1, and the builder starts block 2 again. The restart
        // keeps block 1 below it, and nothing of the replaced stream of block 2.
        test.send_flashblock(
            FlashblockBuilder::new_base(&test).with_payload_id(PayloadId::new([3; 8])).build(),
        )
        .await;
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_payload_id(PayloadId::new([3; 8]))
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    500,
                )])
                .build(),
        )
        .await;
        test.send_flashblock(
            FlashblockBuilder::new_base(&test)
                .with_canonical_block_number(1)
                .with_payload_id(PayloadId::new([4; 8]))
                .build(),
        )
        .await;
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_canonical_block_number(1)
                .with_payload_id(PayloadId::new([4; 8]))
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Charlie,
                    User::Bob,
                    600,
                )])
                .build(),
        )
        .await;
        test.send_flashblock(
            FlashblockBuilder::new_base(&test)
                .with_canonical_block_number(1)
                .with_payload_id(PayloadId::new([5; 8]))
                .build(),
        )
        .await;

        let pending = test.flashblocks.get_pending_blocks().get_block(true).expect("block");
        assert_eq!(pending.header.number, 2);
        assert_eq!(pending.transactions.len(), 1, "only the new stream's base transaction");
        assert_eq!(
            test.pending_account(User::Alice).expect("block 1 stays below the restart").nonce,
            1
        );
        assert!(test.pending_account(User::Charlie).is_none(), "the replaced stream is gone");

        // The builder starts block 1 again. A late flashblock of block 2, which the builder built
        // on the old block 1, changes nothing.
        test.send_flashblock(
            FlashblockBuilder::new_base(&test).with_payload_id(PayloadId::new([6; 8])).build(),
        )
        .await;
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_canonical_block_number(1)
                .with_payload_id(PayloadId::new([5; 8]))
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Charlie,
                    User::Bob,
                    700,
                )])
                .build(),
        )
        .await;
        let pending =
            test.flashblocks.get_pending_blocks().get_block(true).expect("the new block 1 stays");
        assert_eq!(pending.header.number, 1);
    }

    #[tokio::test]
    async fn test_a_restarted_cached_payload_replays_alone() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        // Block 2 declares a block 1 that the node does not have yet, so its flashblocks wait in
        // the cache.
        let block_1 = test.build_canonical_block(&test.current_canonical_block(), vec![]);
        test.send_flashblock(
            FlashblockBuilder::new_base(&test)
                .with_canonical_block_number(1)
                .with_parent_hash(block_1.hash())
                .build(),
        )
        .await;
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_canonical_block_number(1)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    100,
                )])
                .build(),
        )
        .await;
        // The builder starts block 2 again.
        test.send_flashblock(
            FlashblockBuilder::new_base(&test)
                .with_canonical_block_number(1)
                .with_parent_hash(block_1.hash())
                .with_payload_id(PayloadId::new([3; 8]))
                .build(),
        )
        .await;
        assert!(test.flashblocks.get_pending_blocks().is_none());

        test.commit_canonical_block(&block_1);
        test.notify_canonical_block(&block_1).await;

        let pending = test
            .flashblocks
            .get_pending_blocks()
            .get_block(true)
            .expect("the new payload replayed");
        assert_eq!(pending.header.number, 2);
        assert_eq!(pending.transactions.len(), 1, "only the new payload's base transaction");
        assert!(test.pending_account(User::Alice).is_none());

        // After the replay, a late flashblock of the old payload still changes nothing.
        test.send_flashblock(
            FlashblockBuilder::new(&test, 2)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Charlie,
                    User::Bob,
                    100,
                )])
                .build(),
        )
        .await;
        let pending = test.flashblocks.get_pending_blocks().get_block(true).expect("block");
        assert_eq!(pending.transactions.len(), 1);
    }

    /// A new stream runs on the parent that it declares. The node takes a parent that it imported
    /// over its pending copy of that block. It holds a stream on a parent that it does not have,
    /// drops the pending state at once, and runs the stream when the parent arrives, also when
    /// the canonical notification of the parent is lost.
    #[tokio::test]
    async fn test_a_new_stream_on_an_unknown_parent_waits_for_it() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        // Our block 1 is pending when the node imports a block 1, whose notification is still
        // queued. Block 2 declares the imported block.
        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;
        let block_1 = test.build_canonical_block(&test.current_canonical_block(), vec![]);
        test.commit_canonical_block(&block_1);
        test.send_flashblock(
            FlashblockBuilder::new_base(&test).with_parent_hash(block_1.hash()).build(),
        )
        .await;
        assert_eq!(
            test.flashblocks.get_pending_blocks().get_canonical_block_number(),
            BlockNumberOrTag::Number(1),
            "block 2 runs on the imported block 1, not on the pending copy"
        );

        // Block 2 is sealed. Block 3 declares another block 2, which the node does not have.
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1).sealed(B256::repeat_byte(0x02)).build(),
        )
        .await;
        let other_block_2 = test.build_canonical_block(&block_1, vec![]);
        test.send_flashblock(
            FlashblockBuilder::new_base(&test)
                .with_canonical_block_number(2)
                .with_parent_hash(other_block_2.hash())
                .build(),
        )
        .await;
        assert!(
            test.flashblocks.get_pending_blocks().is_none(),
            "a stream on a parent that the node does not have drops the pending state at once"
        );

        // The node imports that block 2, and its notification is lost. The next flashblock of
        // block 3 runs the held stream.
        test.commit_canonical_block(&other_block_2);
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_canonical_block_number(2)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    100,
                )])
                .build(),
        )
        .await;
        let pending =
            test.flashblocks.get_pending_blocks().get_block(true).expect("the held stream runs");
        assert_eq!(pending.header.number, 3);
        assert_eq!(pending.transactions.len(), 2);
        assert_eq!(
            test.flashblocks.get_pending_blocks().get_canonical_block_number(),
            BlockNumberOrTag::Number(2)
        );
    }

    #[tokio::test]
    async fn test_duplicate_flashblock_ignored() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;

        let fb = FlashblockBuilder::new(&test, 1)
            .with_transactions(vec![test.build_transaction_to_send_eth(
                User::Alice,
                User::Bob,
                100_000,
            )])
            .build();

        test.send_flashblock(fb.clone()).await;
        let block = test.flashblocks.get_pending_blocks().get_block(true);

        test.send_flashblock(fb.clone()).await;
        let block_two = test.flashblocks.get_pending_blocks().get_block(true);

        assert_eq!(block, block_two);
    }

    #[tokio::test]
    async fn test_progress_canonical_blocks_without_flashblocks() {
        reth_tracing::init_test_tracing();
        let mut test = TestHarness::new();

        let genesis_block = test.current_canonical_block();
        assert_eq!(genesis_block.number, 0);
        assert_eq!(genesis_block.transaction_count(), 0);
        assert!(test.flashblocks.get_pending_blocks().get_block(true).is_none());

        test.new_canonical_block(vec![test.build_transaction_to_send_eth(
            User::Alice,
            User::Bob,
            100,
        )])
        .await;

        let block_one = test.current_canonical_block();
        assert_eq!(block_one.number, 1);
        assert_eq!(block_one.transaction_count(), 1);
        assert!(test.flashblocks.get_pending_blocks().get_block(true).is_none());

        test.new_canonical_block(vec![
            test.build_transaction_to_send_eth(User::Bob, User::Charlie, 100),
            test.build_transaction_to_send_eth(User::Charlie, User::Alice, 1000),
        ])
        .await;

        let block_two = test.current_canonical_block();
        assert_eq!(block_two.number, 2);
        assert_eq!(block_two.transaction_count(), 2);
        assert!(test.flashblocks.get_pending_blocks().get_block(true).is_none());
    }

    /// Verifies that transactions in flashblock N+1 can see state changes from flashblock N.
    ///
    /// This test catches database layering bugs where writes from earlier flashblocks
    /// aren't visible to later flashblock execution. The key is that flashblock 2's
    /// transaction uses nonce=1, which only succeeds if the execution layer sees
    /// flashblock 1's transaction (which used nonce=0).
    #[tokio::test]
    async fn test_sequential_nonces_across_flashblocks() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        // Send base flashblock
        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;

        // Flashblock 1: Alice sends to Bob with nonce 0
        let tx_nonce_0 =
            test.build_transaction_to_send_eth_with_nonce(User::Alice, User::Bob, 1000, 0);
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1).with_transactions(vec![tx_nonce_0]).build(),
        )
        .await;

        // Verify flashblock 1 was processed - Alice's pending nonce should now be 1
        let alice_state = test.account_state(User::Alice);
        assert_eq!(alice_state.nonce, 1, "After flashblock 1, Alice's pending nonce should be 1");

        // Flashblock 2: Alice sends to Charlie with nonce 1
        // This will FAIL if the execution layer can't see flashblock 1's state change
        let tx_nonce_1 =
            test.build_transaction_to_send_eth_with_nonce(User::Alice, User::Charlie, 2000, 1);
        test.send_flashblock(
            FlashblockBuilder::new(&test, 2).with_transactions(vec![tx_nonce_1]).build(),
        )
        .await;

        // Verify flashblock 2 was processed - Alice's pending nonce should now be 2
        let alice_state_after = test.account_state(User::Alice);
        assert_eq!(
            alice_state_after.nonce, 2,
            "After flashblock 2, Alice's pending nonce should be 2. \
             If this fails, the database layering may be preventing flashblock 2 \
             from seeing flashblock 1's state changes."
        );

        // Also verify Bob and Charlie received their funds
        assert_eq!(
            test.pending_account(User::Bob).expect("Bob received funds in flashblock 1").balance,
            test.canonical_account(User::Bob).balance + U256::from(1000)
        );
        assert_eq!(
            test.pending_account(User::Charlie)
                .expect("Charlie received funds in flashblock 2")
                .balance,
            test.canonical_account(User::Charlie).balance + U256::from(2000)
        );
    }

    #[tokio::test]
    async fn test_flashblock_cached_and_applied_after_canonical_block() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        // Send a flashblock targeting block 2 before canonical block 1 exists. It declares block
        // 1, so the processor holds it in the cache.
        let block_1 = test.build_canonical_block(&test.current_canonical_block(), vec![]);
        test.send_flashblock(
            FlashblockBuilder::new_base(&test)
                .with_canonical_block_number(1)
                .with_parent_hash(block_1.hash())
                .build(),
        )
        .await;

        assert!(
            test.flashblocks.get_pending_blocks().is_none(),
            "pending state should be empty because canonical block 1 does not exist yet"
        );

        // Build canonical block 1 so the processor can replay the cached flashblock.
        test.commit_canonical_block(&block_1);
        test.notify_canonical_block(&block_1).await;
        let block_one = test.current_canonical_block();
        assert_eq!(block_one.number, 1);

        let pending = test
            .flashblocks
            .get_pending_blocks()
            .get_block(true)
            .expect("cached flashblock replayed");
        assert_eq!(pending.header.number, 2, "replayed flashblock should produce pending block 2");
    }

    #[tokio::test]
    async fn test_cached_flashblock_with_transactions_applied_after_canonical() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        let transfer_amount = 100_000u128;

        // Cache a base flashblock for block 2 (needs canonical block 1).
        let block_1 = test.build_canonical_block(&test.current_canonical_block(), vec![]);
        test.send_flashblock(
            FlashblockBuilder::new_base(&test)
                .with_canonical_block_number(1)
                .with_parent_hash(block_1.hash())
                .build(),
        )
        .await;
        assert!(test.flashblocks.get_pending_blocks().is_none());

        // Also cache a second flashblock (index 1) with a transaction.
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_canonical_block_number(1)
                .with_transactions(vec![test.build_transaction_to_send_eth(
                    User::Alice,
                    User::Bob,
                    transfer_amount,
                )])
                .build(),
        )
        .await;
        assert!(test.flashblocks.get_pending_blocks().is_none());

        // Provide canonical block 1 to unlock the cache.
        test.commit_canonical_block(&block_1);
        test.notify_canonical_block(&block_1).await;

        let pending = test
            .flashblocks
            .get_pending_blocks()
            .get_block(true)
            .expect("cached flashblocks replayed");
        assert_eq!(pending.header.number, 2);
        assert_eq!(pending.transactions.len(), 2, "base tx + Alice->Bob transfer");

        assert_eq!(
            test.pending_account(User::Alice).expect("the replayed transfer touched Alice").nonce,
            1
        );
        assert_eq!(
            test.pending_account(User::Bob).expect("the replayed transfer touched Bob").balance,
            test.canonical_account(User::Bob).balance + U256::from(transfer_amount)
        );
    }

    #[tokio::test]
    async fn test_flashblock_far_ahead_of_canonical_not_cached() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        // Send a flashblock targeting a block far in the future (canonical_block_number=100).
        // This is more than MAX_CACHE_AHEAD_BLOCKS (5) ahead of genesis, so it should NOT
        // be cached and pending state should remain empty.
        test.send_flashblock(
            FlashblockBuilder::new_base(&test).with_canonical_block_number(100).build(),
        )
        .await;

        assert!(
            test.flashblocks.get_pending_blocks().is_none(),
            "flashblock too far ahead should not be cached or produce pending state"
        );
    }

    /// Regression for `117eae2`: `BLOCKHASH` of a parent that is itself pending resolves to the
    /// parent hash the wire advertised. Needs a two-block window — the first pending block's
    /// parent is canonical, so the provider can still answer it.
    #[tokio::test]
    async fn pending_execution_resolves_blockhash_of_pending_parent() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        let first_base = FlashblockBuilder::new_base(&test).build();
        let first_block = first_base.metadata.block_number;
        test.send_flashblock(first_base).await;

        let second_base =
            FlashblockBuilder::new_base(&test).with_canonical_block_number(first_block).build();
        let parent_hash = second_base.base.as_ref().expect("index 0 carries a base").parent_hash;
        test.send_flashblock(second_base).await;

        let deployer = User::Bob;
        let nonce = test.account_state(deployer).nonce;
        let probe = test.address(deployer).create(nonce);
        let deployment =
            test.build_deployment_transaction(deployer, PendingProbe::BYTECODE.clone(), nonce);
        let record = test.build_contract_call(
            deployer,
            probe,
            PendingProbe::recordParentHashCall {}.abi_encode().into(),
            nonce + 1,
        );

        test.send_flashblock(
            FlashblockBuilder::new(&test, 1)
                .with_canonical_block_number(first_block)
                .with_transactions(vec![deployment, record])
                .build(),
        )
        .await;

        let stored = B256::from(
            test.pending_storage(probe, U256::ZERO).expect("parentHash occupies slot 0"),
        );

        assert_eq!(stored, parent_hash);
        assert_ne!(stored, B256::ZERO, "a zero hash would mean BLOCKHASH missed");
    }

    /// Advances the node without telling the state processor, reproducing the queue-lag shape:
    /// the chain moves on while the processor is still draining old entries.
    async fn advance_tip_without_processing(test: &mut TestHarness, blocks: u64) {
        for _ in 0..blocks {
            test.new_canonical_block_without_processing(vec![]).await;
        }
    }

    #[tokio::test]
    async fn test_stale_pending_dropped_once_node_advances_past_it() {
        reth_tracing::init_test_tracing();
        let mut test = TestHarness::new();

        let anchor_parent = test.current_canonical_block().number;
        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;
        let anchored = test.flashblocks.get_pending_blocks().get_block(true);
        assert!(anchored.is_some(), "the base flashblock should publish a snapshot");

        advance_tip_without_processing(&mut test, 5).await;

        // Pinned to the old parent, so this is a genuinely backlogged flashblock continuing the
        // block pending already tracks, not a new one. It must not keep the stranded overlay live.
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1).with_canonical_block_number(anchor_parent).build(),
        )
        .await;

        assert!(
            test.flashblocks.get_pending_blocks().is_none(),
            "a snapshot whose newest block is more than max_depth behind the tip must not stay readable"
        );
    }

    #[tokio::test]
    async fn test_stale_notification_rebases_onto_the_real_tip() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        // Block genesis+1 lands canonically carrying a transaction pending never tracked, which
        // is what forces a rebuild. Block genesis+2 lands on it, and pending block genesis+3
        // declares it.
        let genesis = test.current_canonical_block();
        let txn = test.build_transaction_to_send_eth(User::Alice, User::Bob, 100);
        let stale_notification = test.build_canonical_block(&genesis, vec![txn]);
        let tip = test.build_canonical_block(&stale_notification, vec![]);
        for parent in genesis.number..genesis.number + 3 {
            let mut base = FlashblockBuilder::new_base(&test);
            base.with_canonical_block_number(parent);
            if parent == tip.number {
                base.with_parent_hash(tip.hash());
            }
            test.send_flashblock(base.build()).await;
        }
        // The node then moves on without the processor hearing about it.
        test.commit_canonical_block(&stale_notification);
        test.commit_canonical_block(&tip);

        // The rebuild must drop every flashblock the node has already canonicalized, not just
        // those up to the notified block, or pending re-executes an already canonical range.
        test.notify_canonical_block(&stale_notification).await;

        assert_eq!(
            test.flashblocks.get_pending_blocks().get_canonical_block_number(),
            BlockNumberOrTag::Number(tip.number),
            "pending must rebase onto the real tip, not onto the notified block"
        );
    }

    #[tokio::test]
    async fn test_canonical_notification_drops_snapshot_left_behind() {
        reth_tracing::init_test_tracing();
        let mut test = TestHarness::new();

        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;
        assert!(test.flashblocks.get_pending_blocks().is_some());

        advance_tip_without_processing(&mut test, 5).await;

        // The receiving task drops the stranded snapshot itself, so staleness is bounded by
        // chain progress rather than by how long the processor takes to reach the queue entry.
        let block = test.current_canonical_block();
        test.flashblocks.on_canonical_block_received(&block);

        assert!(test.flashblocks.get_pending_blocks().is_none());
    }

    /// The builder seals each block and starts the next one on it before the node has it, and
    /// each block lands as the exact copy that the node ran. The landed blocks stay in the pending
    /// span, which grows by one block with each landing, past the maximum depth.
    #[tokio::test]
    async fn test_a_span_wider_than_the_depth_keeps_the_block_above_the_tip() {
        reth_tracing::init_test_tracing();
        let test = TestHarness::new();

        // An empty canonical block is the exact copy of an empty pending block only, so each base
        // flashblock loses its base transaction.
        let base_on = |parent: &RecoveredBlock<EthBlock>| {
            let mut base = FlashblockBuilder::new_base(&test)
                .with_canonical_block_number(parent.number)
                .with_parent_hash(parent.hash())
                .build();
            base.diff.transactions.clear();
            base.metadata.receipts.clear();
            base
        };

        let mut tip = test.current_canonical_block();
        test.send_flashblock(base_on(&tip)).await;
        // The harness allows a depth of 3: the fifth landing leaves the first pending block four
        // blocks below the tip.
        for _ in 0..5 {
            let landed = test.build_canonical_block(&tip, vec![]);
            test.send_flashblock(
                FlashblockBuilder::new(&test, 1)
                    .with_canonical_block_number(tip.number)
                    .sealed(landed.hash())
                    .build(),
            )
            .await;
            test.send_flashblock(base_on(&landed)).await;
            test.commit_canonical_block(&landed);
            test.notify_canonical_block(&landed).await;
            tip = landed;
        }

        assert_eq!(
            test.flashblocks.get_pending_blocks().get_block(true).map(|block| block.header.number),
            Some(tip.number + 1),
            "the pending block above the canonical tip stays"
        );
    }

    #[tokio::test]
    async fn test_pending_recovers_at_current_canonical_tip() {
        reth_tracing::init_test_tracing();
        let mut test = TestHarness::new();

        let anchor_parent = test.current_canonical_block().number;
        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;
        advance_tip_without_processing(&mut test, 5).await;
        test.send_flashblock(
            FlashblockBuilder::new(&test, 1).with_canonical_block_number(anchor_parent).build(),
        )
        .await;
        assert!(test.flashblocks.get_pending_blocks().is_none());

        // Recovery needs no mechanism of its own: the next flashblock rooted at the tip rebuilds
        // from an absent snapshot through the existing path.
        let tip = test.current_canonical_block().number;
        test.send_flashblock(FlashblockBuilder::new_base(&test).build()).await;

        let recovered = test
            .flashblocks
            .get_pending_blocks()
            .get_block(true)
            .expect("a tip-rooted flashblock must rebuild pending");
        assert_eq!(recovered.header.number, tip + 1);
    }
}
