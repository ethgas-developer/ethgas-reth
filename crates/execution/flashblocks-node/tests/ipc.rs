//! The flashblocks subscriptions over IPC, which serves every enabled module.

use std::time::Duration;

use alloy_primitives::{Address, B256, Bytes, U256, map::foldhash::HashMap};
use alloy_rpc_client::{ClientBuilder, IpcConnect};
use alloy_rpc_types_engine::PayloadId;
use ethgas_flashblocks_node::test_harness::{FlashblocksHarness, genesis_hash};
use ethgas_node_runner::test_utils::slot_number_at;
use ethgas_reth_flashblocks::{
    MAX_FLASHBLOCKS_SUBSCRIPTIONS_PER_CONNECTION,
    payload::{ExecutionPayloadBaseV1, ExecutionPayloadFlashblockDeltaV1, FlashBlock, Metadata},
};
use eyre::Result;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// The base flashblock of block 1, with no transactions.
fn empty_base_payload() -> FlashBlock {
    FlashBlock {
        payload_id: PayloadId::new([0; 8]),
        index: 0,
        base: Some(ExecutionPayloadBaseV1 {
            parent_beacon_block_root: B256::ZERO,
            parent_hash: genesis_hash(),
            fee_recipient: Address::ZERO,
            prev_randao: B256::ZERO,
            block_number: 1,
            gas_limit: 30_000_000,
            timestamp: 0,
            extra_data: Bytes::new(),
            base_fee_per_gas: U256::ZERO,
            slot_number: Some(slot_number_at(0)),
        }),
        diff: ExecutionPayloadFlashblockDeltaV1::default(),
        metadata: Metadata {
            block_number: 1,
            receipts: HashMap::default(),
            new_account_balances: HashMap::default(),
            inclusion_fee: None,
            sealed: false,
        },
    }
}

#[tokio::test]
async fn new_flashblocks_subscription_over_ipc() -> Result<()> {
    let harness = FlashblocksHarness::new().await?;
    let path = harness.ipc_path().expect("the node serves IPC").to_owned();
    let client = ClientBuilder::default().ipc(IpcConnect::new(path)).await?;
    let id: B256 = client.request("eth_subscribe", ("newFlashblocks",)).await?;
    let mut subscription = client.get_subscription::<Value>(id).await?;

    harness.send_flashblock(empty_base_payload()).await?;

    let block = tokio::time::timeout(Duration::from_secs(5), subscription.recv()).await??;
    assert_eq!(block["number"], json!("0x1"));

    Ok(())
}

/// A WebSocket connection that holds every slot does not take the slots of an IPC connection.
#[tokio::test]
async fn an_ipc_connection_has_its_own_subscription_slots() -> Result<()> {
    let harness = FlashblocksHarness::new().await?;
    let (mut ws, _) = connect_async(harness.ws_url()).await?;
    for id in 0..MAX_FLASHBLOCKS_SUBSCRIPTIONS_PER_CONNECTION as u64 {
        ws.send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "eth_subscribe",
                "params": ["newFlashblockTransactions"],
            })
            .to_string()
            .into(),
        ))
        .await?;
        let response: Value =
            serde_json::from_str(ws.next().await.expect("a response")?.to_text()?)?;
        assert!(response["result"].is_string(), "{response}");
    }

    let path = harness.ipc_path().expect("the node serves IPC").to_owned();
    for _ in 0..8 {
        let client = ClientBuilder::default().ipc(IpcConnect::new(path.clone())).await?;
        client.request::<_, B256>("eth_subscribe", ("newFlashblockTransactions",)).await?;
    }

    Ok(())
}
