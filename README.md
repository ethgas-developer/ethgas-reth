# ethgas-reth

A [reth](https://github.com/paradigmxyz/reth)-based Ethereum execution node with
[flashblocks](https://docs.flashbots.net/flashblocks) support.

## Build

```bash
cargo build --release
```

The binary is produced at `./target/release/ethgas-node`.

```bash
just maxperf
```

The binary is produced at `./target/maxperf/ethgas-node`.

## Run

Minimal node (no flashblocks):

```bash
./target/release/ethgas-node node \
    --chain hoodi \
    --http \
    --http.api eth,net,web3
```

With flashblocks enabled:

```bash
RUST_LOG=info,ethgas_reth_flashblocks=debug \
./target/release/ethgas-node node \
    --chain hoodi \
    --full \
    --flashblocks-url ws://localhost:1111 \
    --max-pending-blocks-depth 3 \
    --flashblocks.ping-interval 30s \
    --engine.persistence-threshold 0 \
    --engine.memory-block-buffer-target 0 \
    --authrpc.addr 0.0.0.0 \
    --authrpc.port 8551 \
    --http \
    --http.api eth,net,web3
```

### Flashblocks flags

| Flag | Description | Default |
|---|---|---|
| `--flashblocks-url <URL>` | WebSocket endpoint streaming flashblock updates (alias `--websocket-url`). Enables flashblocks when set. | _disabled_ |
| `--max-pending-blocks-depth <N>` | How far, in blocks, the canonical tip can move past the pending state. Past its last block by more than this, the node drops that state; past its first block by more than this, the node rebuilds the pending blocks above the tip on the tip. | `3` |
| `--flashblocks.ping-interval <DURATION>` | Interval between upstream websocket ping frames, and also the pong deadline: a reconnect is triggered once a ping goes unanswered for one interval, so a dead upstream is detected after at most two. Accepts humantime durations (`500ms`, `5s`, `1m`). Requires `--flashblocks-url`. | `2s` |
| `--flashblocks.fee-max-age <DURATION>` | How long the builder's inclusion fee is served after its flashblock arrived, and at most until its block is sealed, by `ethgas_inclusionPriorityFee`, `eth_maxPriorityFeePerGas`, `eth_gasPrice` and `eth_fillTransaction`. Requires `--flashblocks-url`. | `15s` |
| `--flashblocks.fee-ceiling <GWEI>` | The highest builder inclusion fee served, in gwei; a higher one gives way to the node's own suggestion. Requires `--flashblocks-url`. | `1000` |

When `--flashblocks-url` is set, requests with the `pending` block tag are
served from flashblock-derived state, and the following extra subscriptions are
available via `eth_subscribe`:

- `newFlashblocks` — fires on every new flashblock with the current pending block
- `pendingLogs` — logs from the latest flashblock matching a filter
- `newFlashblockTransactions` — transactions from the latest flashblock; accepts
  `true` (full tx + logs + gas), a log filter (full tx where any log matches), or
  no param or `false` (hashes only)
- `newFlashblockBatches` — one notification per flashblock with all the
  transactions it added, even when none match; accepts an optional log filter

### Simulator flags

| Flag | Description | Default |
|---|---|---|
| `--enable-simulator` | Starts the block simulator, which serves a relay's block simulation requests from this node's state. | _disabled_ |
| `--simulator.blacklist-provider <URL>` | Endpoint the simulator fetches its address disallow list from, at start and every five minutes after. Requires `--enable-simulator`. | `http://localhost:3520/blacklist` |

## Tests

```bash
cargo test --workspace
```
