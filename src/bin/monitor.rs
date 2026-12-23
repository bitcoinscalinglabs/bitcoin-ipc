use std::any::Any;
use std::env;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::time::Instant;

use clap::Parser;
use heed::{RoTxn, RwTxn};
use log::{debug, error, info, trace, warn};
use thiserror::Error;
use tokio::signal;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

use bitcoin::{script::Instruction, Block, BlockHash};
use bitcoin_ipc::collateral;
use bitcoin_ipc::db::{self, DatabaseCore, HeedDb};
use bitcoin_ipc::epochs;
use bitcoin_ipc::fund_utxos;
use bitcoin_ipc::ipc_lib::{self, IpcLibError, IpcTag, IpcValidate};
use bitcoin_ipc::{bitcoin_utils, confirmations, eth_utils, IpcMessage};
use bitcoincore_rpc::RpcApi;

use bitcoin_ipc::db::DatabaseRewardExtensions;
use bitcoin_ipc::rewards::RewardTracker;

trait Database: DatabaseCore + DatabaseRewardExtensions + Clone {}
impl<T: DatabaseCore + DatabaseRewardExtensions + Clone> Database for T {}

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// The time between two reads of the Bitcoin tip, from `MONITOR_POLL_INTERVAL` in seconds (a
/// fraction allowed); the default for a missing, unparsable or non-positive value.
fn poll_interval_of(value: Option<&str>) -> Duration {
    value
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&secs| secs > 0.0)
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .unwrap_or(DEFAULT_POLL_INTERVAL)
}

/// Default blocks per batched fetch during cold sync; override with
/// `MONITOR_SYNC_BATCH_SIZE`. Higher cuts round-trips but raises per-batch
/// memory (≈ N × block size).
const DEFAULT_SYNC_BATCH_SIZE: u64 = 100;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Path to env file
    #[arg(long, default_value = ".env")]
    env: String,
}

#[tokio::main]
async fn main() {
    // Parse command line arguments

    let args = Args::parse();

    // Load .env file

    let env_path = if args.env.starts_with('/') {
        PathBuf::from(&args.env)
    } else {
        env::current_dir().map(|a| a.join(&args.env)).unwrap()
    };

    dotenv::from_path(env_path.as_path())
        .unwrap_or_else(|_| panic!("Failed to load env file: {}", args.env));

    // Initialize the logger, configurable by the RUST_LOG env

    env_logger::init();

    // Initialize the database
    let db = HeedDb::new(
        &std::env::var("DATABASE_URL").expect("DATABASE_URL must be set"),
        false,
    )
    .await
    .expect("Failed to initialize database");

    // Init the bitcoincore_rpc client

    let btc_rpc = bitcoin_utils::make_rpc_client_from_env();
    let btc_watchonly_rpc = bitcoin_utils::make_watchonly_rpc_client_from_env();
    bitcoin_utils::check_node(&btc_rpc).unwrap_or_else(|e| panic!("{e}"));

    // Set correct fvm network

    eth_utils::set_fvm_network();

    // Create a cancellation token for the monitor

    let cancel_token = CancellationToken::new();

    // Set poll interval
    let poll_interval = poll_interval_of(std::env::var("MONITOR_POLL_INTERVAL").ok().as_deref());

    // Cold-sync batch size (number of blocks per batched RPC round-trip)
    let sync_batch_size = std::env::var("MONITOR_SYNC_BATCH_SIZE")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_SYNC_BATCH_SIZE);

    let mut monitor = Monitor::new(
        db,
        btc_rpc,
        btc_watchonly_rpc,
        sync_batch_size,
        poll_interval,
        cancel_token.clone(),
    );

    #[cfg(feature = "emission_chain")]
    monitor.set_reward_tracker();

    // Spawn monitor task. A transient bitcoind RPC failure (dropped/refused connection,
    // bitcoind restarting) is retried with backoff instead of killing the process:
    // sync() reloads the last processed block from the DB on re-entry, so this resumes
    // rather than restarting. Non-RPC errors (DB, config) still propagate and exit.
    let retry_cancel = cancel_token.clone();
    let monitor_handle = tokio::spawn(async move {
        let max_backoff = Duration::from_secs(30);
        let mut backoff = Duration::from_secs(1);
        loop {
            let started = Instant::now();
            match monitor.sync_and_listen().await {
                // sync_and_listen() expected to run until cancelled by the user
                // or crashed due to unhandled error.
                Ok(()) => return Ok(()),
                Err(e) if is_retryable(&e) => {
                    if retry_cancel.is_cancelled() {
                        return Ok(());
                    }
                    // Reset backoff after a healthy stretch so an isolated blip
                    // recovers fast while a sustained outage backs off.
                    if started.elapsed() > Duration::from_secs(60) {
                        backoff = Duration::from_secs(1);
                    }
                    warn!(
                        "A retriable error occured, retrying in {:?}. Error: {:?}. Ran {:?}.",
                        backoff,
                        e,
                        started.elapsed()
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(max_backoff);
                }
                Err(e) => return Err(e),
            }
        }
    });

    // Listen for ctrl+c

    tokio::spawn(async move {
        match signal::ctrl_c().await {
            Ok(()) => {
                println!(); // print new line after ^C
                info!("Received Ctrl+C, initiating shutdown...");

                // Send cancellation signal to the monitor
                cancel_token.cancel();
            }
            Err(err) => {
                error!("Error listening for Ctrl+C: {}", err);
            }
        }
    });

    match monitor_handle.await {
        Ok(Ok(())) => info!("Monitor completed"),
        Ok(Err(e)) => error!("Monitor failed: {:?}", e),
        Err(e) => error!("Monitor panicked: {:?}", e),
    }

    info!("Shutting down");
}

/// Transient errors worth retrying — the bitcoind RPC class (dropped/refused
/// connection, bitcoind restarting, wallet mid-load). DB, config, and IPC errors
/// are real and are not retried.
fn is_retryable(e: &MonitorError) -> bool {
    matches!(e, MonitorError::BitcoinRpcError(_))
}

/// Side-effects that need to be executed after processing blocks
#[derive(Debug)]
enum SideEffect {
    ImportAddress {
        address: bitcoin::Address,
        label: String,
        timestamp: u32, // block.header.time
    },
}

// TODO use generics for rpc + add a trait for the monitor
struct Monitor<D: Database> {
    db: D,
    rpc: bitcoincore_rpc::Client,
    watchonly_rpc: bitcoincore_rpc::Client,
    sync_batch_size: u64,
    check_interval: Duration,
    /// Height of the next Bitcoin block to process.
    next_height: u64,
    cancel_token: CancellationToken,
    side_effects: Vec<SideEffect>,
    reward_tracker: Option<RewardTracker>,
}

impl<D> Monitor<D>
where
    D: Database,
{
    fn new(
        db: D,
        rpc: bitcoincore_rpc::Client,
        watchonly_rpc: bitcoincore_rpc::Client,
        sync_batch_size: u64,
        check_interval: Duration,
        cancel_token: CancellationToken,
    ) -> Self {
        Self {
            db,
            rpc,
            watchonly_rpc,
            sync_batch_size,
            check_interval,
            cancel_token,
            next_height: 0,
            side_effects: Vec::new(),
            reward_tracker: None,
        }
    }

    #[cfg(feature = "emission_chain")]
    /// Sets the reward tracker. Must be called to enable reward bookkeeping.
    pub fn set_reward_tracker(&mut self) {
        self.reward_tracker = Some(RewardTracker::new());
    }

    /// Syncs with the Bitcoin network, from `start_height` when no Bitcoin block is processed
    /// Returns `Ok(true)` if it finished syncing
    async fn sync(&mut self, start_height: u64) -> Result<bool, MonitorError> {
        info!("Syncing...");

        let last_processed = self
            .db
            .get_last_processed_block()
            .map_err(MonitorError::CannotGetMonitorInfo)?;
        self.next_height = last_processed.map_or(start_height, |height| height + 1);

        loop {
            if self.cancel_token.is_cancelled() {
                debug!("Cancellation requested, stopping sync");
                return Ok(false);
            }

            // Get the latest block height
            let latest_block_height = self.get_latest_confirmed_height()?;

            debug!("Latest confirmed block height: {}", latest_block_height);

            // A monitor with no processed Bitcoin block waits until its start height is final
            let none_processed = last_processed.is_none() && self.next_height == start_height;
            if !none_processed && self.next_height > latest_block_height + 1 {
                error!("Next block height is beyond the latest block height. Aborting.");
                return Err(MonitorError::BlockHeightAheadOfTip(
                    latest_block_height,
                    self.next_height,
                ));
            }

            // Catch up in batched windows. Each window is committed in one database
            // write transaction, so a stop mid-window resumes at the start of that window.
            while self.next_height <= latest_block_height {
                if self.cancel_token.is_cancelled() {
                    debug!("Cancellation requested, stopping sync");
                    return Ok(false);
                }

                let window_start = self.next_height;
                let window_end = (window_start + self.sync_batch_size - 1).min(latest_block_height);

                let blocks = bitcoin_utils::fetch_blocks_batched(
                    self.rpc.get_jsonrpc_client(),
                    window_start,
                    window_end,
                )?;
                self.process_blocks(window_start, blocks)?;

                info!(
                    "Synced blocks {}..={} (tip {})",
                    window_start, window_end, latest_block_height
                );
            }

            // Refetch the latest block height
            let latest_block_height = self.get_latest_confirmed_height()?;

            // Check if we are up-to-date
            if self.next_height > latest_block_height {
                info!("Sync completed");
                break;
            }
        }

        // Process any collected side effects
        self.process_side_effects()?;

        Ok(true)
    }

    async fn listen(&mut self) -> Result<(), MonitorError> {
        info!("Listening for new blocks");

        loop {
            if self.cancel_token.is_cancelled() {
                debug!("Cancellation requested, stopping listener");
                return Ok(());
            }

            match self.get_latest_confirmed_height() {
                Ok(block_count) => {
                    // It could happen, in regtest especially, that there are
                    // multiple blocks mined at once, so we need to process all of them
                    // and not just the most recent one
                    while self.next_height <= block_count {
                        let next_height = self.next_height;

                        match self.process_block(next_height).await {
                            Ok(_) => info!("Processed block {}", next_height),
                            Err(e) => {
                                error!("Error processing block {}: {:?}.", block_count, e);
                                // Retry logic can be added here if needed
                                return Err(e);
                            }
                        }
                    }
                }
                Err(e) => {
                    error!("Error fetching block count: {:?}", e);
                }
            }

            // Process any collected side effects
            self.process_side_effects()?;

            tokio::time::sleep(self.check_interval).await;
        }
    }

    fn import_watchonly_address(
        &mut self,
        address: bitcoin::Address,
        label: String,
        timestamp: u32,
    ) {
        self.side_effects.push(SideEffect::ImportAddress {
            address,
            label,
            timestamp,
        });
    }

    fn process_side_effects(&mut self) -> Result<(), MonitorError> {
        if self.side_effects.is_empty() {
            trace!("No side effects to process");
            return Ok(());
        }
        debug!("Processing side effects.");

        // Group import address effects
        let import_addresses: Vec<(bitcoin::Address, String, u32)> = self
            .side_effects
            .iter()
            .map(|effect| {
                let SideEffect::ImportAddress {
                    address,
                    label,
                    timestamp,
                } = effect;

                (address.clone(), label.clone(), *timestamp)
            })
            .collect();

        if !import_addresses.is_empty() {
            // Drop addresses whose descriptor is already registered in the watch-only wallet.
            //
            // `importdescriptors` adds the descriptor immediately (the address becomes `ismine`
            // and carries its label) and only then rescans historical blocks for its UTXOs in the
            // background. That rescan is slow and its RPC call routinely times out or returns
            // "wallet is rescanning" (handled below). Without this filter we would re-issue
            // `importdescriptors` on every poll cycle until we observe an `Ok` — but each call
            // contends the wallet lock and starves the running rescan, so the rescan never
            // finishes, the `Ok` never comes, and we loop forever (fleet-wide, one bitcoind).
            // Recognizing "already registered" lets us stop after the first attempt and let the
            // background rescan complete undisturbed.
            let pending: Vec<(bitcoin::Address, String, u32)> = import_addresses
                .into_iter()
                .filter(|(address, _, _)| {
                    // On a query error, assume not-imported and let the import below run — it is
                    // idempotent and its errors are swallowed, so this never gets stuck.
                    !bitcoin_ipc::wallet::is_address_imported(&self.watchonly_rpc, address)
                        .unwrap_or(false)
                })
                .collect();

            if pending.is_empty() {
                // Every queued address is registered (its background rescan finishes on its own).
                self.side_effects.clear();
                return Ok(());
            }

            // Import the not-yet-registered addresses in a batch, each with its own timestamp.
            match bitcoin_ipc::wallet::import_address_batch(&self.watchonly_rpc, &pending) {
                Ok(_) => {
                    debug!("Imported {} addresses in batch.", pending.len());
                    // Clear processed side effects
                    self.side_effects.clear();
                    return Ok(());
                }
                Err(e) => {
                    // import_address_batch() may:
                    // (1) time out (because importdescriptors may take minutes or hours:
                    // https://bitcoincore.org/en/doc/27.0.0/rpc/wallet/importdescriptors/)
                    // (2) Return error "Wallet is currently rescanning", if the import of
                    // another address is still in progress.
                    // In both cases the descriptor is (or will be) registered, so we swallow the
                    // error, keep the side effects, and re-check next cycle — where the filter
                    // above sees it registered and clears it, WITHOUT re-issuing importdescriptors.

                    // Case (1)
                    if matches!(
                        &e,
                        bitcoincore_rpc::Error::JsonRpc(
                            bitcoincore_rpc::jsonrpc::Error::Transport(_)
                        )
                    ) {
                        warn!("Watch-only import RPC transport error (timeout or connection); descriptor added, rescan continues in background.");
                        return Ok(());
                    }
                    // Case (2)
                    if matches!(&e, bitcoincore_rpc::Error::JsonRpc(_))
                        && e.to_string().to_lowercase().contains("rescanning")
                    {
                        warn!("Watch-only wallet is rescanning; descriptor added, will confirm next cycle.");
                        return Ok(());
                    }
                    return Err(e.into());
                }
            }
        }

        Ok(())
    }

    async fn sync_and_listen(&mut self) -> Result<(), MonitorError> {
        let syncing_completed = match self.sync(bitcoin_ipc::start_height()).await {
            Err(e) => {
                error!("Error syncing: {}", e);
                return Err(e);
            }
            Ok(r) => r,
        };

        // If sync is not completed, return early
        // Syncing could be interrupted by a cancellation request
        // or by an error
        if !syncing_completed {
            return Ok(());
        };

        if let Err(e) = self.listen().await {
            error!("Error listening: {}", e);
            return Err(e);
        }
        Ok(())
    }

    fn get_latest_confirmed_height(&self) -> Result<u64, MonitorError> {
        let latest = self.rpc.get_block_count()?;
        Ok(latest.saturating_sub(confirmations()))
    }

    async fn process_block(&mut self, block_height: u64) -> Result<(), MonitorError> {
        debug!("Processing block {}", block_height);
        let block_hash = self.rpc.get_block_hash(block_height)?;
        let block = self.rpc.get_block(&block_hash)?;
        self.process_blocks(block_height, vec![(block_hash, block)])
    }

    /// Processes consecutive already-fetched Bitcoin blocks, the first at `first_height`,
    /// in one database write transaction that also records the last processed height,
    /// and commits it once. Shared by `process_block` (at the tip) and the batched cold-sync path.
    /// Not async: the write transaction must stay on the thread that opened it.
    fn process_blocks(
        &mut self,
        first_height: u64,
        blocks: Vec<(BlockHash, Block)>,
    ) -> Result<(), MonitorError> {
        let db = self.db.clone();
        let mut txn = db.write_txn()?;
        let mut next_height = self.next_height;
        for (offset, (block_hash, block)) in blocks.into_iter().enumerate() {
            let height = first_height + offset as u64;
            if let Err(e) = self.process_block_data(&mut txn, height, block_hash, block) {
                error!("Error processing block {}: {:?}.", height, e);
                return Err(e);
            }
            debug!("Processed block {}", height);
            db.set_last_processed_block(&mut txn, height)?;

            // Reward bookkeeping hooks (must run after processing all tx in each block).
            if let Some(ref mut reward_tracker) = self.reward_tracker {
                if let Err(e) = reward_tracker.update_after_block(&db, &mut txn, height) {
                    error!(
                        "Error updating reward bookkeeping after block {}: {:?}",
                        height, e
                    );
                }
            }
            next_height = height + 1;
        }
        txn.commit().map_err(db::DbError::from)?;
        self.next_height = next_height;
        Ok(())
    }

    /// Processes an already-fetched Bitcoin block inside the write transaction `txn`.
    fn process_block_data(
        &mut self,
        txn: &mut RwTxn<'_>,
        block_height: u64,
        block_hash: BlockHash,
        block: Block,
    ) -> Result<(), MonitorError> {
        for tx in &block.txdata {
            // A panic on a transaction's content skips the transaction. A database write
            // transaction still open at the panic is dropped, which aborts it.
            let processing = std::panic::catch_unwind(AssertUnwindSafe(|| {
                self.process_transaction(txn, tx, block_height, block_hash, &block)
            }));
            match processing {
                Ok(result) => result?,
                Err(panic) => warn!(
                    "Skipping transaction {}: panic while processing it: {}",
                    tx.compute_txid(),
                    panic_message(panic.as_ref())
                ),
            }
        }

        // Activations and cutoffs take effect after the transactions of the Bitcoin block
        for outcome in epochs::process_cutoffs(&self.db, txn, block_height, block_hash)? {
            info!(
                "Subnet {} begins epoch {} at block {}",
                outcome.subnet_id, outcome.epoch, block_height
            );
            if let Some((number, committee)) = outcome.new_committee {
                let label = format!("{}-{}", outcome.subnet_id, number);
                self.import_watchonly_address(
                    committee.address_checked(),
                    label,
                    block.header.time,
                );
            }
        }

        Ok(())
    }

    fn process_transaction(
        &mut self,
        txn: &mut RwTxn<'_>,
        tx: &bitcoin::Transaction,
        block_height: u64,
        block_hash: BlockHash,
        block: &Block,
    ) -> Result<(), MonitorError> {
        let txid = tx.compute_txid();
        debug!("Processing transaction {}", txid);

        for record in collateral::record_collateral_spends(&self.db, txn, tx, block_height)? {
            info!(
                "Collateral {} of validator {} in subnet {} spent by {} at block {}",
                record.outpoint, record.pubkey, record.subnet_id, txid, block_height
            );
        }
        fund_utxos::record_spends(&self.db, txn, tx, block_height)?;

        for (_, ipc_message) in IpcMessage::from_reveal_inputs(tx) {
            match self.process_ipc_msg(txn, block_height, block_hash, block, tx, txid, ipc_message)
            {
                Ok(_) => {}
                Err(e) => self.handle_ipc_msg_error(txid, e)?,
            }
        }

        // Process outputs

        // TODO make a general way to find messages in outputs or from entire tx
        if let Ok(fund_msg) = ipc_lib::IpcFundSubnetMsg::from_tx(tx) {
            let ipc_message = IpcMessage::FundSubnet(fund_msg);

            match self.process_ipc_msg(txn, block_height, block_hash, block, tx, txid, ipc_message)
            {
                Ok(_) => {}
                Err(e) => self.handle_ipc_msg_error(txid, e)?,
            }
        } else if let Ok(checkpoint_msg) =
            ipc_lib::IpcCheckpointSubnetMsg::from_checkpoint_tx(&self.db, txn, tx)
        {
            let ipc_message = IpcMessage::CheckpointSubnet(checkpoint_msg);

            match self.process_ipc_msg(txn, block_height, block_hash, block, tx, txid, ipc_message)
            {
                Ok(_) => {}
                Err(e) => self.handle_ipc_msg_error(txid, e)?,
            }
        } else if let Ok(msg) = ipc_lib::IpcStakeCollateralMsg::from_tx(&self.db, txn, tx) {
            let ipc_message = IpcMessage::StakeCollateral(msg);

            match self.process_ipc_msg(txn, block_height, block_hash, block, tx, txid, ipc_message)
            {
                Ok(_) => {}
                Err(e) => self.handle_ipc_msg_error(txid, e)?,
            }
        } else if let Ok(msg) = ipc_lib::IpcUnstakeCollateralMsg::from_tx(&self.db, txn, tx) {
            let ipc_message = IpcMessage::UnstakeCollateral(msg);

            match self.process_ipc_msg(txn, block_height, block_hash, block, tx, txid, ipc_message)
            {
                Ok(_) => {}
                Err(e) => self.handle_ipc_msg_error(txid, e)?,
            }
        } else if let Ok(msg) = ipc_lib::IpcKillSubnetMsg::from_tx(&self.db, txn, tx) {
            let ipc_message = IpcMessage::KillSubnet(msg);

            match self.process_ipc_msg(txn, block_height, block_hash, block, tx, txid, ipc_message)
            {
                Ok(_) => {}
                Err(e) => self.handle_ipc_msg_error(txid, e)?,
            }
        } else if let Some(e) = self.output_parse_error(txn, tx) {
            warn!("Skipping IPC message in transaction {txid}: {e}");
        }

        Ok(())
    }

    /// The parse error of the IPC message whose tag is in the first push of the first output,
    /// or else in the first witness item of the first input; `None` without such a tag.
    /// The tag is read with non-minimal pushes allowed, so that the parsers' rejection of
    /// a non-minimal push is reported too.
    fn output_parse_error(&self, txn: &RoTxn, tx: &bitcoin::Transaction) -> Option<IpcLibError> {
        let output_tag = tx.output.first().and_then(|output| {
            output
                .script_pubkey
                .instructions()
                .find_map(|ins| match ins {
                    Ok(Instruction::PushBytes(data)) => Some(IpcTag::from_payload(data.as_bytes())),
                    _ => None,
                })
                .flatten()
        });
        let witness_tag = || {
            let witness = tx.input.first()?.witness.nth(0)?;
            IpcTag::from_payload(&bitcoin_utils::concatenate_op_push_data(witness).ok()?)
        };
        match output_tag.or_else(witness_tag)? {
            IpcTag::FundSubnet => ipc_lib::IpcFundSubnetMsg::from_tx(tx).err(),
            IpcTag::CheckpointSubnet => {
                ipc_lib::IpcCheckpointSubnetMsg::from_checkpoint_tx(&self.db, txn, tx).err()
            }
            IpcTag::StakeCollateral => {
                ipc_lib::IpcStakeCollateralMsg::from_tx(&self.db, txn, tx).err()
            }
            IpcTag::UnstakeCollateral => {
                ipc_lib::IpcUnstakeCollateralMsg::from_tx(&self.db, txn, tx).err()
            }
            IpcTag::KillSubnet => ipc_lib::IpcKillSubnetMsg::from_tx(&self.db, txn, tx).err(),
            // Parsed from the witness in `process_transaction`
            IpcTag::CreateSubnet | IpcTag::JoinSubnet | IpcTag::BatchTransfer | IpcTag::JoinUe => {
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process_ipc_msg(
        &mut self,
        txn: &mut RwTxn<'_>,
        block_height: u64,
        block_hash: BlockHash,
        block: &Block,
        tx: &bitcoin::Transaction,
        txid: bitcoin::Txid,
        msg: IpcMessage,
    ) -> Result<(), MonitorError> {
        match msg {
            IpcMessage::CreateSubnet(create_subnet_msg) => {
                debug!("Found IPC message: {:?}", create_subnet_msg);
                create_subnet_msg.validate()?;
                // Save to db
                let subnet_genesis_info =
                    create_subnet_msg.save_to_db(&self.db, txn, block_height, txid)?;

                let (whitelist_addr, label) = subnet_genesis_info.whitelist_address_label();

                self.import_watchonly_address(whitelist_addr, label, block.header.time);

                info!(
                    "Processed CreateSubnet for Subnet ID: {}",
                    subnet_genesis_info.subnet_id
                );

                Ok(())
            }

            IpcMessage::JoinSubnet(mut join_subnet_msg) => {
                join_subnet_msg.collateral = match tx.output.first() {
                    Some(output) => output.value,
                    None => {
                        debug!("Found IPC message: {:?}", join_subnet_msg);
                        return Err(MonitorError::IpcTxInvalid(
                            "Transaction output must be non zero".to_string(),
                        ));
                    }
                };
                debug!("Found IPC message: {:?}", join_subnet_msg);

                let genesis_info = self
                    .db
                    .get_subnet_genesis_info_txn(txn, join_subnet_msg.subnet_id)
                    .map_err(|e| {
                        error!("Error getting subnet info from Db: {}", e);
                        MonitorError::DbError(e)
                    })?
                    .ok_or(ipc_lib::IpcValidateError::InvalidMsg(format!(
                        "Subnet {} not found.",
                        join_subnet_msg.subnet_id
                    )))?;

                let subnet_state = self
                    .db
                    .get_subnet_state_txn(txn, join_subnet_msg.subnet_id)
                    .map_err(MonitorError::DbError)?;

                join_subnet_msg.validate_for_subnet(&genesis_info, &subnet_state)?;

                join_subnet_msg.validate()?;
                if let Some(subnet) =
                    join_subnet_msg.save_to_db(&self.db, txn, block_height, block_hash, txid)?
                {
                    // Subnet bootstrapped
                    let (committee_addr, label) = subnet.committee_address_label();
                    self.import_watchonly_address(committee_addr, label, block.header.time);
                }

                info!(
                    "Processed JoinSubnet for Subnet ID: {} Validator XPK: {} Collateral: {}",
                    join_subnet_msg.subnet_id, join_subnet_msg.pubkey, join_subnet_msg.collateral
                );
                Ok(())
            }

            IpcMessage::FundSubnet(msg) => {
                debug!("Found IPC message: {:?}", msg);
                msg.validate()?;
                msg.save_to_db(
                    &self.db,
                    txn,
                    &tx.output[1].script_pubkey,
                    block_height,
                    block_hash,
                    txid,
                )?;
                info!(
                    "Processed FundSubnet for Subnet ID: {} Address: {} Amount: {}",
                    msg.subnet_id, msg.address, msg.amount
                );
                Ok(())
            }

            IpcMessage::CheckpointSubnet(msg) => {
                debug!("Found IPC message: {:#?}", msg);

                msg.validate()?;
                // The outputs that the inputs spend; a coinbase input spends none
                let spent = tx
                    .input
                    .iter()
                    .filter(|input| !input.previous_output.is_null())
                    .map(|input| {
                        let prev =
                            bitcoin_utils::commit_transaction(input, &block.txdata, |txid| {
                                self.rpc.get_raw_transaction(txid, None)
                            })?;
                        Ok(prev
                            .output
                            .get(input.previous_output.vout as usize)
                            .cloned())
                    })
                    .filter_map(Result::transpose)
                    .collect::<Result<Vec<_>, MonitorError>>()?;
                msg.check_inputs(&self.db, txn, tx, &spent)?;
                let checkpoint = msg.save_to_db(&self.db, txn, block_height, block_hash, txid)?;

                // Saved for the batch-transfer transaction, which spends the commitment output
                if ipc_lib::IpcCheckpointSubnetMsg::has_commitment_output(tx)? {
                    let mut wtxn = self.db.nested_write_txn(txn)?;
                    self.db.save_transaction(&mut wtxn, tx)?;
                    wtxn.commit().map_err(db::DbError::from)?;
                }

                info!(
                    "Processed CheckpointSubnet for Subnet ID: {} Subnet Height: {} Checkpoint Number: {} Epoch: {} Rotation: {}",
                    msg.subnet_id,
                    msg.checkpoint_height,
                    checkpoint.checkpoint_number,
                    checkpoint.epoch,
                    checkpoint.is_rotation_checkpoint
                );

                // Reward bookkeeping hooks after a checkpoint.

                if let Some(ref mut reward_tracker) = self.reward_tracker {
                    match reward_tracker.update_after_checkpoint(
                        &self.db,
                        txn,
                        block_height,
                        msg.subnet_id,
                        &checkpoint,
                    ) {
                        Ok(_) => info!("Updated reward bookkeeping after checkpoint"),
                        Err(e) => error!(
                            "Error updating reward bookkeeping after checkpoint: {:?}",
                            e
                        ),
                    }
                }

                Ok(())
            }

            IpcMessage::BatchTransfer(mut msg) => {
                debug!("Found IPC message: {:#?}", msg);
                msg.process(&self.db, txn, block_height, block_hash, tx)?;
                info!(
                    "Processed BatchTransfer for Subnet ID: {} Checkpoint Txid: {}",
                    msg.subnet_id, msg.checkpoint_txid,
                );
                Ok(())
            }

            IpcMessage::StakeCollateral(msg) => {
                debug!("Found IPC message: {:?}", msg);
                msg.validate()?;
                collateral::refuse_ue_member(&self.db, txn, msg.subnet_id, &msg.pubkey)?;
                msg.save_to_db(&self.db, txn, block_height, block_hash, txid)?;
                info!(
                    "Processed StakeCollateral for Subnet ID: {} Validator XPK: {} Amount: {}",
                    msg.subnet_id, msg.pubkey, msg.amount
                );
                Ok(())
            }

            IpcMessage::UnstakeCollateral(msg) => {
                debug!("Found IPC message: {:?}", msg);
                msg.validate()?;
                if let Some(pubkey) = &msg.pubkey {
                    collateral::refuse_ue_member(&self.db, txn, msg.subnet_id, pubkey)?;
                }
                msg.save_to_db(&self.db, txn, block_height, block_hash, txid)?;
                info!(
                    "Processed UnstakeCollateral for Subnet ID: {} Validator XPK: {:?} Amount: {}",
                    msg.subnet_id, msg.pubkey, msg.amount
                );
                Ok(())
            }

            IpcMessage::JoinUe { input, msg } => {
                debug!("Found IPC message in input {}: {:?}", input, msg);

                let commit =
                    bitcoin_utils::commit_transaction(&tx.input[input], &block.txdata, |txid| {
                        self.rpc.get_raw_transaction(txid, None)
                    })?;
                let secp = bitcoin::secp256k1::Secp256k1::new();
                let context =
                    collateral::join_context(&self.db, txn, msg.join.subnet_id, block_height)?;
                let checked =
                    collateral::check_join_ue(&secp, tx, input, &commit, block_height, &context)
                        .map_err(|e| MonitorError::IpcTxInvalid(e.to_string()))?;
                let spent = bitcoin_utils::spent_before_reveal(
                    &checked.outpoint,
                    tx,
                    block_height,
                    &block.txdata,
                    // Unspent at the Bitcoin chain tip, unconfirmed transactions not counted.
                    |outpoint| -> Result<Option<u64>, bitcoincore_rpc::Error> {
                        self.rpc
                            .get_tx_out(&outpoint.txid, outpoint.vout, Some(false))?
                            .map(|out| {
                                self.rpc
                                    .get_block_header_info(&out.bestblock)
                                    .map(|tip| tip.height as u64)
                            })
                            .transpose()
                    },
                    |txid| -> Result<u64, bitcoincore_rpc::Error> {
                        let hash = self
                            .rpc
                            .get_raw_transaction_info(txid, None)?
                            .blockhash
                            .ok_or(bitcoincore_rpc::Error::UnexpectedStructure)?;
                        Ok(self.rpc.get_block_header_info(&hash)?.height as u64)
                    },
                    |height| {
                        self.rpc
                            .get_block_hash(height)
                            .and_then(|hash| self.rpc.get_block(&hash))
                            .map(|block| block.txdata)
                    },
                )?;
                if spent {
                    return Err(MonitorError::IpcTxInvalid(format!(
                        "Collateral UTXO {} is spent before the reveal transaction {txid}",
                        checked.outpoint
                    )));
                }

                if let Some(subnet) = collateral::process_join_ue(
                    &self.db,
                    txn,
                    &checked,
                    txid,
                    block_height,
                    block_hash,
                )? {
                    // Subnet bootstrapped
                    let (committee_addr, label) = subnet.committee_address_label();
                    self.import_watchonly_address(committee_addr, label, block.header.time);
                }

                let join = &checked.msg.join;
                info!(
                    "Processed JoinUe for Subnet ID: {} Validator XPK: {} Collateral: {} Timeout: {}",
                    join.subnet_id, join.pubkey, join.collateral, checked.msg.timeout
                );
                Ok(())
            }

            IpcMessage::KillSubnet(msg) => {
                debug!("Found IPC message: {:?}", msg);
                msg.validate()?;
                msg.save_to_db(&self.db, txn, block_height, block_hash, txid)?;
                info!(
                    "Processed KillSubnet for Subnet ID: {} Validator XPK: {:?}",
                    msg.subnet_id, msg.pubkey,
                );
                Ok(())
            }
        }
    }

    /// Helper function to handle IPC message processing errors
    fn handle_ipc_msg_error(
        &self,
        txid: bitcoin::Txid,
        error: MonitorError,
    ) -> Result<(), MonitorError> {
        match error {
            // Ignorable errors: caused by the message's content
            MonitorError::IpcMsgInvalid(_)
            | MonitorError::IpcTxInvalid(_)
            | MonitorError::IpcMsgProcessingError(
                IpcLibError::IpcValidateError(_)
                | IpcLibError::MsgParseError(..)
                | IpcLibError::MultisigError(_)
                | IpcLibError::DbError(db::DbError::InvalidChange(_)),
            ) => {
                warn!("Skipping IPC message in transaction {txid}: {error}");
                Ok(())
            }
            // Propagate all other errors
            e => {
                error!("Fatal error processing IPC message: {:?}", e);
                Err(e)
            }
        }
    }
}

fn panic_message(panic: &(dyn Any + Send)) -> &str {
    if let Some(message) = panic.downcast_ref::<&str>() {
        message
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message
    } else {
        "unknown panic payload"
    }
}

#[derive(Error, Debug)]
pub enum MonitorError {
    #[error("Next block height beyond tip. Latest: {0}. Next: {1}")]
    BlockHeightAheadOfTip(u64, u64),

    #[error("IPC message error: {0}")]
    IpcTxInvalid(String),

    /// Returned when an IPC message is invalid
    /// The message is ignored
    #[error(transparent)]
    IpcMsgInvalid(#[from] ipc_lib::IpcValidateError),

    /// Returned when there was an error processing
    /// an IPC message
    ///
    /// Fatal, except for the variants caused by the message's content
    /// (see `handle_ipc_msg_error`)
    #[error(transparent)]
    IpcMsgProcessingError(#[from] IpcLibError),

    #[error("Cannot get last processed block: {0}")]
    CannotGetMonitorInfo(db::DbError),

    #[error(transparent)]
    DbError(#[from] db::DbError),

    #[error(transparent)]
    BitcoinRpcError(#[from] bitcoincore_rpc::Error),

    #[error("Invalid configuration: {0}")]
    ConfigError(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_poll_interval_accepts_a_fraction_of_a_second() {
        assert_eq!(poll_interval_of(Some("0.2")), Duration::from_millis(200));
        assert_eq!(poll_interval_of(Some("3")), Duration::from_secs(3));
        assert_eq!(poll_interval_of(None), Duration::from_secs(30));
        for value in [
            None,
            Some(""),
            Some("fast"),
            Some("0"),
            Some("-1"),
            Some("NaN"),
            Some("inf"),
        ] {
            assert_eq!(poll_interval_of(value), DEFAULT_POLL_INTERVAL, "{value:?}");
        }
    }
    use bitcoin::blockdata::constants::genesis_block;
    use bitcoin::consensus::encode::serialize_hex;
    use bitcoin::hashes::{sha256, Hash};
    use bitcoin::script::PushBytesBuf;
    use bitcoin::secp256k1::{Keypair, Secp256k1, SecretKey};
    use bitcoin::{
        absolute, transaction, Address, Amount, CompactTarget, Network, OutPoint, ScriptBuf,
        Transaction, TxIn, TxMerkleNode, TxOut, Txid, Witness, XOnlyPublicKey,
    };
    use bitcoin_ipc::ipc_lib::{
        IpcCheckpointSubnetMsg, IpcCreateSubnetMsg, IpcCrossSubnetTransfer, IpcJoinSubnetMsg,
        IpcWithdrawal, SubnetId,
    };
    use bitcoin_ipc::rewards::RewardConfig;
    use bitcoin_ipc::DEFAULT_BTC_FEE_RATE;
    use bitcoincore_rpc::{jsonrpc, Client};
    use heed::types::{Bytes, Str};
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    async fn test_monitor() -> (Monitor<HeedDb>, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (monitor_at(&dir).await, dir)
    }

    /// A monitor on the database in `dir`
    async fn monitor_at(dir: &TempDir) -> Monitor<HeedDb> {
        // Processing a Bitcoin block makes no RPC call, so the clients never connect
        let rpc = || Client::new("http://127.0.0.1:1", bitcoincore_rpc::Auth::None).unwrap();
        monitor_with(db_at(dir).await, rpc, 1)
    }

    async fn db_at(dir: &TempDir) -> HeedDb {
        HeedDb::new(dir.path().to_str().unwrap(), false)
            .await
            .unwrap()
    }

    fn monitor_with(db: HeedDb, rpc: impl Fn() -> Client, batch_size: u64) -> Monitor<HeedDb> {
        eth_utils::set_fvm_network();
        Monitor::new(
            db,
            rpc(),
            rpc(),
            batch_size,
            Duration::from_secs(1),
            CancellationToken::new(),
        )
    }

    /// Bitcoin L1 node that serves the Bitcoin blocks of a chain, by height
    struct BitcoinChain {
        blocks: Vec<Block>,
        unavailable_height: Mutex<Option<u64>>,
        fetched_heights: Mutex<Vec<u64>>,
    }

    struct ChainRpc(Arc<BitcoinChain>);

    impl jsonrpc::client::Transport for ChainRpc {
        fn send_request(
            &self,
            request: jsonrpc::Request,
        ) -> Result<jsonrpc::Response, jsonrpc::Error> {
            let chain = &self.0;
            let params: Vec<serde_json::Value> = request
                .params
                .map(|params| serde_json::from_str(params.get()).unwrap())
                .unwrap_or_default();
            let result = match request.method {
                "getblockcount" => Ok(serde_json::json!(chain.blocks.len() - 1)),
                "getblockhash" => {
                    let height = params[0].as_u64().unwrap() as usize;
                    Ok(serde_json::json!(chain.blocks[height].block_hash()))
                }
                "getblock" => {
                    let hash = params[0].as_str().unwrap();
                    let height = chain
                        .blocks
                        .iter()
                        .position(|block| block.block_hash().to_string() == hash)
                        .unwrap();
                    if *chain.unavailable_height.lock().unwrap() == Some(height as u64) {
                        Err(jsonrpc::error::RpcError {
                            code: -1,
                            message: "Bitcoin block unavailable".into(),
                            data: None,
                        })
                    } else {
                        chain.fetched_heights.lock().unwrap().push(height as u64);
                        Ok(serde_json::json!(serialize_hex(&chain.blocks[height])))
                    }
                }
                "getrawtransaction" => {
                    let txid = params[0].as_str().unwrap();
                    chain
                        .blocks
                        .iter()
                        .flat_map(|block| &block.txdata)
                        .find(|tx| tx.compute_txid().to_string() == txid)
                        .map(|tx| serde_json::json!(serialize_hex(tx)))
                        .ok_or(jsonrpc::error::RpcError {
                            code: -5,
                            message: "No such mempool or blockchain transaction".into(),
                            data: None,
                        })
                }
                method => panic!("unexpected Bitcoin RPC method: {method}"),
            };
            let (result, error) = match result {
                Ok(result) => (Some(jsonrpc::arg(result)), None),
                Err(error) => (None, Some(error)),
            };
            Ok(jsonrpc::Response {
                result,
                error,
                id: request.id,
                jsonrpc: Some("2.0".into()),
            })
        }

        fn send_batch(
            &self,
            requests: &[jsonrpc::Request],
        ) -> Result<Vec<jsonrpc::Response>, jsonrpc::Error> {
            requests
                .iter()
                .cloned()
                .map(|r| self.send_request(r))
                .collect()
        }

        fn fmt_target(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("test chain")
        }
    }

    fn bitcoin_chain(tip_height: u64) -> Arc<BitcoinChain> {
        let mut blocks = vec![genesis_block(Network::Regtest)];
        for height in 1..=tip_height as u32 {
            let mut block = genesis_block(Network::Regtest);
            block.header.prev_blockhash = blocks.last().unwrap().block_hash();
            block.header.time += height;
            block.header.nonce = height;
            blocks.push(block);
        }
        Arc::new(BitcoinChain {
            blocks,
            unavailable_height: Mutex::new(None),
            fetched_heights: Mutex::new(Vec::new()),
        })
    }

    fn monitor_on_chain(
        db: &HeedDb,
        chain: &Arc<BitcoinChain>,
        batch_size: u64,
    ) -> Monitor<HeedDb> {
        let rpc =
            || Client::from_jsonrpc(jsonrpc::Client::with_transport(ChainRpc(Arc::clone(chain))));
        monitor_with(db.clone(), rpc, batch_size)
    }

    fn set_last_processed_block(db: &HeedDb, height: u64) {
        let mut txn = db.write_txn().unwrap();
        db.set_last_processed_block(&mut txn, height).unwrap();
        txn.commit().unwrap();
    }

    /// Opens the LMDB environment in `dir` directly; the monitor on `dir` must be dropped first
    fn raw_env(dir: &TempDir) -> heed::Env {
        unsafe {
            heed::EnvOpenOptions::new()
                .max_dbs(32)
                .open(dir.path())
                .unwrap()
        }
    }

    /// The key and value of each record of a database, as raw bytes.
    type RawRecords = Vec<(Vec<u8>, Vec<u8>)>;

    /// Every record of every database in `dir`, as raw bytes, by database name
    fn db_records(dir: &TempDir) -> Vec<(String, RawRecords)> {
        let env = raw_env(dir);
        let rtxn = env.read_txn().unwrap();
        let main: heed::Database<Str, Bytes> = env.open_database(&rtxn, None).unwrap().unwrap();
        let names: Vec<String> = main
            .iter(&rtxn)
            .unwrap()
            .map(|record| record.unwrap().0.to_owned())
            .collect();
        names
            .into_iter()
            .map(|name| {
                let db: heed::Database<Bytes, Bytes> =
                    env.open_database(&rtxn, Some(&name)).unwrap().unwrap();
                let records = db
                    .iter(&rtxn)
                    .unwrap()
                    .map(|record| {
                        let (key, value) = record.unwrap();
                        (key.to_vec(), value.to_vec())
                    })
                    .collect();
                (name, records)
            })
            .collect()
    }

    /// Overwrites every record in `dir` except the last processed height with a byte that no
    /// record decodes from
    fn corrupt_records(dir: &TempDir) {
        let records = db_records(dir);
        let env = raw_env(dir);
        let mut wtxn = env.write_txn().unwrap();
        for (name, records) in records {
            let db: heed::Database<Bytes, Bytes> =
                env.open_database(&wtxn, Some(&name)).unwrap().unwrap();
            for (key, _) in records {
                if key != b"monitor:last_processed_block" {
                    db.put(&mut wtxn, &key, &[0xff]).unwrap();
                }
            }
        }
        wtxn.commit().unwrap();
    }

    /// LMDB writes its data file only when a write transaction with writes commits
    fn db_data_file(dir: &TempDir) -> Vec<u8> {
        std::fs::read(dir.path().join("data.mdb")).unwrap()
    }

    /// Processes `block` at `height` in one database write transaction and commits it
    fn process_and_commit(monitor: &mut Monitor<HeedDb>, height: u64, block: Block) {
        let db = monitor.db.clone();
        let mut txn = db.write_txn().unwrap();
        monitor
            .process_block_data(&mut txn, height, BlockHash::all_zeros(), block)
            .unwrap();
        txn.commit().unwrap();
    }

    fn bitcoin_block(txdata: Vec<Transaction>) -> Block {
        Block {
            header: bitcoin::block::Header {
                version: bitcoin::block::Version::ONE,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::all_zeros(),
                time: 0,
                bits: CompactTarget::from_consensus(0),
                nonce: 0,
            },
            txdata,
        }
    }

    /// Transaction carrying `data` in its input witness, as a reveal transaction does.
    /// The spent outpoint is derived from `data`, so different data gives different txids.
    fn reveal_tx(data: &[u8], output: Vec<TxOut>) -> Transaction {
        let previous_output = OutPoint {
            txid: Txid::from_byte_array(sha256::Hash::hash(data).to_byte_array()),
            vout: 0,
        };
        let script = bitcoin_utils::make_push_data_script(data);
        Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output,
                witness: Witness::from_slice(&[script.to_bytes(), vec![0xc0; 33]]),
                ..Default::default()
            }],
            output,
        }
    }

    /// Transaction carrying `data` in an OP_RETURN output, followed by a payment output
    fn op_return_tx(data: &[u8]) -> Transaction {
        let op_return = TxOut {
            value: Amount::ZERO,
            script_pubkey: bitcoin_utils::make_op_return_script(
                PushBytesBuf::try_from(data.to_vec()).unwrap(),
            ),
        };
        let mut tx = reveal_tx(data, vec![op_return, payment(10_000)]);
        tx.input[0].witness.clear();
        tx
    }

    /// Transaction without IPC data that pays 200_000 sat to `script_pubkey` in outputs 0 and 1
    fn funding_tx(seed: &[u8], script_pubkey: ScriptBuf) -> Transaction {
        let output = TxOut {
            value: Amount::from_sat(200_000),
            script_pubkey,
        };
        let mut tx = reveal_tx(seed, vec![output.clone(), output]);
        tx.input[0].witness.clear();
        tx
    }

    /// A wallet entry for output `vout` of `tx`, listed at the multisig of `signer`
    fn listed_output(
        tx: &Transaction,
        vout: u32,
        signer: &ipc_lib::CheckpointSigner,
    ) -> bitcoincore_rpc::json::ListUnspentResultEntry {
        bitcoincore_rpc::json::ListUnspentResultEntry {
            txid: tx.compute_txid(),
            vout,
            address: None,
            label: None,
            redeem_script: None,
            witness_script: None,
            script_pub_key: signer.address.script_pubkey(),
            amount: tx.output[vout as usize].value,
            confirmations: 10,
            spendable: true,
            solvable: true,
            descriptor: None,
            safe: true,
        }
    }

    fn payment(sat: u64) -> TxOut {
        TxOut {
            value: Amount::from_sat(sat),
            script_pubkey: ScriptBuf::new(),
        }
    }

    /// `tag` followed by `len` bytes
    fn tagged(tag: &str, len: usize) -> Vec<u8> {
        [tag.as_bytes(), &vec![1; len]].concat()
    }

    fn pubkey(seed: u8) -> XOnlyPublicKey {
        let secret = SecretKey::from_slice(&[seed; 32]).unwrap();
        Keypair::from_secret_key(&Secp256k1::new(), &secret)
            .x_only_public_key()
            .0
    }

    fn create_subnet_msg(
        min_validator_stake: Amount,
        whitelist: Vec<XOnlyPublicKey>,
    ) -> IpcCreateSubnetMsg {
        IpcCreateSubnetMsg {
            min_validator_stake,
            power_unit_exponent: 4,
            min_validators: whitelist.len() as u16,
            bottomup_check_period: 10,
            active_validators_limit: 20,
            min_cross_msg_fee: Amount::from_sat(50),
            whitelist,
            epoch_length: 10,
            min_timeout: 1,
            max_timeout: 1000,
            min_deposit: Amount::from_sat(330),
            kill_vote_period: 36,
            kill_delay_period: 5,
        }
    }

    /// A join message of the validator `pubkey(seed)`
    fn join_msg_bytes(subnet_id: SubnetId, seed: u8) -> Vec<u8> {
        IpcJoinSubnetMsg {
            subnet_id,
            collateral: Amount::ZERO,
            ip: "127.0.0.1:26656".parse().unwrap(),
            backup_address: Address::p2tr(
                &Secp256k1::new(),
                pubkey(seed),
                None,
                bitcoin_ipc::network(),
            )
            .into_unchecked(),
            pubkey: pubkey(seed),
        }
        .to_bytes()
        .unwrap()
    }

    /// Processes the `malformed` transactions in a Bitcoin block and checks that none of them
    /// writes to the database; then processes them again, followed by a valid create-subnet
    /// transaction in the same Bitcoin block, and checks that the valid one is handled.
    async fn assert_skipped(
        monitor: &mut Monitor<HeedDb>,
        dir: &TempDir,
        malformed: Vec<Transaction>,
    ) {
        let before = db_data_file(dir);
        process_and_commit(monitor, 2, bitcoin_block(malformed.clone()));
        assert!(
            db_data_file(dir) == before,
            "a skipped transaction wrote to the database"
        );

        let msg = create_subnet_msg(Amount::from_sat(10_000), vec![pubkey(9)]);
        let valid = reveal_tx(&msg.to_bytes().unwrap(), vec![payment(10_000)]);
        let subnet_id = SubnetId::from_txid(&valid.compute_txid());
        let mut txdata = malformed;
        txdata.push(valid);
        process_and_commit(monitor, 3, bitcoin_block(txdata));
        assert!(monitor
            .db
            .get_subnet_genesis_info(subnet_id)
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn test_skips_malformed_create_subnet() {
        let (mut monitor, dir) = test_monitor().await;
        let msg = create_subnet_msg(Amount::from_sat(10_000), vec![pubkey(1), pubkey(2)]);
        let bytes = msg.to_bytes().unwrap();

        // A create-subnet message with all the fields of the current format and one more
        let with_extra_fields = postcard::to_stdvec(&(
            10_000u64,
            4u8,
            2u16,
            10u64,
            20u16,
            50u64,
            vec![pubkey(1), pubkey(2)],
            100u64,
            10u32,
            100u32,
            1_000u64,
            10u64,
            10u64,
            10u64,
        ))
        .unwrap();

        let mut unknown_tag = bytes.clone();
        unknown_tag[..6].copy_from_slice(b"IPCXXX");

        let mut invalid = msg.clone();
        invalid.min_validators = 0;

        assert_skipped(
            &mut monitor,
            &dir,
            vec![
                reveal_tx(&bytes[..bytes.len() / 2], vec![payment(10_000)]),
                reveal_tx(
                    &[b"IPCCRT".as_slice(), &with_extra_fields].concat(),
                    vec![payment(10_000)],
                ),
                reveal_tx(&[bytes.as_slice(), &[0]].concat(), vec![payment(10_000)]),
                reveal_tx(&unknown_tag, vec![payment(10_000)]),
                reveal_tx(&invalid.to_bytes().unwrap(), vec![payment(10_000)]),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn test_skips_malformed_join_subnet() {
        let (mut monitor, dir) = test_monitor().await;
        // A collateral below the minimum stake of one power unit
        let msg = create_subnet_msg(Amount::from_sat(10_000), vec![pubkey(1)]);
        let create = reveal_tx(&msg.to_bytes().unwrap(), vec![payment(10_000)]);
        let subnet_id = SubnetId::from_txid(&create.compute_txid());
        process_and_commit(&mut monitor, 1, bitcoin_block(vec![create]));

        let bytes = join_msg_bytes(subnet_id, 1);

        assert_skipped(
            &mut monitor,
            &dir,
            vec![
                reveal_tx(&bytes[..bytes.len() / 2], vec![payment(20_000)]),
                reveal_tx(
                    &join_msg_bytes(SubnetId::from_txid(&Txid::all_zeros()), 1),
                    vec![payment(20_000)],
                ),
                // Collateral below the minimum stake
                reveal_tx(&bytes, vec![payment(5_000)]),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn test_skips_malformed_fund_subnet() {
        let (mut monitor, dir) = test_monitor().await;
        assert_skipped(
            &mut monitor,
            &dir,
            vec![
                op_return_tx(&tagged("IPCFND", 10)),
                op_return_tx(&tagged("IPCFND", 40)),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn test_skips_malformed_checkpoint() {
        let (mut monitor, dir) = test_monitor().await;
        assert_skipped(
            &mut monitor,
            &dir,
            vec![
                op_return_tx(&tagged("IPCCPT", 10)),
                op_return_tx(&tagged("IPCCPT", 72)),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn test_skips_malformed_batch_transfer() {
        let (mut monitor, dir) = test_monitor().await;
        assert_skipped(
            &mut monitor,
            &dir,
            vec![
                reveal_tx(&tagged("IPCTFR", 0), vec![payment(10_000)]),
                reveal_tx(&tagged("IPCTFR", 40), vec![payment(10_000)]),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn test_skips_malformed_stake_collateral() {
        let (mut monitor, dir) = test_monitor().await;
        assert_skipped(
            &mut monitor,
            &dir,
            vec![
                op_return_tx(&tagged("IPCSTK", 10)),
                op_return_tx(&tagged("IPCSTK", 32)),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn test_skips_malformed_unstake_collateral() {
        let (mut monitor, dir) = test_monitor().await;
        assert_skipped(
            &mut monitor,
            &dir,
            vec![
                op_return_tx(&tagged("IPCUST", 10)),
                op_return_tx(&tagged("IPCUST", 72)),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn test_skips_malformed_kill_subnet() {
        let (mut monitor, dir) = test_monitor().await;
        assert_skipped(
            &mut monitor,
            &dir,
            vec![
                op_return_tx(&tagged("IPCKIL", 10)),
                op_return_tx(&tagged("IPCKIL", 64)),
            ],
        )
        .await;
    }

    /// Warnings logged by the tests of this module; the first call installs the logger
    fn warnings() -> &'static std::sync::Mutex<Vec<String>> {
        struct Capture;
        impl log::Log for Capture {
            fn enabled(&self, metadata: &log::Metadata) -> bool {
                metadata.level() <= log::Level::Warn
            }
            fn log(&self, record: &log::Record) {
                if self.enabled(record.metadata()) {
                    if let Ok(mut warnings) = warnings().lock() {
                        warnings.push(record.args().to_string());
                    }
                }
            }
            fn flush(&self) {}
        }
        static WARNINGS: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
            std::sync::OnceLock::new();
        WARNINGS.get_or_init(|| {
            log::set_logger(&Capture).unwrap();
            log::set_max_level(log::LevelFilter::Warn);
            std::sync::Mutex::new(Vec::new())
        })
    }

    #[tokio::test]
    async fn test_warns_on_unparsable_ipc_payload() {
        warnings();
        let (mut monitor, _dir) = test_monitor().await;
        let mut non_minimal_push = op_return_tx(b"IPCFND");
        // OP_RETURN OP_PUSHDATA1 0x06 "IPCFND"
        non_minimal_push.output[0].script_pubkey =
            bitcoin::ScriptBuf::from_bytes([&[0x6a, 0x4c, 0x06][..], b"IPCFND"].concat());
        let tagged = vec![
            reveal_tx(
                &[b"IPCCRT".as_slice(), &[0xff; 3]].concat(),
                vec![payment(10_000)],
            ),
            op_return_tx(&[b"IPCFND".as_slice(), &[0xff; 3]].concat()),
            reveal_tx(
                &[b"IPCTFR".as_slice(), &[0xff; 3]].concat(),
                vec![payment(10_000)],
            ),
            non_minimal_push,
        ];
        let ordinary = op_return_tx(b"not an IPC message");
        let mut txdata = tagged.clone();
        txdata.push(ordinary.clone());

        process_and_commit(&mut monitor, 2, bitcoin_block(txdata));

        let warnings = warnings().lock().unwrap().clone();
        let warned = |tx: &Transaction| {
            let txid = tx.compute_txid().to_string();
            warnings.iter().any(|w| w.contains(&txid))
        };
        assert!(tagged.iter().all(warned));
        assert!(!warned(&ordinary));
    }

    #[tokio::test]
    async fn test_checkpoint_inputs_spend_the_multisig_of_the_signing_configuration() {
        // The Bitcoin network of the join's backup address
        eth_utils::set_fvm_network();
        let mut create_msg =
            create_subnet_msg(Amount::from_sat(10_000), vec![pubkey(1), pubkey(2)]);
        create_msg.min_validators = 1;
        let create = reveal_tx(&create_msg.to_bytes().unwrap(), vec![payment(10_000)]);
        let subnet_id = SubnetId::from_txid(&create.compute_txid());
        let bootstrap = bitcoin_block(vec![
            create,
            reveal_tx(&join_msg_bytes(subnet_id, 1), vec![payment(100_000)]),
        ]);
        let multisig = create_msg
            .multisig_address_from_whitelist(&subnet_id)
            .unwrap()
            .script_pubkey();
        // Outputs of Bitcoin block 2, which the monitor reads from its Bitcoin L1 node
        let wallet = funding_tx(b"wallet", ScriptBuf::new());
        let deposit = funding_tx(b"deposit", multisig.clone());
        let unknown = funding_tx(b"unknown", multisig.clone());
        let funds = bitcoin_block(vec![wallet.clone(), deposit.clone()]);
        let chain = Arc::new(BitcoinChain {
            blocks: vec![
                genesis_block(Network::Regtest),
                bootstrap.clone(),
                funds.clone(),
            ],
            unavailable_height: Mutex::new(None),
            fetched_heights: Mutex::new(Vec::new()),
        });
        let dir = tempfile::tempdir().unwrap();
        let db = db_at(&dir).await;
        let mut monitor = monitor_on_chain(&db, &chain, 1);
        let zero = BlockHash::all_zeros();
        monitor
            .process_blocks(1, vec![(zero, bootstrap), (zero, funds)])
            .unwrap();
        let signer = ipc_lib::CheckpointSigner::of_configuration(
            &subnet_id,
            &db.get_subnet_genesis_info(subnet_id)
                .unwrap()
                .unwrap()
                .whitelist_configuration(),
        )
        .unwrap();

        // A regular checkpoint of the subnet at `height` whose change pays `MS(C_wlist)`
        let checkpoint = |height: u64, inputs: &[(&Transaction, u32)]| {
            let msg = IpcCheckpointSubnetMsg {
                subnet_id,
                checkpoint_hash: sha256::Hash::hash(&height.to_be_bytes()),
                checkpoint_height: height,
                next_committee_configuration_number: 0,
                withdrawals: vec![],
                transfers: vec![],
                token_registrations: vec![],
                token_supply_adjustments: vec![],
                token_transfers: vec![],
                unstakes: vec![],
                change_address: Some(signer.address.as_unchecked().clone()),
                change_output: None,
                is_kill_checkpoint: false,
                is_rotation_checkpoint: false,
                slash_signatures: vec![],
            };
            let inputs: Vec<_> = inputs
                .iter()
                .map(|(tx, vout)| listed_output(tx, *vout, &signer))
                .collect();
            msg.build_checkpoint_psbt(
                &signer,
                &signer.address,
                false,
                DEFAULT_BTC_FEE_RATE,
                &inputs,
            )
            .unwrap()
            .unsigned_tx
        };
        // A valid OP_RETURN and change for the subnet, funded from an output of another address
        let forged = checkpoint(10, &[(&wallet, 0)]);
        let mixed = checkpoint(11, &[(&deposit, 0), (&wallet, 1)]);
        let honest = checkpoint(12, &[(&deposit, 1)]);
        // Spends the change of `honest` from the same Bitcoin block, which the node does not hold
        let change = honest
            .output
            .iter()
            .position(|output| output.script_pubkey == multisig)
            .unwrap() as u32;
        let next = checkpoint(13, &[(&honest, change)]);
        let block = bitcoin_block(vec![forged, mixed, honest.clone(), next.clone()]);
        monitor.process_blocks(3, vec![(zero, block)]).unwrap();
        let state = db.get_subnet_state(subnet_id).unwrap().unwrap();
        assert_eq!(state.last_checkpoint_number, Some(1));
        let recorded = |number| db.get_checkpoint(subnet_id, number).unwrap().unwrap().txid;
        assert_eq!(recorded(0), honest.compute_txid());
        assert_eq!(recorded(1), next.compute_txid());

        // A spent output that the node does not know stops the monitor
        let block = bitcoin_block(vec![checkpoint(14, &[(&unknown, 0)])]);
        assert!(monitor.process_blocks(4, vec![(zero, block)]).is_err());
    }

    #[tokio::test]
    async fn test_batch_records_as_one_bitcoin_block_at_a_time() {
        // Reward snapshot 0 spans Bitcoin blocks 2 to 4
        let reward_tracker = || {
            Some(RewardTracker::new_with_config(
                RewardConfig::new(2, 3).unwrap(),
            ))
        };
        let (mut single, single_dir) = test_monitor().await;
        single.reward_tracker = reward_tracker();
        let mut create_msg =
            create_subnet_msg(Amount::from_sat(10_000), vec![pubkey(1), pubkey(2)]);
        create_msg.min_validators = 1;
        // Every Bitcoin block after the activation is the cutoff of an epoch
        create_msg.epoch_length = 1;
        let create = reveal_tx(&create_msg.to_bytes().unwrap(), vec![payment(10_000)]);
        let subnet_id = SubnetId::from_txid(&create.compute_txid());
        let mut blocks = vec![
            // Power 10 bootstraps the subnet, which is activated after the Bitcoin block
            bitcoin_block(vec![
                create,
                reveal_tx(&tagged("IPCCRT", 10), vec![payment(10_000)]),
                reveal_tx(&join_msg_bytes(subnet_id, 1), vec![payment(100_000)]),
            ]),
            // A second validator joins: stake changes with configuration numbers 1 and 2
            bitcoin_block(vec![reveal_tx(
                &join_msg_bytes(subnet_id, 2),
                vec![payment(100_000)],
            )]),
        ];

        for (height, block) in (1..).zip(&blocks) {
            single
                .process_blocks(height, vec![(BlockHash::all_zeros(), block.clone())])
                .unwrap();
        }

        // A checkpoint that changes the configuration to the one with both validators, with a
        // withdrawal, a transfer to the subnet itself, a token registration, a mint and a token
        // transfer, and its batch transfer reveal transaction
        // The cutoff of epoch 2 made the configuration with both validators the waiting one;
        // `C_wlist` signs until the rotation checkpoint of epoch 1 adopts it
        let committee = single
            .db
            .get_subnet_state(subnet_id)
            .unwrap()
            .unwrap()
            .latest_committee()
            .clone();
        let signer = ipc_lib::CheckpointSigner::of_configuration(
            &subnet_id,
            &single
                .db
                .get_subnet_genesis_info(subnet_id)
                .unwrap()
                .unwrap()
                .whitelist_configuration(),
        )
        .unwrap();
        let token = alloy_primitives::Address::repeat_byte(0xaa);
        let checkpoint = IpcCheckpointSubnetMsg {
            subnet_id,
            checkpoint_hash: sha256::Hash::hash(b"checkpoint"),
            checkpoint_height: 10,
            next_committee_configuration_number: committee.configuration_number,
            withdrawals: vec![IpcWithdrawal {
                amount: Amount::from_sat(5_000),
                address: Address::p2tr(&Secp256k1::new(), pubkey(2), None, bitcoin_ipc::network())
                    .into_unchecked(),
            }],
            transfers: vec![IpcCrossSubnetTransfer {
                amount: Amount::from_sat(3_000),
                destination_subnet_id: subnet_id,
                subnet_multisig_address: Some(committee.multisig_address.clone()),
                subnet_user_address: alloy_primitives::Address::repeat_byte(1),
            }],
            token_registrations: vec![ipc_lib::IpcErcTokenRegistration {
                home_token_address: token,
                name: "Token".to_string(),
                symbol: "TKN".to_string(),
                decimals: 18,
                initial_supply: alloy_primitives::U256::from(1_000u64),
            }],
            token_supply_adjustments: vec![ipc_lib::IpcErcSupplyAdjustment {
                home_token_address: token,
                delta: alloy_primitives::I256::try_from(500i64).unwrap(),
            }],
            token_transfers: vec![ipc_lib::IpcCrossSubnetErcTransfer {
                home_subnet_id: subnet_id,
                home_token_address: token,
                amount: alloy_primitives::U256::from(100u64),
                destination_subnet_id: subnet_id,
                recipient: alloy_primitives::Address::repeat_byte(2),
            }],
            unstakes: vec![],
            change_address: Some(committee.multisig_address.clone()),
            change_output: None,
            is_kill_checkpoint: false,
            is_rotation_checkpoint: true,
            slash_signatures: vec![],
        };
        let funding = funding_tx(b"funding", signer.address.script_pubkey());
        let utxo = listed_output(&funding, 0, &signer);
        let checkpoint_tx = checkpoint
            .build_checkpoint_psbt(
                &signer,
                &committee.address_checked(),
                true,
                DEFAULT_BTC_FEE_RATE,
                &[utxo],
            )
            .unwrap()
            .extract_tx()
            .unwrap();
        let reveal = checkpoint
            .make_reveal_batch_transfer_tx(
                checkpoint_tx.compute_txid(),
                DEFAULT_BTC_FEE_RATE,
                &committee.address_checked(),
            )
            .unwrap()
            .unwrap();
        blocks.push(bitcoin_block(vec![funding, checkpoint_tx]));
        blocks.push(bitcoin_block(vec![reveal]));
        for (height, block) in (1..).zip(&blocks).skip(2) {
            single
                .process_blocks(height, vec![(BlockHash::all_zeros(), block.clone())])
                .unwrap();
        }

        let (mut batch, batch_dir) = test_monitor().await;
        batch.reward_tracker = reward_tracker();
        batch
            .process_blocks(
                1,
                blocks
                    .into_iter()
                    .map(|block| (BlockHash::all_zeros(), block))
                    .collect(),
            )
            .unwrap();

        assert_eq!(batch.next_height, 5);
        assert_eq!(batch.db.get_last_processed_block().unwrap(), Some(4));
        let state = batch.db.get_subnet_state(subnet_id).unwrap().unwrap();
        assert_eq!(state.last_checkpoint_number, Some(0));
        assert!(!batch
            .db
            .get_rootnet_msgs_by_height(subnet_id, 4)
            .unwrap()
            .is_empty());
        assert_eq!(
            state.committee.configuration_number,
            committee.configuration_number
        );
        let stake_change = batch.db.get_stake_change(subnet_id, 1).unwrap().unwrap();
        assert_eq!(stake_change.checkpoint_block_height, Some(3));
        // 1_000 registered plus 500 minted; the token transfer to the subnet itself nets zero
        assert_eq!(
            batch
                .db
                .get_token_balance(subnet_id, token, subnet_id)
                .unwrap(),
            alloy_primitives::U256::from(1_500u64)
        );
        let candidate = batch
            .db
            .get_reward_candidate_info(0, subnet_id)
            .unwrap()
            .unwrap();
        assert!(candidate.rewarded_amounts.is_some());
        assert!(batch.db.get_snapshot_result(0).unwrap().is_some());

        drop(single);
        drop(batch);
        assert_eq!(db_records(&batch_dir), db_records(&single_dir));
    }

    #[tokio::test]
    async fn test_failure_inside_batch_leaves_previous_batch() {
        let (mut monitor, dir) = test_monitor().await;
        let first = reveal_tx(
            &create_subnet_msg(Amount::from_sat(10_000), vec![pubkey(1)])
                .to_bytes()
                .unwrap(),
            vec![payment(10_000)],
        );
        let first_id = SubnetId::from_txid(&first.compute_txid());
        monitor
            .process_blocks(
                1,
                vec![(BlockHash::all_zeros(), bitcoin_block(vec![first]))],
            )
            .unwrap();

        // A join of the first subnet then fails to decode its genesis record: a database failure
        drop(monitor);
        corrupt_records(&dir);
        let before = db_records(&dir);
        let mut monitor = monitor_at(&dir).await;

        let second = reveal_tx(
            &create_subnet_msg(Amount::from_sat(10_000), vec![pubkey(2)])
                .to_bytes()
                .unwrap(),
            vec![payment(10_000)],
        );
        let second_id = SubnetId::from_txid(&second.compute_txid());
        let join = reveal_tx(&join_msg_bytes(first_id, 1), vec![payment(100_000)]);
        let result = monitor.process_blocks(
            2,
            vec![
                (BlockHash::all_zeros(), bitcoin_block(vec![second])),
                (BlockHash::all_zeros(), bitcoin_block(vec![join])),
            ],
        );

        assert!(matches!(result, Err(MonitorError::DbError(_))));
        assert_eq!(monitor.db.get_last_processed_block().unwrap(), Some(1));
        assert!(monitor
            .db
            .get_subnet_genesis_info(second_id)
            .unwrap()
            .is_none());
        drop(monitor);
        assert_eq!(db_records(&dir), before);
    }

    /// A message's child transaction dropped after its write, by an error return or by a panic,
    /// leaves no record. No message content fails after the first write, so both follow the
    /// write of a create-subnet message.
    #[tokio::test]
    async fn test_dropped_child_transaction_leaves_no_record() {
        let (mut monitor, _dir) = test_monitor().await;
        let msg = |seed| create_subnet_msg(Amount::from_sat(10_000), vec![pubkey(seed)]);
        let txs: Vec<Transaction> = (1..=4)
            .map(|seed| reveal_tx(&msg(seed).to_bytes().unwrap(), vec![payment(10_000)]))
            .collect();
        let ids: Vec<SubnetId> = txs
            .iter()
            .map(|tx| SubnetId::from_txid(&tx.compute_txid()))
            .collect();
        let db = monitor.db.clone();
        let mut txn = db.write_txn().unwrap();
        monitor
            .process_block_data(
                &mut txn,
                1,
                BlockHash::all_zeros(),
                bitcoin_block(vec![txs[0].clone()]),
            )
            .unwrap();

        let skipped: Result<(), IpcLibError> = (|| {
            let mut child = db.nested_write_txn(&mut txn)?;
            msg(2).save_to_db(&db, &mut child, 1, txs[1].compute_txid())?;
            Err(ipc_lib::IpcValidateError::InvalidMsg("after the first write".to_string()).into())
        })();
        assert!(skipped.is_err());
        let panicked = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let mut child = db.nested_write_txn(&mut txn).unwrap();
            msg(3)
                .save_to_db(&db, &mut child, 1, txs[2].compute_txid())
                .unwrap();
            panic!("after the first write");
        }));
        assert!(panicked.is_err());

        monitor
            .process_block_data(
                &mut txn,
                2,
                BlockHash::all_zeros(),
                bitcoin_block(vec![txs[3].clone()]),
            )
            .unwrap();
        db.set_last_processed_block(&mut txn, 2).unwrap();
        txn.commit().unwrap();

        let recorded: Vec<bool> = ids
            .iter()
            .map(|id| monitor.db.get_subnet_genesis_info(*id).unwrap().is_some())
            .collect();
        assert_eq!(recorded, [true, false, false, true]);
        assert_eq!(monitor.db.get_last_processed_block().unwrap(), Some(2));
    }

    #[tokio::test]
    async fn test_zero_confirmations_make_the_bitcoin_tip_final() {
        let dir = tempfile::tempdir().unwrap();
        let db = db_at(&dir).await;
        for tip_height in [0, 1, 100] {
            let monitor = monitor_on_chain(&db, &bitcoin_chain(tip_height), 1);
            assert_eq!(monitor.get_latest_confirmed_height().unwrap(), tip_height);
        }
    }

    #[tokio::test]
    async fn test_fresh_monitor_starts_at_the_start_height() {
        for tip_height in [0, 2] {
            let dir = tempfile::tempdir().unwrap();
            let db = db_at(&dir).await;
            let chain = bitcoin_chain(tip_height);

            assert!(monitor_on_chain(&db, &chain, 1).sync(0).await.unwrap());

            assert_eq!(
                *chain.fetched_heights.lock().unwrap(),
                (0..=tip_height).collect::<Vec<_>>()
            );
            assert_eq!(db.get_last_processed_block().unwrap(), Some(tip_height));
        }
    }

    #[tokio::test]
    async fn test_sync_does_not_skip_an_unavailable_bitcoin_block() {
        for unavailable_height in [1, 2, 3] {
            let dir = tempfile::tempdir().unwrap();
            let db = db_at(&dir).await;
            set_last_processed_block(&db, 0);
            let chain = bitcoin_chain(4);
            *chain.unavailable_height.lock().unwrap() = Some(unavailable_height);
            let mut monitor = monitor_on_chain(&db, &chain, 1);

            let _ = monitor.sync(0).await;
            assert!(db.get_last_processed_block().unwrap() < Some(unavailable_height));

            *chain.unavailable_height.lock().unwrap() = None;
            assert!(monitor.sync(0).await.unwrap());
            assert_eq!(db.get_last_processed_block().unwrap(), Some(4));
        }
    }

    #[tokio::test]
    async fn test_restarted_monitor_processes_each_remaining_bitcoin_block_once_in_order() {
        for batch_size in [1, 100] {
            let dir = tempfile::tempdir().unwrap();
            let db = db_at(&dir).await;
            set_last_processed_block(&db, 1);
            let chain = bitcoin_chain(4);

            for _ in 0..2 {
                let mut monitor = monitor_on_chain(&db, &chain, batch_size);
                assert!(monitor.sync(0).await.unwrap());
                assert_eq!(db.get_last_processed_block().unwrap(), Some(4));
            }

            assert_eq!(*chain.fetched_heights.lock().unwrap(), [2, 3, 4]);
        }
    }

    #[tokio::test]
    async fn test_fresh_monitor_waits_until_its_start_height_is_final() {
        let dir = tempfile::tempdir().unwrap();
        let db = db_at(&dir).await;

        let chain = bitcoin_chain(2);
        assert!(monitor_on_chain(&db, &chain, 1).sync(5).await.unwrap());
        assert!(chain.fetched_heights.lock().unwrap().is_empty());
        assert_eq!(db.get_last_processed_block().unwrap(), None);

        let chain = bitcoin_chain(6);
        assert!(monitor_on_chain(&db, &chain, 1).sync(5).await.unwrap());
        assert_eq!(*chain.fetched_heights.lock().unwrap(), [5, 6]);
        assert_eq!(db.get_last_processed_block().unwrap(), Some(6));
    }

    #[tokio::test]
    async fn test_monitor_with_a_processed_bitcoin_block_above_the_final_height_stops() {
        let dir = tempfile::tempdir().unwrap();
        let db = db_at(&dir).await;
        set_last_processed_block(&db, 10);
        let chain = bitcoin_chain(4);

        assert!(matches!(
            monitor_on_chain(&db, &chain, 1).sync(0).await,
            Err(MonitorError::BlockHeightAheadOfTip(4, 11))
        ));
        assert!(chain.fetched_heights.lock().unwrap().is_empty());
    }
}
