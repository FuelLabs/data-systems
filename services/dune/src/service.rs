use crate::{
    DuneError,
    alloc_counter,
    block_buffer::{
        DiskBuffer,
        FinalizedBatchFiles,
    },
    processor::{
        Processor,
        StorageTypeConfig,
    },
    s3::S3TableName,
    tracked::{
        TrackedFetcher,
        TrackedStream,
    },
};
use fuel_core_client::client::FuelClient;
use fuel_core_services::{
    RunnableService,
    RunnableTask,
    ServiceRunner,
    StateWatcher,
    TaskNextAction,
    stream::IntoBoxStream,
};
use futures::stream;
use fuel_core_types::{
    fuel_tx::AssetId,
    fuel_types::BlockHeight,
};
use fuel_indexer_types::events::BlockEvent;
use fuel_receipts_manager::{
    adapters::graphql_event_adapter::{
        DEFAULT_PULL_BLOCK_INTERVAL,
        GraphqlEventAdapterConfig,
        GraphqlFetcher,
        create_graphql_event_adapter,
    },
    port::FinalizedBlock,
};
use fuel_streams_domains::{
    blocks::Block,
    transactions::Transaction,
};
use futures::StreamExt;
use std::{
    cmp::Ordering,
    num::NonZeroUsize,
    sync::Arc,
};
use tokio::sync::watch;

pub struct Config {
    pub url: url::Url,
    pub starting_height: BlockHeight,
    pub storage_type: StorageTypeConfig,
    pub batch_size: usize,
    pub blocks_request_batch_size: usize,
    pub blocks_request_concurrency: usize,
    pub pending_blocks: usize,
}

pub struct UninitializedTask {
    config: Config,
    fetcher_factory: Arc<dyn Fn() -> GraphqlFetcher + Send + Sync>,
    shared: SharedState,
}

pub struct Task {
    height: watch::Sender<BlockHeight>,
    /// Factory function to create new GraphqlFetcher instances on reconnection.
    /// We recreate the fetcher on each reconnection to avoid memory leaks from
    /// accumulated background tasks and channels in the external library.
    fetcher_factory: Arc<dyn Fn() -> GraphqlFetcher + Send + Sync>,
    blocks_stream: TrackedStream,
    /// Disk-based block buffer that writes directly to Avro files
    buffer: DiskBuffer,
    processor: Processor,
    base_asset_id: AssetId,
    batch_size: usize,
    /// Counter for periodic alloc_counter logging
    run_iterations: u64,
}

#[derive(Clone)]
pub struct SharedState {
    block_height: watch::Sender<BlockHeight>,
}

impl SharedState {
    /// Awaits until the block height reaches at least `target_height`.
    /// Returns the reached block height.
    pub async fn await_block_height(
        &self,
        target_height: BlockHeight,
    ) -> anyhow::Result<BlockHeight> {
        let mut receiver = self.block_height.subscribe();
        while *receiver.borrow_and_update() < target_height {
            if receiver.changed().await.is_err() {
                return Err(anyhow::anyhow!(
                    "Block height channel closed before reaching target height"
                ));
            }
        }

        let height = *receiver.borrow();

        Ok(height)
    }
}

#[async_trait::async_trait]
impl RunnableService for UninitializedTask {
    const NAME: &'static str = "DuneService";
    type SharedData = SharedState;
    type Task = Task;
    type TaskParams = ();

    fn shared_data(&self) -> Self::SharedData {
        self.shared.clone()
    }

    async fn into_task(
        self,
        _: &StateWatcher,
        _: Self::TaskParams,
    ) -> anyhow::Result<Self::Task> {
        let Self {
            config,
            fetcher_factory,
            shared,
        } = self;

        let client = FuelClient::new(&config.url)?;
        let base_asset_id = *client
            .chain_info()
            .await?
            .consensus_parameters
            .base_asset_id();

        let processor = Processor::new(config.storage_type).await?;

        let current_height = processor
            .load_latest_height()
            .await?
            .unwrap_or(config.starting_height);
        shared.block_height.send_replace(current_height);

        // Create disk buffer for block accumulation
        let buffer = DiskBuffer::new()?;
        tracing::info!("Using disk buffer for block accumulation");

        let mut task = Task {
            blocks_stream: TrackedStream::new(futures::stream::pending().into_boxed()),
            height: shared.block_height,
            fetcher_factory,
            buffer,
            processor,
            base_asset_id,
            batch_size: config.batch_size,
            run_iterations: 0,
        };

        task.connect_block_stream().await?;

        Ok(task)
    }
}

impl RunnableTask for Task {
    async fn run(&mut self, watcher: &mut StateWatcher) -> TaskNextAction {
        // Log allocation counters periodically (every 100 iterations)
        self.run_iterations += 1;
        if self.run_iterations % 100 == 0 {
            alloc_counter::log_all();
        }

        match self.buffer.len().cmp(&self.batch_size) {
            Ordering::Less => {}
            Ordering::Equal => {
                return TaskNextAction::always_continue(self.post_blocks().await)
            }
            Ordering::Greater => {
                tracing::error!(
                    "Batch size exceeded: {} > {}",
                    self.buffer.len(),
                    self.batch_size
                );
                return TaskNextAction::Stop;
            }
        }

        tokio::select! {
            biased;

            _ = watcher.while_started() => {
                TaskNextAction::Stop
            }

            block = self.blocks_stream.next() => {
                match block {
                    Some(Ok(event)) => {
                        // Get the current height, converting from fuel_streams_types::BlockHeight
                        // to fuel_core_types::fuel_types::BlockHeight if needed
                        let current_height: BlockHeight = if let Some(last_height) = self.buffer.last_height() {
                            (*last_height).into()
                        } else {
                            *self.height.borrow()
                        };

                        let Some(next_height) = current_height.succ() else {
                            tracing::error!("Block height overflowed when processing block event");
                            return TaskNextAction::Stop;
                        };

                        if next_height != *event.header.height() {
                            tracing::warn!(
                                "Received out-of-order block event: expected height {}, got height {}. Reconnecting stream.",
                                next_height,
                                event.header.height()
                            );
                            match self.reconnect().await {
                                Ok(_) => return TaskNextAction::Continue,
                                Err(e) => {
                                    tracing::error!("Failed to reconnect block stream: {e}");
                                    return TaskNextAction::Stop;
                                }
                            }
                        }

                        // Convert event to block and transactions, then buffer
                        match self.append_event_to_buffer(&event) {
                            Ok(_) => TaskNextAction::Continue,
                            Err(e) => {
                                tracing::error!("Failed to buffer block: {e}");
                                TaskNextAction::Stop
                            }
                        }
                    }
                    Some(Err(e)) => {
                        tracing::error!("Error receiving block event: {e}; reconnecting stream");
                        match self.reconnect().await {
                            Ok(_) => TaskNextAction::Continue,
                            Err(e) => {
                                tracing::error!("Failed to reconnect block stream: {e}");
                                TaskNextAction::Stop
                            }
                        }
                    }
                    None => {
                        tracing::warn!("Block event stream ended unexpectedly");
                        match self.reconnect().await {
                            Ok(_) => TaskNextAction::Continue,
                            Err(e) => {
                                tracing::error!("Failed to reconnect block stream: {e}");
                                TaskNextAction::Stop
                            }
                        }
                    }
                }
            }
        }
    }

    async fn shutdown(self) -> anyhow::Result<()> {
        Ok(())
    }
}

impl Task {
    /// Disconnects the block stream to stop the external library's background fetching.
    ///
    /// The external library spawns background tasks that continue fetching blocks
    /// even when we're not calling .next() on the stream. By replacing the stream
    /// with a pending stream, we drop the old stream and cause those background
    /// tasks to terminate (they'll fail when trying to send to closed channels).
    fn disconnect_stream(&mut self) {
        // Replace with a stream that never yields, dropping the old stream.
        // This terminates the external library's background tasks.
        self.blocks_stream = TrackedStream::new(stream::pending().into_boxed());
        tracing::debug!("Disconnected block stream");
    }

    /// Connects to the block stream starting from the current height + 1.
    /// Does NOT reset the buffer - call reset separately if needed.
    async fn connect_block_stream(&mut self) -> anyhow::Result<()> {
        let height = *self.height.borrow();
        let next_height = height.succ().ok_or_else(|| {
            anyhow::anyhow!("Block height overflowed when connecting block stream")
        })?;

        // Create a fresh GraphqlFetcher for each connection.
        // This is critical to avoid memory leaks: the external library spawns
        // background tasks and creates large-capacity channels on each
        // blocks_stream_starting_from() call. By creating a new fetcher,
        // we ensure the old tasks/channels are properly abandoned.
        //
        // Wrapped in TrackedFetcher to observe via alloc counters whether
        // Drop actually fires at the end of this scope. If the counter
        // doesn't decrement, something is holding the fetcher alive.
        let fetcher = TrackedFetcher::new((self.fetcher_factory)());
        tracing::debug!("Created new GraphqlFetcher for stream connection at height {}", *next_height);

        let stream = fetcher
            .blocks_stream_starting_from(next_height)
            .await?
            .map(|result| {
                result.map(|block: FinalizedBlock| BlockEvent {
                    header: block.header,
                    consensus: block.consensus,
                    transactions: block.transactions,
                    statuses: block.statuses,
                })
            })
            .into_boxed();

        self.blocks_stream = TrackedStream::new(stream);
        // `fetcher` drops here — TrackedFetcher::drop decrements the counter.
        // If GRAPHQL_FETCHER trends upward, something inside the stream
        // is keeping the fetcher (or its spawned tasks) alive.

        Ok(())
    }

    /// Reconnects the block stream and resets the buffer.
    /// Use this when recovering from errors or after upload failures.
    async fn reconnect(&mut self) -> anyhow::Result<()> {
        self.buffer.reset()?;
        self.connect_block_stream().await
    }

    /// Converts a block event to domain types and adds to the buffer
    fn append_event_to_buffer(&mut self, event: &BlockEvent) -> anyhow::Result<()> {
        let block = Block::new(
            &event.header,
            event.consensus.clone(),
            event.transactions.len(),
        )?;

        let transactions: Vec<_> = event
            .transactions
            .iter()
            .zip(event.statuses.iter())
            .map(|(tx, status)| {
                Transaction::new(
                    &status.id.into(),
                    tx.as_ref(),
                    &status.into(),
                    &self.base_asset_id,
                    status.result.receipts(),
                )
            })
            .collect();

        // Add to disk buffer (writes directly to Avro files)
        self.buffer.append(&block, &transactions)?;

        Ok(())
    }

    async fn post_blocks(&mut self) -> anyhow::Result<()> {
        if self.buffer.is_empty() {
            return Ok(())
        }

        // Disconnect stream BEFORE finalize/upload to stop the external library
        // from fetching more blocks. The library spawns background tasks that
        // continue buffering data even when we're not reading from the stream.
        // By disconnecting, we ensure no memory accumulates during upload.
        self.disconnect_stream();

        // Finalize the buffer and get the file paths for upload.
        // Note: finalize() consumes the writers and FinalizedBatchFiles owns the temp files.
        let finalized = self
            .buffer
            .finalize()
            .map_err(|err| anyhow::anyhow!("Failed to finalize buffer: {err}"))?;

        // Convert from fuel_streams_types::BlockHeight to fuel_core_types::fuel_types::BlockHeight
        let last_height_u32: u32 = *finalized.last_height;
        let last_height: BlockHeight = last_height_u32.into();

        // IMPORTANT: Reset buffer immediately after finalize() succeeds.
        // finalize() consumes the internal writers, leaving the buffer in an inconsistent
        // state where block_count > 0 but writers are None. If we don't reset here and
        // the upload fails, the next run() iteration would see len() == batch_size and
        // try to call post_blocks() again, which would fail on finalize() with
        // "blocks_writer already taken" - creating an infinite error loop.
        // By resetting here, the buffer is always in a consistent state. If upload fails,
        // the service reconnects and re-buffers blocks from the last saved height.
        self.buffer.reset()?;

        // Upload the Avro files to storage (no background fetching during this)
        process_finalized_batch(&self.processor, finalized)
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "Failed to process batch of blocks and transactions: {err}"
                )
            })?;

        // Only after successful upload do we update the persisted height
        self.processor.save_latest_height(last_height).await?;
        self.height.send_replace(last_height);

        // Reconnect to resume fetching from the new height
        self.connect_block_stream().await?;

        Ok(())
    }
}

pub fn new_service(config: Config) -> anyhow::Result<ServiceRunner<UninitializedTask>> {
    // Create a shared client that will be reused across all fetcher instances
    let client = Arc::new(FuelClient::new(&config.url)?);

    // Capture config values for the factory closure
    let blocks_request_batch_size = config.blocks_request_batch_size;
    let blocks_request_concurrency = config.blocks_request_concurrency;
    let pending_blocks_limit = config.pending_blocks;

    // Create a factory that produces fresh GraphqlFetcher instances.
    // Each fetcher is created with reduced channel capacities to limit memory usage.
    // The external library spawns background tasks on each stream creation,
    // so we need fresh fetchers on reconnection to avoid task/memory accumulation.
    let fetcher_factory: Arc<dyn Fn() -> GraphqlFetcher + Send + Sync> =
        Arc::new(move || {
            let graphql_config = GraphqlEventAdapterConfig {
                client: client.clone(),
                // The external library creates broadcast channels with this capacity
                // that persist until background tasks terminate.
                heartbeat_capacity: NonZeroUsize::new(10_000).expect("Is not zero; qed"),
                event_capacity: NonZeroUsize::new(10_000).expect("Is not zero; qed"),
                blocks_request_batch_size,
                blocks_request_concurrency,
                pending_blocks_limit,
                pull_block_interval: DEFAULT_PULL_BLOCK_INTERVAL,
            };
            create_graphql_event_adapter(graphql_config)
        });

    let (height, _) = watch::channel(config.starting_height);
    let task = UninitializedTask {
        config,
        fetcher_factory,
        shared: SharedState {
            block_height: height,
        },
    };

    Ok(ServiceRunner::new(task))
}

/// Process finalized batch files by uploading to storage.
/// Uploads sequentially to minimize memory usage - each file is streamed
/// directly to S3 without loading into memory.
pub async fn process_finalized_batch(
    processor: &Processor,
    files: FinalizedBatchFiles,
) -> anyhow::Result<()> {
    let first_height = files.first_height;
    let last_height = files.last_height;

    // Upload sequentially to minimize memory usage
    // Each upload streams from disk to S3 without loading into memory
    tracing::info!(
        "Uploading blocks from file: {}",
        files.blocks_path.display()
    );
    processor
        .process_data_from_file(
            first_height,
            last_height,
            &files.blocks_path,
            S3TableName::Blocks,
        )
        .await
        .map_err(|e| anyhow::anyhow!("Failed to upload blocks: {}", e))?;

    tracing::info!(
        "Uploading transactions from file: {}",
        files.transactions_path.display()
    );
    processor
        .process_data_from_file(
            first_height,
            last_height,
            &files.transactions_path,
            S3TableName::Transactions,
        )
        .await
        .map_err(|e| anyhow::anyhow!("Failed to upload transactions: {}", e))?;

    tracing::info!(
        "Uploading receipts from file: {}",
        files.receipts_path.display()
    );
    processor
        .process_data_from_file(
            first_height,
            last_height,
            &files.receipts_path,
            S3TableName::Receipts,
        )
        .await
        .map_err(|e| anyhow::anyhow!("Failed to upload receipts: {}", e))?;

    // FinalizedBatchFiles::drop() will clean up the temp directory
    Ok(())
}

/// Process a batch of blocks and transactions (legacy in-memory method)
/// Kept for backwards compatibility with tests
pub async fn process_batch(
    processor: &Processor,
    blocks_and_txs: &[(Block, Vec<Transaction>)],
) -> anyhow::Result<()> {
    let blocks_task = async {
        let batches = processor.calculate_blocks_batches(blocks_and_txs)?;
        processor
            .process_range(batches, S3TableName::Blocks)
            .await?;
        Ok::<_, DuneError>(())
    };

    let tx_task = async {
        let batches = processor.calculate_txs_batches(blocks_and_txs)?;
        processor
            .process_range(batches, S3TableName::Transactions)
            .await?;
        Ok::<_, DuneError>(())
    };

    let receipts_task = async {
        let batches = processor.calculate_receipts_batches(blocks_and_txs)?;
        processor
            .process_range(batches, S3TableName::Receipts)
            .await?;
        Ok::<_, DuneError>(())
    };

    tokio::try_join!(blocks_task, tx_task, receipts_task)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::processor::StorageTypeConfig;
    use fuel_core::service::{
        Config,
        FuelService,
    };
    use fuel_core_client::client::FuelClient;
    use fuel_core_services::Service;
    use std::time::Duration;
    use url::Url;

    #[tokio::test]
    async fn service_progress_height() {
        let node = FuelService::new_node(Config::local_node()).await.unwrap();

        let config = super::Config {
            url: Url::parse(format!("http://{}", node.bound_address).as_str()).unwrap(),
            starting_height: 0u32.into(),
            storage_type: StorageTypeConfig::S3,
            batch_size: 1,
            blocks_request_batch_size: 10,
            blocks_request_concurrency: 100,
            pending_blocks: 10_000,
        };

        // Given
        let service = super::new_service(config).unwrap();
        service.start_and_await().await.unwrap();

        // When
        let client = FuelClient::from(node.bound_address);
        client.produce_blocks(100, None).await.unwrap();

        // Then
        let shared = service.shared.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            shared.await_block_height(100u32.into()),
        )
        .await;
        assert!(
            result.is_ok(),
            "Timed out waiting for block height to reach 100"
        );
        let await_result = result.unwrap();
        let height = await_result.expect("Awaiting block height to reach 100");
        assert!(height >= 100u32.into());
    }

    /// Blocks carrying the Fee Assets `FeeAsset` policy (bit 6) must export,
    /// and the checkpoint must advance past them. Released `fuel-tx` 0.66.5
    /// fails these blocks, and each reconnect retries the same height.
    ///
    /// Uses `File` storage and builds the task directly, because the service
    /// always reads its starting height from S3.
    #[tokio::test]
    async fn fee_asset_blocks_export_and_advance_checkpoint() {
        use crate::{
            block_buffer::DiskBuffer,
            helpers::AvroParser,
            processor::Processor,
            s3::{
                FuelNetwork,
                S3KeyBuilder,
                S3TableName,
            },
            schemas::AvroTransaction,
            tracked::TrackedStream,
        };
        use fuel_core::chain_config::{
            CoinConfig,
            StateConfig,
            TESTNET_WALLET_SECRETS,
        };
        use fuel_core_services::{
            RunnableTask,
            StateWatcher,
            TaskNextAction,
            stream::IntoBoxStream,
        };
        use fuel_core_types::{
            fuel_asm::op,
            fuel_crypto::SecretKey,
            fuel_tx::{
                AssetId,
                Input,
                Output,
                Transaction,
                TransactionBuilder,
                TxId,
            },
            fuel_types::BlockHeight,
        };
        use fuel_receipts_manager::adapters::graphql_event_adapter::{
            DEFAULT_PULL_BLOCK_INTERVAL,
            GraphqlEventAdapterConfig,
            GraphqlFetcher,
            create_graphql_event_adapter,
        };
        use std::{
            num::NonZeroUsize,
            path::Path,
            sync::Arc,
        };
        use tokio::sync::watch;

        const FUEL: AssetId = AssetId::new([42; 32]);
        const AMOUNT: u64 = 1_000_000_000;

        let key: SecretKey = TESTNET_WALLET_SECRETS[0].parse().unwrap();
        let owner = Input::owner(&key.public_key());
        let coins: Vec<CoinConfig> = [AssetId::BASE, AssetId::BASE, FUEL, AssetId::BASE]
            .into_iter()
            .enumerate()
            .map(|(index, asset_id)| CoinConfig {
                tx_id: [index as u8 + 1; 32].into(),
                owner: owner.into(),
                amount: AMOUNT,
                asset_id,
                ..Default::default()
            })
            .collect();
        let mut state = StateConfig::local_testnet();
        state.coins = coins.clone();
        let mut node_config = Config::local_node_with_state_config(state);
        node_config.block_production = fuel_core::service::config::Trigger::Never;
        node_config.block_producer.enable_fee_assets = true;
        node_config
            .block_producer
            .fee_asset_rates
            .insert(FUEL, 5.try_into().unwrap());
        node_config.gas_price_config.starting_exec_gas_price = 1;
        node_config.gas_price_config.min_exec_gas_price = 1;
        let node = FuelService::new_node(node_config).await.unwrap();
        let client = Arc::new(FuelClient::from(node.bound_address));
        let chain_id = client
            .chain_info()
            .await
            .unwrap()
            .consensus_parameters
            .chain_id();

        // `fee_asset` adds the signed policy selecting the Change output.
        let payment = |index: usize, fee_asset: bool| -> Transaction {
            let coin = &coins[index];
            let mut builder =
                TransactionBuilder::script(op::ret(1).to_bytes().to_vec(), vec![]);
            builder
                .with_chain_id(chain_id)
                .script_gas_limit(10_000)
                .max_fee_limit(AMOUNT / 2)
                .add_unsigned_coin_input(
                    key,
                    coin.utxo_id(),
                    coin.amount,
                    coin.asset_id,
                    Default::default(),
                )
                .add_output(Output::change(owner, 0, coin.asset_id));
            if fee_asset {
                builder.fee_asset(0);
            }
            builder.finalize_as_transaction()
        };
        // 1: FUEL price announcement, 2: explicit ETH policy,
        // 3: mixed ETH and FUEL payments, 4: ordinary ETH payment.
        let blocks = [
            vec![],
            vec![payment(0, true)],
            vec![payment(1, false), payment(2, true)],
            vec![payment(3, false)],
        ];
        for txs in &blocks {
            for tx in txs {
                client.submit(tx).await.unwrap();
            }
            client.produce_blocks(1, None).await.unwrap();
        }
        let mut node_ids = Vec::<TxId>::new();
        for height in 1u32..=4 {
            let block = client
                .block_by_height(height.into())
                .await
                .unwrap()
                .unwrap();
            node_ids.extend(block.transactions);
        }

        let fetcher_factory: Arc<dyn Fn() -> GraphqlFetcher + Send + Sync> = {
            let client = client.clone();
            Arc::new(move || {
                create_graphql_event_adapter(GraphqlEventAdapterConfig {
                    client: client.clone(),
                    heartbeat_capacity: NonZeroUsize::new(10).unwrap(),
                    event_capacity: NonZeroUsize::new(10).unwrap(),
                    blocks_request_batch_size: 10,
                    blocks_request_concurrency: 10,
                    pending_blocks_limit: 1000,
                    pull_block_interval: DEFAULT_PULL_BLOCK_INTERVAL,
                })
            })
        };
        let (height, _) = watch::channel(BlockHeight::from(0u32));
        let mut task = super::Task {
            height,
            fetcher_factory,
            blocks_stream: TrackedStream::new(futures::stream::pending().into_boxed()),
            buffer: DiskBuffer::new().unwrap(),
            processor: Processor::new(StorageTypeConfig::File).await.unwrap(),
            base_asset_id: AssetId::BASE,
            // Two batches, so the exporter reconnects from its checkpoint
            // between the policy-bearing blocks.
            batch_size: 2,
            run_iterations: 0,
        };
        task.connect_block_stream().await.unwrap();

        let mut watcher = StateWatcher::started();
        tokio::time::timeout(Duration::from_secs(30), async {
            while *task.height.borrow() < BlockHeight::from(4u32) {
                match task.run(&mut watcher).await {
                    TaskNextAction::Continue => {}
                    TaskNextAction::Stop => panic!("Dune task stopped"),
                    TaskNextAction::ErrorContinue(e) => panic!("Dune task error: {e}"),
                }
            }
        })
        .await
        .expect("checkpoint did not reach height 4");

        let output = |key: String| {
            let flat = key.replace('/', "_").replace('-', "_");
            std::fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("output")
                    .join(flat),
            )
            .unwrap()
        };
        let network = FuelNetwork::load_from_env();
        let checkpoint = output(
            S3KeyBuilder::new(network)
                .with_table(S3TableName::Metadata)
                .build_key("latest_block_height.txt"),
        );
        assert_eq!(checkpoint, b"4");

        let mut exported_ids = Vec::new();
        let mut mints = [0usize; 4];
        let mut fuel_mint_heights = Vec::new();
        for (start, end) in [(1u32, 2u32), (3, 4)] {
            let data = output(
                S3KeyBuilder::new(network)
                    .with_table(S3TableName::Transactions)
                    .build_key_from_heights(start.into(), end.into()),
            );
            let txs = AvroParser::default()
                .reader_with_schema::<AvroTransaction>()
                .unwrap()
                .deserialize(&data)
                .unwrap();
            for tx in txs {
                exported_ids.push(TxId::try_from(tx.id.unwrap().0.as_slice()).unwrap());
                let height = tx.block_height.unwrap();
                if let Some(asset) = tx.mint_asset_id {
                    mints[height as usize - 1] += 1;
                    if asset.0 == FUEL.to_vec() {
                        fuel_mint_heights.push(height);
                    }
                }
            }
        }
        assert_eq!(exported_ids, node_ids);
        assert_eq!(mints, [2, 1, 2, 1], "Mints per block");
        assert_eq!(fuel_mint_heights, [1, 3], "FUEL Mints");
    }
}
