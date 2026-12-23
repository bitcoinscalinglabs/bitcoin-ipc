use crate::{
    bitcoin_utils, collateral,
    db::{self, DatabaseCore, StakingChange},
    eots, epochs, fund_utxos,
    ipc_lib::{
        self, IpcCheckpointSubnetMsg, IpcCreateSubnetMsg, IpcFundSubnetMsg, IpcJoinSubnetMsg,
        IpcJoinUeMsg, IpcKillSubnetMsg, IpcLibError, IpcStakeCollateralMsg,
        IpcUnstakeCollateralMsg, IpcValidate, SubnetId,
    },
    multisig, network,
};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine};
use bitcoin::hashes::Hash;
use bitcoincore_rpc::{Client, RpcApi};
use jsonrpc_v2::{Data, Error as JsonRpcError, ErrorLike, MapRouter, Params};
use log::{debug, error, info, trace, warn};
use num_traits::Zero;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use thiserror::Error;

#[cfg(feature = "emission_chain")]
use crate::db::DatabaseRewardExtensions;
use crate::provider::eots_keys::{EotsKeys, SharedSigner};
use crate::provider::validator_keys::ValidatorKeys;
#[cfg(feature = "emission_chain")]
use crate::rewards::RewardConfig;

pub type RpcServer = Arc<jsonrpc_v2::Server<MapRouter>>;

#[derive(Error, Debug)]
pub enum RpcError {
    #[error("Unauthorized: Invalid token")]
    Unauthorized,

    #[error("Invalid params: {0}")]
    InvalidParams(String),

    #[error("Database error occurred: {0}")]
    DbError(db::DbError),

    #[error("Internal server error: {0}")]
    InternalError(String),

    #[error(
        "the monitor has not processed Bitcoin height {requested} yet: last processed {processed}"
    )]
    MonitorBehind { requested: u64, processed: u64 },

    /// The signatures of an input have not reached the threshold of its configuration yet.
    #[error("{0}")]
    SignaturesMissing(String),

    /// The transaction needs the sender's confirmation.
    #[error(transparent)]
    NeedsConfirmation(bitcoin_utils::NeedsConfirmation),
}

impl From<db::DbError> for RpcError {
    fn from(e: db::DbError) -> Self {
        match e {
            db::DbError::NotProcessed {
                requested,
                processed,
            } => RpcError::MonitorBehind {
                requested,
                processed,
            },
            e => RpcError::DbError(e),
        }
    }
}

impl ErrorLike for RpcError {
    fn code(&self) -> i64 {
        match self {
            RpcError::Unauthorized => -32001,
            RpcError::InvalidParams(_) => -32602,
            RpcError::InternalError(_) | RpcError::DbError(_) => -32603,
            RpcError::MonitorBehind { .. } => -32004,
            RpcError::SignaturesMissing(_) => -32005,
            RpcError::NeedsConfirmation(_) => -32006,
        }
    }

    fn message(&self) -> String {
        self.to_string()
    }

    /// The fee, the fee rate and the conditions met of a transaction that needs the confirmation.
    fn data(&self) -> Option<Box<dyn erased_serde::Serialize + Send>> {
        match self {
            RpcError::NeedsConfirmation(e) => Some(Box::new(e.clone())),
            _ => None,
        }
    }
}

impl actix_web::error::ResponseError for RpcError {
    fn error_response(&self) -> actix_web::HttpResponse {
        let json_rpc_error = json!({
            "jsonrpc": "2.0",
            "error": {
                "code": &self.code(),
                "message": &self.message()
            },
            "id": null
        });

        actix_web::HttpResponse::Ok()
            .content_type("application/json")
            .body(json_rpc_error.to_string())
    }
}

// TODO use generics
#[derive(Clone)]
pub struct ServerData {
    pub db: Arc<db::HeedDb>,
    pub btc_rpc: Arc<Client>,
    /// The validator keys, one per subnet
    pub validator_keys: Arc<ValidatorKeys>,
    /// The EOTS keys, one per subnet, with the seeds of their nonces and the votes signed
    pub eots_keys: Arc<EotsKeys>,
}

/// The validator key of `subnet_id`.
fn validator_key(
    data: &ServerData,
    subnet_id: SubnetId,
) -> Result<(bitcoin::XOnlyPublicKey, bitcoin::secp256k1::SecretKey), RpcError> {
    data.validator_keys
        .of_subnet(subnet_id)
        .map_err(|e| RpcError::InvalidParams(e.to_string()))
}

fn node_tip(data: &ServerData) -> Result<u64, JsonRpcError> {
    data.btc_rpc
        .get_block_count()
        .map_err(|e| RpcError::InternalError(e.to_string()).into())
}

/// The node's tip, refused with `RpcError::MonitorBehind` while the monitor has not processed the
/// Bitcoin block at `tip − CONFIRMATIONS − 1`.
fn processed_tip(data: &ServerData) -> Result<u64, JsonRpcError> {
    let tip = node_tip(data)?;
    let requested = tip.saturating_sub(crate::confirmations() + 1);
    let processed = last_processed_height(&data.db)?;
    if processed < requested {
        warn!("Bitcoin tip {tip}: the monitor is at {processed}, below {requested}");
        return Err(RpcError::MonitorBehind {
            requested,
            processed,
        }
        .into());
    }
    Ok(tip)
}

/// The height of the next Bitcoin block, `tip + 1`.
fn next_block_height(data: &ServerData) -> Result<u64, JsonRpcError> {
    Ok(processed_tip(data)? + 1)
}

/// Runs `work` on a blocking thread, so that the RPC worker that awaits it answers other
/// requests meanwhile.
async fn run_blocking<R: Send + 'static>(
    data: &Arc<ServerData>,
    work: impl FnOnce(&ServerData) -> Result<R, JsonRpcError> + Send + 'static,
) -> Result<R, JsonRpcError> {
    let data = Arc::clone(data);
    tokio::task::spawn_blocking(move || work(&data))
        .await
        .map_err(|e| RpcError::InternalError(e.to_string()))?
}

/// The number of heights the EOTS nonce commitment of a `join-ue` covers by default.
pub const DEFAULT_EOTS_NONCE_COUNT: u32 = 100_000;

/// A request for a wallet-paid transaction or an exit transaction.
#[derive(Debug, Serialize, Deserialize)]
pub struct FeeRequest<T> {
    #[serde(flatten)]
    pub msg: T,
    /// The sender's fee rate in sat/vB
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_rate: Option<u64>,
    /// The sender's confirmation of a high fee
    #[serde(default)]
    pub confirm: bool,
}

impl<T> From<T> for FeeRequest<T> {
    fn from(msg: T) -> Self {
        Self {
            msg,
            fee_rate: None,
            confirm: false,
        }
    }
}

/// The fee rate of a wallet-paid transaction or an exit transaction, `requested` by its sender.
fn fee_rate(data: &ServerData, requested: Option<u64>) -> Result<bitcoin::FeeRate, JsonRpcError> {
    bitcoin_utils::get_fee_rate(&data.btc_rpc, requested)
        .map_err(|e| RpcError::InvalidParams(e.to_string()).into())
}

/// The error of a transaction that failed to be built or sent.
fn submit_error(e: IpcLibError) -> JsonRpcError {
    match e {
        IpcLibError::BitcoinUtilsError(bitcoin_utils::BitcoinUtilsError::NeedsConfirmation(e)) => {
            RpcError::NeedsConfirmation(e).into()
        }
        e => JsonRpcError::internal(e.to_string()),
    }
}

//
// Bitcoin RPC
//

#[derive(Serialize, Deserialize)]
pub struct GetBlockHashParams {
    height: u64,
}

pub async fn get_block_hash(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetBlockHashParams>,
) -> Result<String, JsonRpcError> {
    run_blocking(&data, move |data| {
        match data.btc_rpc.get_block_hash(params.height) {
            Ok(block_hash) => Ok(block_hash.to_string()),
            Err(e) => Err(JsonRpcError::internal(e)),
        }
    })
    .await
}

pub async fn get_block_count(data: Data<Arc<ServerData>>) -> Result<u64, JsonRpcError> {
    run_blocking(&data, node_tip).await
}

/// Height of the last processed Bitcoin block, 0 before the first one.
fn last_processed_height(db: &db::HeedDb) -> Result<u64, RpcError> {
    let height = db.get_last_processed_block().map_err(|e| {
        error!("Error getting last processed block from Db: {}", e);
        RpcError::DbError(e)
    })?;
    Ok(height.unwrap_or(0))
}

pub async fn get_confirmed_block_height(data: Data<Arc<ServerData>>) -> Result<u64, JsonRpcError> {
    Ok(last_processed_height(&data.db)?)
}

//
// IPC
//

#[derive(Serialize, Deserialize)]
pub struct CreateSubnetResponse {
    pub subnet_id: SubnetId,
}

pub async fn create_subnet(
    data: Data<Arc<ServerData>>,
    Params(FeeRequest {
        msg,
        fee_rate: requested,
        confirm,
    }): Params<FeeRequest<IpcCreateSubnetMsg>>,
) -> Result<CreateSubnetResponse, JsonRpcError> {
    info!("createsubnet: {:?}", msg);

    if let Err(err) = msg.validate() {
        error!("Invalid create message={msg:?}: {err}");
        return Err(RpcError::InvalidParams(err.to_string()).into());
    }
    let tip = run_blocking(&data, processed_tip).await?;

    let subnet_id = run_blocking(&data, move |data| {
        let fee_rate = fee_rate(data, requested)?;
        msg.submit_to_bitcoin(&data.btc_rpc, tip, fee_rate, confirm)
            .map_err(submit_error)
    })
    .await?;

    // Return the response
    Ok(CreateSubnetResponse { subnet_id })
}

/// Request struct for the join_subnet RPC endpoint.
/// Separate from `IpcJoinSubnetMsg` because collateral is provided in the JSON request
/// but skipped in postcard serialization (it's derived from the transaction output).
#[derive(Debug, Serialize, Deserialize)]
pub struct JoinSubnetRequest {
    pub subnet_id: SubnetId,
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    pub collateral: bitcoin::Amount,
    pub ip: std::net::SocketAddr,
    pub backup_address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    pub pubkey: bitcoin::XOnlyPublicKey,
    /// With it, a `join-ue` for this many epochs
    #[serde(default)]
    pub epochs: Option<u32>,
    /// The first subnet height the EOTS nonce commitment of a `join-ue` covers (default 1)
    #[serde(default)]
    pub eots_nonce_start: Option<u64>,
    /// The number of heights it covers (default `DEFAULT_EOTS_NONCE_COUNT`)
    #[serde(default)]
    pub eots_nonce_count: Option<u32>,
    /// The sender's fee rate in sat/vB
    #[serde(default)]
    pub fee_rate: Option<u64>,
    /// The sender's confirmation of a high fee or of a join near the cutoff
    #[serde(default)]
    pub confirm: bool,
}

impl From<JoinSubnetRequest> for IpcJoinSubnetMsg {
    fn from(req: JoinSubnetRequest) -> Self {
        Self {
            subnet_id: req.subnet_id,
            collateral: req.collateral,
            ip: req.ip,
            backup_address: req.backup_address,
            pubkey: req.pubkey,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct JoinSubnetResponse {
    join_txid: bitcoin::Txid,
}

/// The join-ue path runs on a blocking thread: it makes Bitcoin RPC calls and file writes, and the
/// RPC workers keep answering the other methods meanwhile.
pub async fn join_subnet(
    data: Data<Arc<ServerData>>,
    Params(req): Params<JoinSubnetRequest>,
) -> Result<JoinSubnetResponse, JsonRpcError> {
    let epochs = req.epochs;
    let (requested, confirm) = (req.fee_rate, req.confirm);
    let nonce_range = (
        req.eots_nonce_start.unwrap_or(1),
        req.eots_nonce_count.unwrap_or(DEFAULT_EOTS_NONCE_COUNT),
    );
    let msg: IpcJoinSubnetMsg = req.into();
    info!("joinsubnet: {:?} epochs={:?}", msg, epochs);

    if let Err(err) = msg.validate() {
        error!("Invalid join message={msg:?}: {err}");
        return Err(RpcError::InvalidParams(err.to_string()).into());
    }

    if let Some(epochs) = epochs {
        let server: Arc<ServerData> = Arc::clone(&data);
        let join_txid =
            spawn_join_subnet_ue(server, msg, epochs, nonce_range, requested, confirm).await?;
        return Ok(JoinSubnetResponse { join_txid });
    }
    let tip = run_blocking(&data, processed_tip).await?;
    let genesis_info = subnet_genesis_info(&data, msg.subnet_id)?;
    check_subnet(&data, &genesis_info, &msg)
        .and_then(|()| {
            let Some(state) = data
                .db
                .get_subnet_state(msg.subnet_id)
                .map_err(|e| e.to_string())?
            else {
                return Ok(());
            };
            let txn = data.db.read_txn().map_err(|e| e.to_string())?;
            epochs::next_multisig_members(&*data.db, &txn, &genesis_info, &state)
                .and_then(|members| Ok(msg.validate_for_members(&state, &members)?))
                .map_err(|e| e.to_string())
        })
        .map_err(|e| {
            error!("Error validating join msg for subnet info: {}", e);
            RpcError::InvalidParams(e)
        })?;

    // TODO this check should be done in the Db
    let multisig_address = genesis_info.multisig_address();

    let join_txid = run_blocking(&data, move |data| {
        let fee_rate = fee_rate(data, requested)?;
        msg.submit_to_bitcoin(&data.btc_rpc, &multisig_address, tip, fee_rate, confirm)
            .map_err(submit_error)
    })
    .await?;

    Ok(JoinSubnetResponse { join_txid })
}

/// Runs `join_subnet_ue` on a blocking thread, so that the RPC worker that awaits it answers
/// other requests meanwhile.
async fn spawn_join_subnet_ue(
    data: Arc<ServerData>,
    join: IpcJoinSubnetMsg,
    epochs: u32,
    nonce_range: (u64, u32),
    requested: Option<u64>,
    confirm: bool,
) -> Result<bitcoin::Txid, JsonRpcError> {
    run_blocking(&data, move |data| {
        join_subnet_ue(data, join, epochs, nonce_range, requested, confirm)
    })
    .await
}

/// The genesis information of `subnet_id`, refused for a subnet unknown to the monitor.
fn subnet_genesis_info(
    data: &ServerData,
    subnet_id: SubnetId,
) -> Result<db::SubnetGenesisInfo, JsonRpcError> {
    data.db
        .get_subnet_genesis_info(subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or_else(|| RpcError::InvalidParams(format!("Subnet {subnet_id} not found.")).into())
}

/// The join-ue path of `joinsubnet`; the caller has checked the
/// message. The checks below run in order against the subnet as the monitor has processed it and
/// the node's tip.
fn join_subnet_ue(
    data: &ServerData,
    join: IpcJoinSubnetMsg,
    epochs: u32,
    nonce_range: (u64, u32),
    requested: Option<u64>,
    confirm: bool,
) -> Result<bitcoin::Txid, JsonRpcError> {
    let next_height = next_block_height(data)?;
    let genesis_info = &subnet_genesis_info(data, join.subnet_id)?;
    let (validator_xpk, validator_sk) = data
        .validator_keys
        .of_subnet(join.subnet_id)
        .map_err(|e| refuse_join(e.to_string()))?;
    let eots_signer = data
        .eots_keys
        .signer_of(join.subnet_id)
        .map_err(|e| refuse_join(e.to_string()))?;
    check_validator_key(&join, validator_xpk)
        .map_err(refuse("set --from to the address of that key"))?;
    refuse_accepted_join(data, &join)?;
    check_subnet(data, genesis_info, &join).map_err(refuse_join)?;
    let context = join_context(data, join.subnet_id, next_height)?;
    let timeout = join_timeout(genesis_info, &context, epochs, next_height)?;
    check_total_power(data, genesis_info, &join, next_height)
        .map_err(refuse("join with a smaller --collateral"))?;
    let msg = signed_join(&eots_signer, join, timeout, nonce_range, &validator_sk)?;
    check_eots_key_unused(data, &msg).map_err(refuse_join)?;

    let (start, count) = nonce_range;
    info!(
        "joinsubnet (join-ue): timeout {timeout} for {epochs} epochs from epoch {} (next Bitcoin block {next_height}), EOTS key {} nonces {start}..{}",
        context.epoch,
        msg.pk_eots,
        u128::from(start) + u128::from(count)
    );
    let fee_rate = fee_rate(data, requested)?;
    send_join(data, &msg, &context, next_height, fee_rate, confirm)
}

/// Logs and returns the refusal of a join-ue: `m` says what is wrong and what the validator can do.
fn refuse_join(m: String) -> JsonRpcError {
    error!("joinsubnet (join-ue) refused: {m}");
    RpcError::InvalidParams(m).into()
}

/// The refusal of a join-ue for a failed check, with what the validator can do.
fn refuse(advice: &'static str) -> impl FnOnce(String) -> JsonRpcError {
    move |reason| refuse_join(format!("{reason}: {advice}"))
}

/// The join carries the validator key held for its subnet, the only key it signs with.
fn check_validator_key(
    join: &IpcJoinSubnetMsg,
    validator_xpk: bitcoin::XOnlyPublicKey,
) -> Result<(), String> {
    if join.pubkey == validator_xpk {
        return Ok(());
    }
    Err(format!(
        "join-ue signs with the validator key {validator_xpk} of subnet {}, not {}",
        join.subnet_id, join.pubkey
    ))
}

/// No accepted join of the subnet carries the validator key: the monitor rejects a second join of
/// a key to a subnet (rule 2.7).
fn refuse_accepted_join(data: &ServerData, join: &IpcJoinSubnetMsg) -> Result<(), JsonRpcError> {
    let txn = data.db.read_txn().map_err(RpcError::DbError)?;
    collateral::refuse_earlier_join(&*data.db, &txn, join.subnet_id, &join.pubkey, None).map_err(
        |e| {
            refuse_join(format!(
                "{e}: the validator is in the subnet and needs no second join"
            ))
        },
    )
}

/// `H_0` and the configurations of the subnet, as the monitor has processed them, and the epoch
/// at Bitcoin height `block_height`.
fn join_context(
    data: &ServerData,
    subnet_id: SubnetId,
    block_height: u64,
) -> Result<collateral::JoinContext, JsonRpcError> {
    let txn = data.db.read_txn().map_err(RpcError::DbError)?;
    collateral::join_context(&*data.db, &txn, subnet_id, block_height)
        .map_err(|e| RpcError::InternalError(format!("subnet {subnet_id}: {e}")).into())
}

/// The timeout `T` for `epochs` epochs from the epoch of `context`, `min_timeout ≤ epochs ≤
/// max_timeout`, which the monitor accepts at the next Bitcoin block height `next_height` (rule
/// 2.6). Before activation the next Bitcoin block height takes the place of `H_0`.
fn join_timeout(
    genesis_info: &db::SubnetGenesisInfo,
    context: &collateral::JoinContext,
    epochs: u32,
    next_height: u64,
) -> Result<u32, JsonRpcError> {
    if epochs < context.min_timeout || epochs > context.max_timeout {
        return Err(refuse_join(format!(
            "--epochs {epochs} is not between min_timeout {} and max_timeout {}",
            context.min_timeout, context.max_timeout
        )));
    }
    let origin = context.h_0.unwrap_or(next_height);
    let end = genesis_info
        .create_subnet_msg
        .cutoff_height(origin, context.epoch + u64::from(epochs) + 3);
    let timeout = u32::try_from(end)
        .ok()
        .filter(|t| *t < collateral::LOCKTIME_THRESHOLD)
        .ok_or_else(|| {
            refuse_join(format!(
                "the timeout {end} for {epochs} epochs is not a Bitcoin block height: choose fewer --epochs"
            ))
        })?;
    context
        .check_timeout(timeout, next_height)
        .map_err(|e| refuse_join(format!("{e}: change --epochs")))?;
    Ok(timeout)
}

/// The subnet takes a join of the key: it exists, before bootstrap the key is in the whitelist,
/// after activation it is active or to be killed, and the collateral is at least
/// `min_validator_stake` (rule 3).
fn check_subnet(
    data: &ServerData,
    genesis_info: &db::SubnetGenesisInfo,
    join: &IpcJoinSubnetMsg,
) -> Result<(), String> {
    let state = data
        .db
        .get_subnet_state(join.subnet_id)
        .map_err(|e| e.to_string())?;
    join.validate_for_subnet(genesis_info, &state)
        .map_err(|e| e.to_string())
}

/// With the collateral of `join`, the total power stays `≤ MAX_TOTAL_POWER` at the next Bitcoin
/// block height `next_height`: the monitor rejects a join above it (rule 3).
fn check_total_power(
    data: &ServerData,
    genesis_info: &db::SubnetGenesisInfo,
    join: &IpcJoinSubnetMsg,
    next_height: u64,
) -> Result<(), String> {
    let txn = data.db.read_txn().map_err(|e| e.to_string())?;
    let state = data
        .db
        .get_subnet_state_txn(&txn, join.subnet_id)
        .map_err(|e| e.to_string())?;
    collateral::refuse_excess_power(
        &*data.db,
        &txn,
        genesis_info,
        state.as_ref(),
        next_height,
        None,
        join.collateral,
    )
    .map_err(|e| e.to_string())
}

/// The join-ue message of `join`, signed with the validator key and the subnet's EOTS key, with
/// the EOTS nonce commitment of `nonce_range`.
fn signed_join(
    eots_signer: &SharedSigner,
    join: IpcJoinSubnetMsg,
    timeout: u32,
    (start, count): (u64, u32),
    validator_sk: &bitcoin::secp256k1::SecretKey,
) -> Result<IpcJoinUeMsg, JsonRpcError> {
    let (eots_sk, eots_seed) = {
        let signer = eots_signer.lock().expect("EOTS signer lock");
        (signer.secret_key(), signer.seed())
    };
    let (commitment, roots) = eots::commit_nonces(&eots_seed, &join.subnet_id, start, count)
        .map_err(|e| refuse_join(format!("{e}: change eots_nonce_count")))?;
    eots_signer
        .lock()
        .expect("EOTS signer lock")
        .keep_subtree_roots(join.subnet_id, &commitment, roots)
        .map_err(|e| RpcError::InternalError(format!("EOTS subtree roots: {e}")))?;
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let msg = IpcJoinUeMsg::new_signed(&secp, join, timeout, validator_sk, &eots_sk, commitment);
    msg.validate()
        .map_err(|e| refuse_join(format!("the join-ue message is invalid: {e}")))?;
    Ok(msg)
}

/// No accepted join of any subnet carries the EOTS key: the monitor rejects a join with an EOTS
/// key accepted before (rule 2.7).
fn check_eots_key_unused(data: &ServerData, msg: &IpcJoinUeMsg) -> Result<(), String> {
    let txn = data.db.read_txn().map_err(|e| e.to_string())?;
    collateral::refuse_earlier_eots_key(
        &*data.db,
        &txn,
        msg.join.subnet_id,
        &msg.join.pubkey,
        &msg.pk_eots,
        None,
    )
    .map_err(|e| e.to_string())
}

/// Sends the commit and reveal transactions, built with the wallet, checked against the monitor's
/// rules at the next Bitcoin block height and by the node's mempool.
fn send_join(
    data: &ServerData,
    msg: &IpcJoinUeMsg,
    context: &collateral::JoinContext,
    next_height: u64,
    fee_rate: bitcoin::FeeRate,
    confirm: bool,
) -> Result<bitcoin::Txid, JsonRpcError> {
    let subnet_id = msg.join.subnet_id;
    let (commit, reveal) = msg
        .build_transactions(&data.btc_rpc, context, next_height, fee_rate, confirm)
        .map_err(submit_error)?;
    let txid = reveal.compute_txid();
    bitcoin_utils::submit_to_mempool(&data.btc_rpc, vec![commit, reveal])
        .map_err(|e| JsonRpcError::internal(e.to_string()))?;
    info!("Submitted join-ue msg for subnet_id={subnet_id} join_txid={txid}");
    Ok(txid)
}

/// Leaves out the withdrawals whose address is not a Bitcoin address of the network.
fn drop_invalid_withdrawals(params: &mut serde_json::Value) {
    let Some(withdrawals) = params
        .get_mut("withdrawals")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    withdrawals.retain(|withdrawal| {
        let valid = withdrawal
            .get("address")
            .and_then(serde_json::Value::as_str)
            .and_then(|address| {
                address
                    .parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
                    .ok()
            })
            .is_some_and(|address| address.is_valid_for_network(network()));
        if !valid {
            warn!("Withdrawal {withdrawal} left out: not a Bitcoin address of the network");
        }
        valid
    });
}

/// The parent finality `P_h` of a checkpoint and `P_{h'}` of the previous checkpoint, none for the
/// first checkpoint.
#[derive(Deserialize, Debug, Clone, Copy)]
struct ParentFinalities {
    parent_finality_height: u64,
    previous_parent_finality_height: Option<u64>,
}

impl ParentFinalities {
    fn of_request(params: &serde_json::Value) -> Result<Self, RpcError> {
        let finalities =
            Self::deserialize(params).map_err(|e| RpcError::InvalidParams(e.to_string()))?;
        if finalities.previous_parent_finality_height > Some(finalities.parent_finality_height) {
            return Err(RpcError::InvalidParams(format!(
                "{finalities:?}: the previous parent finality is above the parent finality"
            )));
        }
        Ok(finalities)
    }

    /// Refused with `RpcError::MonitorBehind` while the monitor has not processed `P_h`.
    fn check_processed(&self, db: &db::HeedDb) -> Result<(), RpcError> {
        let processed = last_processed_height(db)?;
        if processed < self.parent_finality_height {
            return Err(RpcError::MonitorBehind {
                requested: self.parent_finality_height,
                processed,
            });
        }
        Ok(())
    }
}

struct CheckpointPlan {
    /// The configuration of the previous checkpoint, which locks the fund inputs
    signer: ipc_lib::CheckpointSigner,
    change_address: bitcoin::Address,
    unspent: Vec<bitcoincore_rpc::json::ListUnspentResultEntry>,
    /// The configuration updates that no checkpoint has applied
    stake_changes: Vec<db::StakeChangeRequest>,
    epoch: u64,
    rotation: bool,
    /// Spends every fund UTXO
    sweep: bool,
}

impl CheckpointPlan {
    /// The plan of the checkpoint with `finalities`, without the unspent outputs and the
    /// configuration updates. Its epoch is
    /// the epoch at `P_h + 1`, that of the previous checkpoint the epoch at `P_{h'} + 1`.
    fn of_finalities(
        db: &db::HeedDb,
        genesis_info: &db::SubnetGenesisInfo,
        subnet: &db::SubnetState,
        finalities: ParentFinalities,
    ) -> Result<Self, JsonRpcError> {
        let epoch_of = |p: u64| genesis_info.create_subnet_msg.epoch_at(subnet.h_0, p + 1);
        let epoch = epoch_of(finalities.parent_finality_height);
        let previous_epoch = finalities
            .previous_parent_finality_height
            .map_or(0, epoch_of);
        let txn = db.read_txn().map_err(RpcError::DbError)?;
        let signer = epoch_signer(db, &txn, genesis_info, previous_epoch)?;
        let change_address = epoch_signer(db, &txn, genesis_info, epoch)?.address;
        let rotation = epoch > previous_epoch;
        // The rotation checkpoint of epoch 1 spends the fund UTXOs of `C_wlist` also when
        // `MS(C_1)` equals `MS(C_wlist)`
        let sweep = change_address != signer.address || (rotation && previous_epoch == 0);
        Ok(Self {
            signer,
            change_address,
            unspent: Vec::new(),
            stake_changes: Vec::new(),
            epoch,
            rotation,
            sweep,
        })
    }
}

/// The configuration of epoch `epoch`, `C_wlist` for epoch 0.
fn epoch_signer(
    db: &db::HeedDb,
    txn: &heed::RoTxn,
    genesis_info: &db::SubnetGenesisInfo,
    epoch: u64,
) -> Result<ipc_lib::CheckpointSigner, JsonRpcError> {
    let subnet_id = genesis_info.subnet_id;
    match epochs::epoch_committee_number(db, txn, subnet_id, epoch).map_err(RpcError::DbError)? {
        Some(epochs::WHITELIST_COMMITTEE_NUMBER) => ipc_lib::CheckpointSigner::of_configuration(
            &subnet_id,
            &genesis_info.whitelist_configuration(),
        )
        .map_err(|e| RpcError::InternalError(e.to_string()).into()),
        Some(number) => db
            .get_committee_txn(txn, subnet_id, number)
            .map_err(RpcError::DbError)?
            .map(|c| ipc_lib::CheckpointSigner::of_committee(&c))
            .ok_or_else(|| {
                RpcError::InternalError(format!(
                    "configuration {number} of subnet {subnet_id} not found"
                ))
                .into()
            }),
        None => Err(RpcError::InternalError(format!(
            "no configuration of epoch {epoch} of subnet {subnet_id}"
        ))
        .into()),
    }
}

fn check_checkpoint_signer(
    signer: &ipc_lib::CheckpointSigner,
    validator: &bitcoin::XOnlyPublicKey,
) -> Result<(), JsonRpcError> {
    let signs = signer.keys.iter().any(|(key, _)| key == validator);
    if !signs {
        error!("Configured validator isn't a validator in the specified subnet.");
        return Err(RpcError::InvalidParams(
            "Configured validator isn't a validator in the specified subnet.".to_string(),
        )
        .into());
    }
    Ok(())
}

/// A checkpoint that the subnet created and that the monitor has not recorded at `P_h`: its
/// checkpoint transaction posted to the subnet, with the Bitcoin signatures of each signer, one
/// per input.
#[derive(Deserialize, Debug)]
struct EarlierCheckpoint {
    checkpoint_height: u64,
    unsigned_psbt_base64: String,
    signatures: Vec<Vec<String>>,
}

impl EarlierCheckpoint {
    /// The `earlier_checkpoints` of a `gencheckpointpsbt` request, in subnet height order.
    fn of_request(params: &mut serde_json::Value) -> Result<Vec<Self>, JsonRpcError> {
        let value = params
            .as_object_mut()
            .and_then(|params| params.remove("earlier_checkpoints"))
            .ok_or_else(|| RpcError::InvalidParams("earlier_checkpoints missing".to_string()))?;
        let earlier: Vec<Self> = serde_json::from_value(value)
            .map_err(|e| RpcError::InvalidParams(format!("earlier_checkpoints: {e}")))?;
        if earlier
            .windows(2)
            .any(|pair| pair[0].checkpoint_height >= pair[1].checkpoint_height)
        {
            return Err(RpcError::InvalidParams(
                "earlier_checkpoints not in subnet height order".to_string(),
            )
            .into());
        }
        Ok(earlier)
    }

    /// The checkpoint transaction with its witnesses, if every input spends one of `funds` and
    /// its Bitcoin signatures reach the threshold of the configuration that locks it.
    fn signed_tx(
        &self,
        secp: &bitcoin::secp256k1::Secp256k1<bitcoin::secp256k1::All>,
        funds: &BTreeMap<bitcoin::OutPoint, bitcoin::TxOut>,
    ) -> Result<bitcoin::Transaction, String> {
        let psbt = BASE64_STANDARD
            .decode(self.unsigned_psbt_base64.as_bytes())
            .map_err(|e| e.to_string())
            .and_then(|bytes| bitcoin::Psbt::deserialize(&bytes).map_err(|e| e.to_string()))?;
        let spends_funds = psbt
            .unsigned_tx
            .input
            .iter()
            .zip(&psbt.inputs)
            .all(|(input, spent)| {
                funds
                    .get(&input.previous_output)
                    .is_some_and(|output| spent.witness_utxo.as_ref() == Some(output))
            });
        if psbt.inputs.is_empty() || !spends_funds || !multisig::leaves_are_committed(secp, &psbt) {
            return Err("an input spends no fund UTXO".to_string());
        }
        // A malformed signature counts as missing for its input
        let signatures: Vec<Vec<_>> = self
            .signatures
            .iter()
            .map(|sigs| sigs.iter().map(|sig| sig.parse().ok()).collect())
            .collect();
        let signers =
            multisig::signers_of_spend_psbt(secp, &psbt, &signatures).map_err(|e| e.to_string())?;
        multisig::finalize_spend_psbt_from_sigs(secp, &psbt, &signers).map_err(|e| e.to_string())
    }
}

/// The state of the subnet at Bitcoin height `height`.
fn subnet_state_at(
    db: &db::HeedDb,
    subnet_id: SubnetId,
    height: u64,
) -> Result<db::SubnetState, JsonRpcError> {
    let txn = db.read_txn().map_err(RpcError::DbError)?;
    let state = db.state_at(&txn, Some(height)).map_err(RpcError::from)?;
    let subnet = state
        .subnet_state(subnet_id)
        .map_err(RpcError::DbError)?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {subnet_id} not found."
        )))?;
    Ok(subnet)
}

/// The plan of the checkpoint of `msg`, from the monitor's state at `P_h`, where `subnet` is
/// the subnet's state, and from `earlier`: each earlier checkpoint spends its inputs, adds its
/// change output and applies the configuration updates up to its
/// `next_committee_configuration_number`.
fn plan_checkpoint(
    data: &ServerData,
    genesis_info: &db::SubnetGenesisInfo,
    subnet: &db::SubnetState,
    finalities: ParentFinalities,
    msg: &mut IpcCheckpointSubnetMsg,
    earlier: &[EarlierCheckpoint],
) -> Result<CheckpointPlan, JsonRpcError> {
    let mut plan = CheckpointPlan::of_finalities(&data.db, genesis_info, subnet, finalities)?;
    msg.is_rotation_checkpoint = plan.rotation;

    let subnet_id = msg.subnet_id;
    let txn = data.db.read_txn().map_err(RpcError::DbError)?;
    let state = data
        .db
        .state_at(&txn, Some(finalities.parent_finality_height))
        .map_err(RpcError::from)?;
    let recorded = match subnet.last_checkpoint_number {
        Some(number) => state
            .checkpoint(subnet_id, number)
            .map_err(RpcError::DbError)?,
        None => None,
    };
    let recorded_height = recorded.as_ref().map_or(0, |c| c.checkpoint_height);
    // One entry for every checkpoint height above the last recorded one and below `h`
    let period = genesis_info.create_subnet_msg.bottomup_check_period;
    let first = (recorded_height / period + 1) * period;
    if earlier.iter().any(|entry| {
        let height = entry.checkpoint_height;
        height < first || height >= msg.checkpoint_height || height % period != 0
    }) {
        return Err(RpcError::InvalidParams(format!(
            "earlier_checkpoints: not a checkpoint height above the last recorded checkpoint height {recorded_height} and below {}",
            msg.checkpoint_height
        ))
        .into());
    }
    let mut sent = earlier.iter().map(|entry| entry.checkpoint_height);
    for height in (first..msg.checkpoint_height).step_by(period as usize) {
        if sent.next() != Some(height) {
            return Err(RpcError::SignaturesMissing(format!(
                "earlier checkpoint of subnet height {height}: missing"
            ))
            .into());
        }
    }

    // The fund UTXOs at `P_h`, each with the multisig of its configuration
    let mut multisigs = BTreeMap::new();
    let mut funds = BTreeMap::new();
    for utxo in fund_utxos::at(&state, subnet_id).map_err(RpcError::DbError)? {
        let number = utxo.committee_number;
        let script_pubkey = match multisigs.get(&number) {
            Some(script_pubkey) => bitcoin::ScriptBuf::clone(script_pubkey),
            None => {
                let multisig = ipc_lib::configuration_multisig(&*data.db, &txn, subnet_id, number)
                    .map_err(|e| RpcError::InternalError(e.to_string()))?
                    .ok_or_else(|| {
                        RpcError::InternalError(format!(
                            "configuration {number} of subnet {subnet_id} not found"
                        ))
                    })?
                    .script_pubkey();
                multisigs.insert(number, multisig.clone());
                multisig
            }
        };
        let output = bitcoin::TxOut {
            value: utxo.value,
            script_pubkey,
        };
        funds.insert(utxo.outpoint, output);
    }

    let secp = bitcoin::secp256k1::Secp256k1::new();
    let mut previous = recorded.map(|c| c.txid);
    let mut applied = 0;
    for entry in earlier {
        let refused = |reason: String| {
            RpcError::SignaturesMissing(format!(
                "earlier checkpoint of subnet height {}: {reason}",
                entry.checkpoint_height
            ))
        };
        let tx = entry.signed_tx(&secp, &funds).map_err(refused)?;
        let checkpoint = IpcCheckpointSubnetMsg::from_checkpoint_tx(&*data.db, &txn, &tx)
            .map_err(|e| refused(e.to_string()))?;
        if checkpoint.subnet_id != subnet_id
            || checkpoint.checkpoint_height != entry.checkpoint_height
        {
            return Err(refused("not the checkpoint of that subnet height".to_string()).into());
        }
        for input in &tx.input {
            funds.remove(&input.previous_output);
        }
        let txid = tx.compute_txid();
        if let Some((vout, _)) = checkpoint.change_output {
            funds.insert(
                bitcoin::OutPoint::new(txid, vout),
                tx.output[vout as usize].clone(),
            );
        }
        previous = Some(txid);
        applied = applied.max(checkpoint.next_committee_configuration_number);
    }

    // The change of the previous checkpoint first, the others in ascending order of outpoint
    let multisig = plan.signer.address.script_pubkey();
    let mut unspent: Vec<_> = funds
        .into_iter()
        .filter(|(_, output)| output.script_pubkey == multisig)
        .collect();
    unspent.sort_by_key(|(outpoint, _)| Some(outpoint.txid) != previous);
    plan.unspent = unspent
        .into_iter()
        .map(
            |(outpoint, output)| bitcoincore_rpc::json::ListUnspentResultEntry {
                txid: outpoint.txid,
                vout: outpoint.vout,
                address: None,
                label: None,
                redeem_script: None,
                witness_script: None,
                script_pub_key: output.script_pubkey,
                amount: output.value,
                confirmations: 0,
                spendable: true,
                solvable: true,
                descriptor: None,
                safe: true,
            },
        )
        .collect();
    plan.stake_changes = state
        .unapplied_stake_changes(subnet_id)
        .map_err(RpcError::DbError)?;
    plan.stake_changes
        .retain(|change| change.configuration_number > applied);
    Ok(plan)
}

/// The members of `committee` that joined with `join-ue`.
fn ue_members(
    db: &db::HeedDb,
    txn: &heed::RoTxn,
    subnet_id: SubnetId,
    committee: &db::SubnetCommittee,
) -> Result<std::collections::HashSet<bitcoin::XOnlyPublicKey>, RpcError> {
    let mut members = std::collections::HashSet::new();
    for v in &committee.validators {
        if epochs::is_ue_validator(db, txn, subnet_id, v.join_txid, &v.pubkey)? {
            members.insert(v.pubkey);
        }
    }
    Ok(members)
}

/// The collateral of every member but the UE ones.
fn kill_unstakes(
    committee: &db::SubnetCommittee,
    ue_members: &std::collections::HashSet<bitcoin::XOnlyPublicKey>,
) -> Vec<ipc_lib::IpcUnstake> {
    committee
        .validators
        .iter()
        .filter(|v| !ue_members.contains(&v.pubkey))
        .map(|v| ipc_lib::IpcUnstake {
            amount: v.collateral,
            address: v.backup_address.clone(),
            pubkey: v.pubkey,
        })
        .collect()
}

/// One unstake output per Withdraw stake change of a non-UE member of `committee`.
fn rotation_unstakes(
    stake_changes: &[db::StakeChangeRequest],
    committee: &db::SubnetCommittee,
    ue_members: &std::collections::HashSet<bitcoin::XOnlyPublicKey>,
) -> Vec<ipc_lib::IpcUnstake> {
    stake_changes
        .iter()
        .filter_map(|sc| {
            let StakingChange::Withdraw { amount } = sc.change else {
                return None;
            };
            let Some(v) = committee
                .validators
                .iter()
                .find(|v| v.pubkey == sc.validator_xpk)
            else {
                error!(
                    "Validator {} not found in committee for a stake change, skipping",
                    sc.validator_xpk
                );
                return None;
            };
            if ue_members.contains(&v.pubkey) {
                info!(
                    "Validator {} is a UE validator, no unstake output for its stake change",
                    sc.validator_xpk
                );
                return None;
            }
            Some(ipc_lib::IpcUnstake {
                amount,
                address: v.backup_address.clone(),
                pubkey: sc.validator_xpk,
            })
        })
        .collect()
}

#[derive(Serialize, Deserialize)]
pub struct GetGenesisInfoParams {
    pub subnet_id: SubnetId,
}

pub async fn get_genesis_info(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetGenesisInfoParams>,
) -> Result<db::SubnetGenesisInfo, JsonRpcError> {
    info!("getgenesisinfo: {}", params.subnet_id);

    let genesis_info = data
        .db
        .get_subnet_genesis_info(params.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            params.subnet_id
        )))?;

    Ok(genesis_info)
}

#[derive(Serialize, Deserialize)]
pub struct GetSubnetParams {
    pub subnet_id: SubnetId,
}

pub async fn get_subnet(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetSubnetParams>,
) -> Result<db::SubnetState, JsonRpcError> {
    info!("getsubnet: {}", params.subnet_id);

    // Check subnet exists
    let subnet = data
        .db
        .get_subnet_state(params.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or_else(|| {
            error!("Subnet {} not found.", params.subnet_id);
            RpcError::InvalidParams(format!("Subnet {} not found.", params.subnet_id))
        })?;

    Ok(subnet)
}

#[derive(Serialize, Deserialize)]
pub struct GetSubnetBalanceParams {
    pub subnet_id: SubnetId,
    /// Bitcoin height of the answer, the last processed one by default
    #[serde(default)]
    pub height: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct GetSubnetBalanceResponse {
    /// Bitcoin height of the answer
    pub height: u64,
    pub balance_sats: u64,
    pub utxo_count: usize,
}

/// Returns the fund UTXOs of the subnet at a Bitcoin height: their sum over every configuration
/// that holds funds, and their number.
pub async fn get_subnet_balance(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetSubnetBalanceParams>,
) -> Result<GetSubnetBalanceResponse, JsonRpcError> {
    run_blocking(&data, move |data| get_subnet_balance_blocking(data, params)).await
}

fn get_subnet_balance_blocking(
    data: &ServerData,
    params: GetSubnetBalanceParams,
) -> Result<GetSubnetBalanceResponse, JsonRpcError> {
    info!(
        "getsubnetbalance: {} at {:?}",
        params.subnet_id, params.height
    );
    let txn = data.db.read_txn().map_err(RpcError::DbError)?;
    let state = data
        .db
        .state_at(&txn, params.height)
        .map_err(RpcError::from)?;
    if state
        .subnet_state(params.subnet_id)
        .map_err(RpcError::DbError)?
        .is_none()
    {
        return Err(RpcError::InvalidParams(format!(
            "Subnet {} not found at Bitcoin height {}.",
            params.subnet_id,
            state.height()
        ))
        .into());
    }
    let utxos = fund_utxos::at(&state, params.subnet_id).map_err(RpcError::DbError)?;
    Ok(GetSubnetBalanceResponse {
        height: state.height(),
        balance_sats: utxos.iter().map(|u| u.value.to_sat()).sum(),
        utxo_count: utxos.len(),
    })
}

#[derive(Serialize, Deserialize)]
pub struct FundSubnetResponse {
    fund_txid: bitcoin::Txid,
}

pub async fn fund_subnet(
    data: Data<Arc<ServerData>>,
    Params(FeeRequest {
        msg,
        fee_rate: requested,
        confirm,
    }): Params<FeeRequest<IpcFundSubnetMsg>>,
) -> Result<FundSubnetResponse, JsonRpcError> {
    info!("fundsubnet: {}", msg.subnet_id);

    if let Err(err) = msg.validate() {
        error!("Invalid fund message={msg:?}: {err}");
        return Err(RpcError::InvalidParams(err.to_string()).into());
    }
    let tip = run_blocking(&data, processed_tip).await?;

    let subnet_state = data
        .db
        .get_subnet_state(msg.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            msg.subnet_id
        )))?;

    let genesis_info = data
        .db
        .get_subnet_genesis_info(msg.subnet_id)
        .map_err(RpcError::DbError)?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            msg.subnet_id
        )))?;
    msg.validate_for_subnet(&genesis_info, &subnet_state)
        .map_err(|e| RpcError::InvalidParams(e.to_string()))?;

    let multisig_address = if subnet_state.is_activated() {
        subnet_state.latest_committee().address_checked()
    } else {
        genesis_info.multisig_address()
    };

    let fund_txid = run_blocking(&data, move |data| {
        let fee_rate = fee_rate(data, requested)?;
        msg.submit_to_bitcoin(&data.btc_rpc, &multisig_address, tip, fee_rate, confirm)
            .map_err(submit_error)
    })
    .await?;

    Ok(FundSubnetResponse { fund_txid })
}

#[derive(Serialize, Deserialize)]
pub struct GetRootnetMessagesParams {
    pub subnet_id: SubnetId,
    pub block_height: u64,
}

pub async fn get_rootnet_messages(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetRootnetMessagesParams>,
) -> Result<Vec<db::RootnetMessage>, JsonRpcError> {
    info!(
        "getrootnetmessages: {} at {}",
        params.subnet_id, params.block_height
    );

    // Check subnet exists
    data.db
        .get_subnet_state(params.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            params.subnet_id
        )))?;

    data.db
        .get_rootnet_msgs_by_height(params.subnet_id, params.block_height)
        .map_err(|e| {
            error!("Error getting rootnet messages from Db: {}", e);
            RpcError::DbError(e).into()
        })
}

#[derive(Serialize, Deserialize)]
pub struct GetTokenBalanceParams {
    pub home_subnet_id: SubnetId,
    pub home_token_address: alloy_primitives::Address,
    pub subnet_id: SubnetId,
}

#[derive(Serialize, Deserialize)]
pub struct GetTokenBalanceResponse {
    /// Balance as a decimal string (U256 may exceed u64).
    pub balance: String,
}

pub async fn get_token_balance(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetTokenBalanceParams>,
) -> Result<GetTokenBalanceResponse, JsonRpcError> {
    info!(
        "gettokenbalance: home_subnet={} token={} subnet={}",
        params.home_subnet_id, params.home_token_address, params.subnet_id
    );

    let balance = data
        .db
        .get_token_balance(
            params.home_subnet_id,
            params.home_token_address,
            params.subnet_id,
        )
        .map_err(|e| {
            error!("Error getting token balance from Db: {}", e);
            RpcError::DbError(e)
        })?;

    Ok(GetTokenBalanceResponse {
        balance: balance.to_string(),
    })
}

#[derive(Serialize, Deserialize)]
pub struct GetSubnetCheckpointParams {
    subnet_id: SubnetId,
    number: Option<u64>,
    /// With it, the latest checkpoint in a Bitcoin block at or below this height
    #[serde(default)]
    max_block_height: Option<u64>,
}

pub async fn get_subnet_checkpoint(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetSubnetCheckpointParams>,
) -> Result<Option<db::SubnetCheckpoint>, JsonRpcError> {
    info!(
        "getsubnetcheckpoint: {} number={:?} max_block_height={:?}",
        params.subnet_id, params.number, params.max_block_height
    );
    Ok(latest_checkpoint_at(
        &data.db,
        params.subnet_id,
        params.number,
        params.max_block_height,
    )?)
}

/// The checkpoint `number` of the subnet, the last one without it; with `max_block_height`,
/// the latest checkpoint in a Bitcoin block at or below that height. A height the monitor has
/// not processed is refused with `RpcError::MonitorBehind`.
pub fn latest_checkpoint_at(
    db: &db::HeedDb,
    subnet_id: SubnetId,
    number: Option<u64>,
    max_block_height: Option<u64>,
) -> Result<Option<db::SubnetCheckpoint>, RpcError> {
    if let Some(max_block_height) = max_block_height {
        let processed = last_processed_height(db)?;
        if processed < max_block_height {
            warn!(
                "getsubnetcheckpoint: {} asks for Bitcoin height {max_block_height}, monitor at {processed}",
                subnet_id
            );
            return Err(RpcError::MonitorBehind {
                requested: max_block_height,
                processed,
            });
        }
    }

    // Check if subnet exists
    let subnet = db
        .get_subnet_state(subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or_else(|| {
            error!("Subnet {} not found.", subnet_id);
            RpcError::InvalidParams(format!("Subnet {} not found.", subnet_id))
        })?;

    let last_checkpoint_number = match subnet.last_checkpoint_number {
        Some(number) => number,
        None => {
            return Ok(None);
        }
    };

    // Default to the last checkpoint
    let number = number.unwrap_or(last_checkpoint_number);
    let get = |number: u64| {
        db.get_checkpoint(subnet_id, number).map_err(|e| {
            error!("Error getting checkpoint from Db: {}", e);
            RpcError::DbError(e)
        })
    };
    let Some(max_block_height) = max_block_height else {
        return get(number);
    };
    // Walk back to the first checkpoint in range
    let mut number = number;
    loop {
        match get(number)? {
            Some(checkpoint) if checkpoint.block_height <= max_block_height => {
                return Ok(Some(checkpoint))
            }
            _ if number == 0 => return Ok(None),
            _ => number -= 1,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct GetCheckpointsMissingBatchTransferParams {
    subnet_id: SubnetId,
}

pub async fn get_checkpoints_missing_batch_transfer(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetCheckpointsMissingBatchTransferParams>,
) -> Result<Vec<u64>, JsonRpcError> {
    info!("getcheckpointsmissingbatchtransfer: {}", params.subnet_id);
    Ok(checkpoints_missing_batch_transfer(
        &data.db,
        params.subnet_id,
    )?)
}

/// The subnet heights, in ascending order, of the recorded checkpoints of the subnet whose
/// batch-transfer transaction is not recorded: the saved checkpoint transactions.
pub fn checkpoints_missing_batch_transfer(
    db: &db::HeedDb,
    subnet_id: SubnetId,
) -> Result<Vec<u64>, RpcError> {
    let txn = db.read_txn()?;
    let mut heights = vec![];
    for tx in db.get_transactions_txn(&txn)? {
        let checkpoint = IpcCheckpointSubnetMsg::from_checkpoint_tx(db, &txn, &tx)
            .map_err(|e| RpcError::InternalError(e.to_string()))?;
        if checkpoint.subnet_id == subnet_id {
            heights.push(checkpoint.checkpoint_height);
        }
    }
    heights.sort();
    Ok(heights)
}

#[derive(Serialize, Deserialize)]
pub struct GenCheckpointPsbtResponse {
    // Checkpoint
    unsigned_psbt: bitcoin::Psbt,
    unsigned_psbt_base64: String,
    unsigned_psbt_hash: bitcoin::hashes::sha256::Hash,
    psbt_inputs_signatures: Vec<bitcoin::secp256k1::schnorr::Signature>,
    // Batch transfer reveal
    batch_transfer_tx_hex: Option<String>,
}

/// The checkpoint's fee rate `r_h`, `fee_rate` of the request in sat/vB.
fn checkpoint_fee_rate(params: &serde_json::Value) -> Result<bitcoin::FeeRate, JsonRpcError> {
    params
        .get("fee_rate")
        .and_then(serde_json::Value::as_u64)
        .filter(|rate| *rate > 0)
        .and_then(bitcoin::FeeRate::from_sat_per_vb)
        .ok_or_else(|| RpcError::InvalidParams("fee_rate missing, 0 or too large".into()).into())
}

/// `getfeeestimate`: the fee estimate that the validator sends with its checkpoint signature, in
/// sat/vB.
pub async fn get_fee_estimate(data: Data<Arc<ServerData>>) -> Result<u64, JsonRpcError> {
    run_blocking(&data, |data| {
        bitcoin_utils::checkpoint_fee_estimate(&data.btc_rpc)
            .map(|rate| rate.to_sat_per_vb_ceil())
            .map_err(|e| RpcError::InternalError(e.to_string()).into())
    })
    .await
}

pub async fn gen_checkpoint_psbt(
    data: Data<Arc<ServerData>>,
    Params(params): Params<serde_json::Value>,
) -> Result<GenCheckpointPsbtResponse, JsonRpcError> {
    run_blocking(&data, move |data| {
        gen_checkpoint_psbt_blocking(data, params)
    })
    .await
}

fn gen_checkpoint_psbt_blocking(
    data: &ServerData,
    mut params: serde_json::Value,
) -> Result<GenCheckpointPsbtResponse, JsonRpcError> {
    // The slash pre-signatures that the checkpoint carries, as posted on the subnet
    let carried = params
        .get("slash_pre_signature_count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let posted: Vec<crate::slash::PostedSlashSignatures> = match params
        .as_object_mut()
        .and_then(|params| params.remove("slash_pre_signatures"))
    {
        Some(value) => serde_json::from_value(value)
            .map_err(|e| RpcError::InvalidParams(format!("slash_pre_signatures: {e}")))?,
        None if carried > 0 => {
            return Err(RpcError::InvalidParams(format!(
                "slash_pre_signatures missing, the checkpoint carries {carried}"
            ))
            .into())
        }
        None => vec![],
    };
    let finalities = ParentFinalities::of_request(&params)?;
    let fee_rate = checkpoint_fee_rate(&params)?;
    let earlier = EarlierCheckpoint::of_request(&mut params)?;
    drop_invalid_withdrawals(&mut params);
    let mut msg: IpcCheckpointSubnetMsg =
        serde_json::from_value(params).map_err(|e| RpcError::InvalidParams(e.to_string()))?;
    info!(
        "gen_checkpoint_psbt: {:?} slash pre-signatures of {:?} {:?}",
        msg, posted, finalities
    );
    finalities.check_processed(&data.db)?;

    let (validator_xonly_pubkey, validator_sk) = validator_key(data, msg.subnet_id)?;

    if let Err(err) = msg.validate() {
        error!("Invalid checkpoint message={msg:?}: {err}");
        return Err(RpcError::InvalidParams(err.to_string()).into());
    }

    if msg.change_address.is_some() {
        return Err(
            RpcError::InvalidParams("Specifying change address not supported".to_string()).into(),
        );
    }
    msg.slash_signatures = {
        let txn = data.db.read_txn().map_err(RpcError::DbError)?;
        carried_slash_entries(
            &*data.db,
            &txn,
            msg.subnet_id,
            &posted,
            finalities.parent_finality_height,
        )
    };
    fit_slash_entries(&mut msg).map_err(|e| RpcError::InternalError(e.to_string()))?;

    if !msg.unstakes.len().is_zero() {
        return Err(
            RpcError::InvalidParams("Specifying unstakes not supported".to_string()).into(),
        );
    }

    let subnet = subnet_state_at(&data.db, msg.subnet_id, finalities.parent_finality_height)?;

    let secp = bitcoin::secp256k1::Secp256k1::new();

    let genesis_info = data
        .db
        .get_subnet_genesis_info(msg.subnet_id)
        .map_err(RpcError::DbError)?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            msg.subnet_id
        )))?;
    let plan = plan_checkpoint(data, &genesis_info, &subnet, finalities, &mut msg, &earlier)?;
    check_checkpoint_signer(&plan.signer, &validator_xonly_pubkey)?;

    if subnet.is_killed() {
        error!(
            "Subnet {} is killed, cannot generate checkpoint.",
            msg.subnet_id
        );
        return Err(RpcError::InvalidParams(format!(
            "Subnet {} is killed, cannot generate checkpoint.",
            msg.subnet_id
        ))
        .into());
    }

    let should_kill_subnet = subnet.should_kill();

    // Fill in the subnet addresses, erroring out if any subnet is not found
    msg.update_subnets_for_transfer(&*data.db, finalities.parent_finality_height)
        .map_err(|e| {
            error!("Error updating subnets for transfer: {}", e);
            RpcError::InvalidParams(e.to_string())
        })?;

    let unspent = &plan.unspent;
    let mut exhaust_unspent = plan.sweep;

    let ue_members = {
        let txn = data.db.read_txn().map_err(RpcError::DbError)?;
        ue_members(&data.db, &txn, msg.subnet_id, &subnet.committee)?
    };

    if should_kill_subnet {
        // Mark the checkpoint as a kill checkpoint
        msg.is_kill_checkpoint = true;
        exhaust_unspent = true;

        // Calculation of total unspent and stake amounts, alongside with transfers and withdrawals to process

        let total_unspent_amount = unspent.iter().map(|u| u.amount).sum::<bitcoin::Amount>();
        let total_stake_amount = subnet
            .committee
            .validators
            .iter()
            .filter(|v| !ue_members.contains(&v.pubkey))
            .map(|v| v.collateral)
            .sum::<bitcoin::Amount>();

        let total_transfer_amount_to_process = msg
            .transfers
            .iter()
            .map(|t| t.amount)
            .sum::<bitcoin::Amount>();

        let total_withdrawal_amount_to_process = msg
            .withdrawals
            .iter()
            .map(|w| w.amount)
            .sum::<bitcoin::Amount>();

        let total_extra_amount = total_unspent_amount
            - total_stake_amount
            - total_withdrawal_amount_to_process
            - total_transfer_amount_to_process;

        info!(
            "Killing subnet {}, total unspent amount: {}, total stake amount: {}, extra value after withdrawals and transfers: {}",
            msg.subnet_id, total_unspent_amount, total_stake_amount, total_extra_amount
        );

        // Process all validators in the committee for unstaking
        msg.unstakes = kill_unstakes(&subnet.committee, &ue_members);

        info!(
            "Killing subnet {}, processing {} unstakes.",
            msg.subnet_id,
            msg.unstakes.len()
        );
    } else if plan.rotation && subnet.is_activated() {
        msg.unstakes = rotation_unstakes(&plan.stake_changes, &subnet.committee, &ue_members);

        info!(
            "Rotation checkpoint of epoch {} of subnet {} at subnet height {} to multisig address {}",
            plan.epoch, msg.subnet_id, msg.checkpoint_height, plan.change_address
        );
        info!("Processing {} unstakes.", msg.unstakes.len());
    }

    let unsigned_psbt = msg
        .build_checkpoint_psbt(
            &plan.signer,
            &plan.change_address,
            exhaust_unspent,
            fee_rate,
            unspent,
            genesis_info.create_subnet_msg.min_deposit,
        )
        .map_err(|e| {
            error!(
                "Error generating checkpoint psbt for subnet_id={}: {}",
                &msg.subnet_id, e
            );

            RpcError::InternalError(e.to_string())
        })?;

    let checkpoint_txid = unsigned_psbt.unsigned_tx.compute_txid();

    let batch_transfer_tx = msg
        .make_reveal_batch_transfer_tx(checkpoint_txid, fee_rate, &plan.change_address)
        .map_err(|e| {
            error!(
                "Error generating batch transfer tx for subnet_id={}: {}",
                &msg.subnet_id, e
            );

            RpcError::InternalError(e.to_string())
        })?;

    trace!(
        "checkpoint_txid={} batch_transfer_txid={:?}",
        checkpoint_txid,
        batch_transfer_tx.clone().map(|tx| tx.compute_txid()),
    );

    let batch_transfer_tx_hex =
        batch_transfer_tx.map(|tx| bitcoin::consensus::encode::serialize_hex(&tx));

    let validator_keypair = validator_sk.keypair(&secp);

    let (_, psbt_inputs_signatures) =
        multisig::sign_spend_psbt(&secp, unsigned_psbt.clone(), validator_keypair).map_err(
            |e| {
                error!(
                    "Error signing multisig spend psbt for subnet_id={}: {}",
                    &msg.subnet_id, e
                );
                RpcError::InternalError(e.to_string())
            },
        )?;

    let unsigned_psbt_bytes = unsigned_psbt.serialize();
    let unsigned_psbt_hash = bitcoin::hashes::sha256::Hash::hash(&unsigned_psbt_bytes);
    let unsigned_psbt_base64 = BASE64_STANDARD.encode(unsigned_psbt_bytes);

    Ok(GenCheckpointPsbtResponse {
        unsigned_psbt_base64,
        unsigned_psbt_hash,
        psbt_inputs_signatures,
        unsigned_psbt,
        batch_transfer_tx_hex,
    })
}

/// Identical to `gen_checkpoint_psbt` but skips the token-transfer balance
/// check.  Only available with the `dev` feature.  Used by the monitor tester
/// to inject malicious checkpoints that exceed subnet balances so we can verify
/// the monitor enforces the firewall on its side.
#[cfg(feature = "dev")]
pub async fn dev_gen_checkpoint_psbt(
    data: Data<Arc<ServerData>>,
    Params(params): Params<serde_json::Value>,
) -> Result<GenCheckpointPsbtResponse, JsonRpcError> {
    run_blocking(&data, move |data| {
        dev_gen_checkpoint_psbt_blocking(data, params)
    })
    .await
}

#[cfg(feature = "dev")]
fn dev_gen_checkpoint_psbt_blocking(
    data: &ServerData,
    mut params: serde_json::Value,
) -> Result<GenCheckpointPsbtResponse, JsonRpcError> {
    let finalities = ParentFinalities::of_request(&params)?;
    let fee_rate = checkpoint_fee_rate(&params)?;
    let earlier = EarlierCheckpoint::of_request(&mut params)?;
    drop_invalid_withdrawals(&mut params);
    let mut msg: IpcCheckpointSubnetMsg =
        serde_json::from_value(params).map_err(|e| RpcError::InvalidParams(e.to_string()))?;
    info!(
        "dev_gen_checkpoint_psbt (no balance check): {:?} {:?}",
        msg, finalities
    );
    finalities.check_processed(&data.db)?;

    let (validator_xonly_pubkey, validator_sk) = validator_key(data, msg.subnet_id)?;

    if let Err(err) = msg.validate() {
        error!("Invalid checkpoint message={msg:?}: {err}");
        return Err(RpcError::InvalidParams(err.to_string()).into());
    }

    if msg.change_address.is_some() {
        return Err(
            RpcError::InvalidParams("Specifying change address not supported".to_string()).into(),
        );
    }

    if !msg.unstakes.len().is_zero() {
        return Err(
            RpcError::InvalidParams("Specifying unstakes not supported".to_string()).into(),
        );
    }

    let subnet = subnet_state_at(&data.db, msg.subnet_id, finalities.parent_finality_height)?;

    let secp = bitcoin::secp256k1::Secp256k1::new();

    let genesis_info = data
        .db
        .get_subnet_genesis_info(msg.subnet_id)
        .map_err(RpcError::DbError)?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            msg.subnet_id
        )))?;
    let plan = plan_checkpoint(data, &genesis_info, &subnet, finalities, &mut msg, &earlier)?;
    check_checkpoint_signer(&plan.signer, &validator_xonly_pubkey)?;

    if subnet.is_killed() {
        error!(
            "Subnet {} is killed, cannot generate checkpoint.",
            msg.subnet_id
        );
        return Err(RpcError::InvalidParams(format!(
            "Subnet {} is killed, cannot generate checkpoint.",
            msg.subnet_id
        ))
        .into());
    }

    msg.update_subnets_for_transfer(&*data.db, finalities.parent_finality_height)
        .map_err(|e| {
            error!("Error updating subnets for transfer: {}", e);
            RpcError::InvalidParams(e.to_string())
        })?;

    // balance check intentionally omitted

    let unsigned_psbt = msg
        .build_checkpoint_psbt(
            &plan.signer,
            &plan.change_address,
            plan.sweep,
            fee_rate,
            &plan.unspent,
            genesis_info.create_subnet_msg.min_deposit,
        )
        .map_err(|e| {
            error!(
                "Error generating checkpoint psbt for subnet_id={}: {}",
                &msg.subnet_id, e
            );
            RpcError::InternalError(e.to_string())
        })?;

    let checkpoint_txid = unsigned_psbt.unsigned_tx.compute_txid();

    let batch_transfer_tx = msg
        .make_reveal_batch_transfer_tx(checkpoint_txid, fee_rate, &plan.change_address)
        .map_err(|e| {
            error!(
                "Error generating batch transfer tx for subnet_id={}: {}",
                &msg.subnet_id, e
            );
            RpcError::InternalError(e.to_string())
        })?;

    trace!(
        "checkpoint_txid={} batch_transfer_txid={:?}",
        checkpoint_txid,
        batch_transfer_tx.clone().map(|tx| tx.compute_txid()),
    );

    let batch_transfer_tx_hex =
        batch_transfer_tx.map(|tx| bitcoin::consensus::encode::serialize_hex(&tx));

    let validator_keypair = validator_sk.keypair(&secp);

    let (_, psbt_inputs_signatures) =
        multisig::sign_spend_psbt(&secp, unsigned_psbt.clone(), validator_keypair).map_err(
            |e| {
                error!(
                    "Error signing multisig spend psbt for subnet_id={}: {}",
                    &msg.subnet_id, e
                );
                RpcError::InternalError(e.to_string())
            },
        )?;

    let unsigned_psbt_bytes = unsigned_psbt.serialize();
    let unsigned_psbt_hash = bitcoin::hashes::sha256::Hash::hash(&unsigned_psbt_bytes);
    let unsigned_psbt_base64 = BASE64_STANDARD.encode(unsigned_psbt_bytes);

    Ok(GenCheckpointPsbtResponse {
        unsigned_psbt_base64,
        unsigned_psbt_hash,
        psbt_inputs_signatures,
        unsigned_psbt,
        batch_transfer_tx_hex,
    })
}

#[derive(Serialize, Deserialize)]
pub struct DevMultisignPsbtParams {
    pub unsigned_psbt_base64: String,
    pub secret_keys: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct DevMultisignPsbtResponse {
    // Include signatures for each input, mapped by pubkey
    pub signatures: Vec<(
        bitcoin::XOnlyPublicKey,
        Vec<bitcoin::secp256k1::schnorr::Signature>,
    )>,
}

#[cfg(feature = "dev")]
pub async fn dev_multisign_psbt(
    _data: Data<Arc<ServerData>>,
    Params(params): Params<DevMultisignPsbtParams>,
) -> Result<DevMultisignPsbtResponse, JsonRpcError> {
    info!(
        "dev_multisign_psbt: unsigned_psbt with {} secret_keys",
        params.secret_keys.len()
    );

    // Decode base64 PSBT
    let psbt_bytes = BASE64_STANDARD
        .decode(params.unsigned_psbt_base64.as_bytes())
        .map_err(|e| {
            error!("Invalid base64 format for PSBT: {}", e);
            RpcError::InvalidParams(format!("Invalid base64 format for PSBT: {}", e))
        })?;

    // Deserialize PSBT
    let unsigned_psbt = bitcoin::psbt::Psbt::deserialize(&psbt_bytes).map_err(|e| {
        error!("Invalid PSBT format: {}", e);
        RpcError::InvalidParams(format!("Invalid PSBT format: {}", e))
    })?;

    let secp = bitcoin::secp256k1::Secp256k1::new();

    // Store signatures keyed by public key
    let mut all_signatures = Vec::new();

    // Convert each hex string to a SecretKey and sign the PSBT
    for hex_key in params.secret_keys {
        // Remove "0x" prefix if present
        let hex_key = hex_key.strip_prefix("0x").unwrap_or(&hex_key);

        // Convert hex string to bytes
        let key_bytes = hex::decode(hex_key).map_err(|e| {
            error!("Invalid hex format for secret key: {}", e);
            RpcError::InvalidParams(format!("Invalid hex format for secret key: {}", e))
        })?;

        // Create secret key from bytes
        let secret_key = bitcoin::secp256k1::SecretKey::from_slice(&key_bytes).map_err(|e| {
            error!("Invalid secret key: {}", e);
            RpcError::InvalidParams(format!("Invalid secret key: {}", e))
        })?;

        // Create keypair
        let keypair = secret_key.keypair(&secp);
        let (xonly_pubkey, _) = keypair.x_only_public_key();

        // Sign and collect signatures
        let (_, signatures) = multisig::sign_spend_psbt(&secp, unsigned_psbt.clone(), keypair)
            .map_err(|e| {
                error!("Error signing psbt with key: {}", e);
                RpcError::InternalError(e.to_string())
            })?;

        all_signatures.push((xonly_pubkey, signatures));
    }

    Ok(DevMultisignPsbtResponse {
        signatures: all_signatures,
    })
}

#[derive(Serialize, Deserialize)]
pub struct FinalizeCheckpointPsbtParams {
    subnet_id: SubnetId,
    unsigned_psbt_base64: String,
    /// Each signer's signatures, one per input, in hex, as posted to the subnet.
    signatures: Vec<Vec<String>>,
    batch_transfer_tx_hex: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct FinalizeCheckpointPsbtResponse {
    tx: bitcoin::Transaction,
    txid: String,
    tx_hex: String,
    batch_transfer_txid: Option<String>,
    /// The transactions that the Bitcoin L1 node already held, the others were sent now.
    already_held: Vec<String>,
}

pub async fn finalize_checkpoint_psbt(
    data: Data<Arc<ServerData>>,
    Params(params): Params<FinalizeCheckpointPsbtParams>,
) -> Result<FinalizeCheckpointPsbtResponse, JsonRpcError> {
    run_blocking(&data, move |data| {
        finalize_checkpoint_psbt_blocking(data, params)
    })
    .await
}

fn finalize_checkpoint_psbt_blocking(
    data: &ServerData,
    params: FinalizeCheckpointPsbtParams,
) -> Result<FinalizeCheckpointPsbtResponse, JsonRpcError> {
    info!("finalize_checkpoint_psbt for subnet {}", params.subnet_id);

    let batch_transfer_tx: Option<bitcoin::Transaction> = match params.batch_transfer_tx_hex {
        Some(hex) => {
            if hex.is_empty() {
                None
            } else {
                let tx_bytes = hex::decode(hex).map_err(|e| {
                    error!("Invalid hex format for batch transfer tx: {}", e);
                    RpcError::InvalidParams(format!(
                        "Invalid hex format for batch transfer tx: {}",
                        e
                    ))
                })?;

                Some(bitcoin::consensus::deserialize(&tx_bytes).map_err(|e| {
                    error!("Invalid transaction format for batch transfer tx: {}", e);
                    RpcError::InvalidParams(format!(
                        "Invalid transaction format for batch transfer tx: {}",
                        e
                    ))
                })?)
            }
        }
        None => None,
    };

    // Decode base64 PSBT
    let psbt_bytes = BASE64_STANDARD
        .decode(params.unsigned_psbt_base64.as_bytes())
        .map_err(|e| {
            error!("Invalid base64 format for PSBT: {}", e);
            RpcError::InvalidParams(format!("Invalid base64 format for PSBT: {}", e))
        })?;

    // Deserialize PSBT
    let unsigned_psbt = bitcoin::psbt::Psbt::deserialize(&psbt_bytes).map_err(|e| {
        error!("Invalid PSBT format: {}", e);
        RpcError::InvalidParams(format!("Invalid PSBT format: {}", e))
    })?;

    let secp = bitcoin::secp256k1::Secp256k1::new();

    // A malformed signature counts as missing for its input
    let signatures: Vec<Vec<_>> = params
        .signatures
        .iter()
        .map(|sigs| sigs.iter().map(|sig| sig.parse().ok()).collect())
        .collect();

    // Each signer's key is the one of the configuration that signs the checkpoint, also after a
    // configuration rotation, for which its signatures verify
    let signers =
        multisig::signers_of_spend_psbt(&secp, &unsigned_psbt, &signatures).map_err(|e| {
            error!("Error resolving the signers of the PSBT: {}", e);
            RpcError::InternalError(e.to_string())
        })?;

    // Nothing is posted while the valid signatures of an input stay below its threshold
    let finalized_tx = multisig::finalize_spend_psbt_from_sigs(&secp, &unsigned_psbt, &signers)
        .map_err(|e| match e {
            multisig::MultisigError::SignaturesMissing(_) => {
                info!("Waiting for signatures: {}", e);
                RpcError::SignaturesMissing(e.to_string())
            }
            _ => {
                error!("Error finalizing PSBT: {}", e);
                RpcError::InternalError(e.to_string())
            }
        })?;

    // Convert transaction to hex
    let tx_hex = hex::encode(bitcoin::consensus::serialize(&finalized_tx));

    // Get transaction ID
    let txid = finalized_tx.compute_txid().to_string();
    let batch_transfer_txid = batch_transfer_tx
        .clone()
        .map(|tx| tx.compute_txid().to_string());

    trace!("checkpoint_txid = {}", txid);
    if let Some(ref batch_transfer_txid) = batch_transfer_txid {
        trace!("batch_transfer_txid = {}", *batch_transfer_txid);
    }

    // The checkpoint, then once it counts as submitted, its batch-transfer transaction
    let mut already_held = vec![];
    for tx in std::iter::once(&finalized_tx).chain(batch_transfer_tx.as_ref()) {
        let sent = bitcoin_utils::submit_transaction(&data.btc_rpc, tx).map_err(|e| {
            error!(
                "Error sending transaction {} to Bitcoin network: {}",
                tx.compute_txid(),
                e
            );
            RpcError::InternalError(format!(
                "Error sending transaction {} to Bitcoin network: {}",
                tx.compute_txid(),
                e
            ))
        })?;
        if sent {
            info!(
                "Transaction {} sent to the Bitcoin network",
                tx.compute_txid()
            );
        } else {
            info!(
                "Transaction {} already held by the Bitcoin L1 node",
                tx.compute_txid()
            );
            already_held.push(tx.compute_txid().to_string());
        }
    }

    Ok(FinalizeCheckpointPsbtResponse {
        tx: finalized_tx,
        txid,
        tx_hex,
        batch_transfer_txid,
        already_held,
    })
}

// Stake collateral

#[derive(Serialize, Deserialize)]
pub struct StakeCollateralResponse {
    txid: bitcoin::Txid,
}

pub async fn stake_collateral(
    data: Data<Arc<ServerData>>,
    Params(FeeRequest {
        msg,
        fee_rate: requested,
        confirm,
    }): Params<FeeRequest<IpcStakeCollateralMsg>>,
) -> Result<StakeCollateralResponse, JsonRpcError> {
    info!(
        "stakecollateral: {} {} {}",
        msg.subnet_id, msg.pubkey, msg.amount
    );

    if let Err(err) = msg.validate() {
        error!("Invalid stake collateral message={msg:?}: {err}");
        return Err(RpcError::InvalidParams(err.to_string()).into());
    }
    let tip = run_blocking(&data, processed_tip).await?;

    let subnet_state = data
        .db
        .get_subnet_state(msg.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            msg.subnet_id
        )))?;

    {
        let txn = data.db.read_txn().map_err(RpcError::DbError)?;
        collateral::refuse_ue_member(&*data.db, &txn, msg.subnet_id, &msg.pubkey).map_err(|e| {
            error!("{e}");
            RpcError::InvalidParams(e.to_string())
        })?;
    }
    msg.validate_for_subnet(&subnet_state).map_err(|e| {
        error!(
            "Error validating stake collateral msg for subnet info: {}",
            e
        );
        RpcError::InvalidParams(e.to_string())
    })?;
    let genesis_info = data
        .db
        .get_subnet_genesis_info(msg.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            msg.subnet_id
        )))?;
    {
        let txn = data.db.read_txn().map_err(RpcError::DbError)?;
        epochs::next_multisig_members(&*data.db, &txn, &genesis_info, &subnet_state)
            .and_then(|members| Ok(msg.validate_for_members(&members)?))
            .map_err(|e| {
                error!(
                    "Error validating stake collateral msg for subnet info: {}",
                    e
                );
                RpcError::InvalidParams(e.to_string())
            })?;
    }

    let multisig_address = subnet_state.multisig_address();

    let txid = run_blocking(&data, move |data| {
        let fee_rate = fee_rate(data, requested)?;
        msg.submit_to_bitcoin(&data.btc_rpc, &multisig_address, tip, fee_rate, confirm)
            .map_err(submit_error)
    })
    .await?;

    Ok(StakeCollateralResponse { txid })
}

// Import a validator key

#[derive(Serialize, Deserialize)]
pub struct ImportValidatorKeyParams {
    pub subnet_id: SubnetId,
    /// The file of the validator's secret key for the subnet, 64 hex characters
    pub path: std::path::PathBuf,
}

#[derive(Serialize, Deserialize)]
pub struct ImportValidatorKeyResponse {
    pub pubkey: bitcoin::XOnlyPublicKey,
}

/// `importvalidatorkey`: stores the validator key of a subnet, which signs for it from then on.
pub async fn import_validator_key(
    data: Data<Arc<ServerData>>,
    Params(params): Params<ImportValidatorKeyParams>,
) -> Result<ImportValidatorKeyResponse, JsonRpcError> {
    run_blocking(&data, move |data| {
        let pubkey = data
            .validator_keys
            .import(params.subnet_id, &params.path)
            .map_err(|e| {
                error!("importvalidatorkey refused: {e}");
                RpcError::InvalidParams(e.to_string())
            })?;
        Ok(ImportValidatorKeyResponse { pubkey })
    })
    .await
}

// Import an EOTS key

#[derive(Serialize, Deserialize)]
pub struct ImportEotsKeyParams {
    pub subnet_id: SubnetId,
    /// The file of the EOTS secret key, 64 hex characters
    pub path: std::path::PathBuf,
    /// The file of the nonce seed, 64 hex characters
    pub nonce_seed_path: std::path::PathBuf,
}

#[derive(Serialize, Deserialize)]
pub struct ImportEotsKeyResponse {
    pub pk_eots: bitcoin::XOnlyPublicKey,
}

/// `importeotskey`: stores the EOTS key and the nonce seed of a subnet, refused when the provider
/// holds an EOTS key for the subnet.
pub async fn import_eots_key(
    data: Data<Arc<ServerData>>,
    Params(params): Params<ImportEotsKeyParams>,
) -> Result<ImportEotsKeyResponse, JsonRpcError> {
    run_blocking(&data, move |data| {
        let pk_eots = data
            .eots_keys
            .import(params.subnet_id, &params.path, &params.nonce_seed_path)
            .map_err(|e| {
                error!("importeotskey refused: {e}");
                RpcError::InvalidParams(e.to_string())
            })?;
        Ok(ImportEotsKeyResponse { pk_eots })
    })
    .await
}

// Unstake collateral

#[derive(Serialize, Deserialize)]
pub struct UnstakeCollateralResponse {
    txid: bitcoin::Txid,
}

pub async fn unstake_collateral(
    data: Data<Arc<ServerData>>,
    Params(mut msg): Params<IpcUnstakeCollateralMsg>,
) -> Result<UnstakeCollateralResponse, JsonRpcError> {
    info!("unstakecollateral: {} {}", msg.subnet_id, msg.amount);

    let (validator_xpk, validator_sk) = validator_key(&data, msg.subnet_id)?;

    msg.pubkey = Some(validator_xpk);

    if let Err(err) = msg.validate() {
        error!("Invalid unstake collateral message={msg:?}: {err}");
        return Err(RpcError::InvalidParams(err.to_string()).into());
    }
    let tip = run_blocking(&data, processed_tip).await?;

    let genesis_info = data
        .db
        .get_subnet_genesis_info(msg.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            msg.subnet_id
        )))?;

    let subnet_state = data
        .db
        .get_subnet_state(msg.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            msg.subnet_id
        )))?;

    {
        let txn = data.db.read_txn().map_err(RpcError::DbError)?;
        collateral::refuse_ue_member(&*data.db, &txn, msg.subnet_id, &validator_xpk).map_err(
            |e| {
                error!("{e}");
                RpcError::InvalidParams(e.to_string())
            },
        )?;
    }
    msg.validate_for_subnet(&genesis_info, &subnet_state)
        .map_err(|e| {
            error!(
                "Error validating unstake collateral msg for subnet info: {}",
                e
            );
            RpcError::InvalidParams(e.to_string())
        })?;
    {
        let txn = data.db.read_txn().map_err(RpcError::DbError)?;
        epochs::next_multisig_members(&*data.db, &txn, &genesis_info, &subnet_state)
            .and_then(|members| msg.validate_for_members(&genesis_info, &members))
            .map_err(|e| {
                error!(
                    "Error validating unstake collateral msg for subnet info: {}",
                    e
                );
                RpcError::InvalidParams(e.to_string())
            })?;
    }

    let multisig_address = subnet_state.multisig_address();

    let txid = run_blocking(&data, move |data| {
        msg.submit_to_bitcoin(&data.btc_rpc, &multisig_address, validator_sk, tip)
            .map_err(|e| JsonRpcError::internal(e.to_string()))
    })
    .await?;

    Ok(UnstakeCollateralResponse { txid })
}

#[derive(Serialize, Deserialize)]
pub struct UnstakeUeResponse {
    txid: bitcoin::Txid,
    /// The collateral spent, before the fee
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    amount: bitcoin::Amount,
    /// The address paid
    address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
}

/// Spends this validator's matured join-ue collaterals paying the backup address of the latest
/// matured record in one transaction.
pub async fn unstake_ue(
    data: Data<Arc<ServerData>>,
    Params(request): Params<FeeRequest<GetSubnetParams>>,
) -> Result<UnstakeUeResponse, JsonRpcError> {
    run_blocking(&data, move |data| unstake_ue_blocking(data, request)).await
}

fn unstake_ue_blocking(
    data: &ServerData,
    FeeRequest {
        msg: params,
        fee_rate: requested,
        confirm,
    }: FeeRequest<GetSubnetParams>,
) -> Result<UnstakeUeResponse, JsonRpcError> {
    info!("unstakeue: {}", params.subnet_id);

    let next_height = next_block_height(data)?;
    let (validator_xpk, validator_sk) = validator_key(data, params.subnet_id)?;
    let invalid = |m: String| -> JsonRpcError {
        error!("unstakeue rejected: {m}");
        RpcError::InvalidParams(m).into()
    };
    let internal = |e: &dyn std::fmt::Display| -> JsonRpcError {
        error!("unstakeue failed: {e}");
        RpcError::InternalError(e.to_string()).into()
    };

    let records = data
        .db
        .get_ue_collaterals(params.subnet_id)
        .map_err(RpcError::DbError)?
        .into_iter()
        .filter(|r| r.pubkey == validator_xpk && r.spent.is_none())
        .collect::<Vec<_>>();
    if records.is_empty() {
        return Err(invalid(format!(
            "Validator {validator_xpk} has no unspent join-ue collateral in subnet {}",
            params.subnet_id
        )));
    }

    // The matured records paying the backup address of the latest matured one
    let Some(latest) = records
        .iter()
        .filter(|r| u64::from(r.timeout) < next_height)
        .max_by_key(|r| r.timeout)
        .cloned()
    else {
        let earliest = records.iter().map(|r| r.timeout).min().expect("non-empty");
        return Err(invalid(format!(
            "No matured join-ue collateral: the earliest matures at block {earliest}, the next Bitcoin block is {next_height}"
        )));
    };
    let matured = records
        .iter()
        .filter(|r| u64::from(r.timeout) < next_height && r.backup_address == latest.backup_address)
        .collect::<Vec<_>>();

    let to = latest
        .backup_address
        .clone()
        .require_network(network())
        .map_err(|e| invalid(format!("backup address: {e}")))?;
    // A standard transaction weighs at most 400,000 weight units and an exit input about 305
    const MAX_EXIT_INPUTS: usize = 1000;
    if matured.len() > MAX_EXIT_INPUTS {
        info!(
            "unstakeue: {} matured outputs, spending {MAX_EXIT_INPUTS} now and the rest on the next call",
            matured.len()
        );
    }
    let txn = data.db.read_txn().map_err(RpcError::DbError)?;
    let inputs = matured
        .iter()
        .take(MAX_EXIT_INPUTS)
        .map(|r| {
            Ok(collateral::UeExitInput {
                outpoint: r.outpoint,
                value: r.value,
                script: collateral::collateral_script_of(&*data.db, &txn, r)?,
            })
        })
        .collect::<Result<Vec<_>, IpcLibError>>()
        .map_err(|e| internal(&e))?;
    let amount = inputs.iter().map(|i| i.value).sum::<bitcoin::Amount>();
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let keypair = validator_sk.keypair(&secp);
    let fee_rate = fee_rate(data, requested)?;
    let tx = collateral::build_ue_exit_tx(&secp, &inputs, &keypair, &to, fee_rate)
        .map_err(|e| internal(&e))?;
    bitcoin_utils::check_fee(
        fee_rate,
        amount - tx.output[0].value,
        Some(amount),
        None,
        confirm,
    )
    .map_err(RpcError::NeedsConfirmation)?;
    let txid = data
        .btc_rpc
        .send_raw_transaction(&tx)
        .map_err(|e| internal(&e))?;
    info!(
        "unstakeue: spent {} collateral outputs ({amount}) of validator {validator_xpk} in subnet {} to {to}, txid={txid}",
        inputs.len(),
        params.subnet_id
    );

    Ok(UnstakeUeResponse {
        txid,
        amount,
        address: latest.backup_address,
    })
}

// Stake changes

#[derive(Serialize, Deserialize)]
pub struct GetStakeChangesParams {
    pub subnet_id: SubnetId,
    pub block_height: u64,
}

pub async fn get_stake_changes(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetStakeChangesParams>,
) -> Result<Vec<db::StakeChangeRequest>, JsonRpcError> {
    info!(
        "getstakechanges: {} at {}",
        params.subnet_id, params.block_height
    );

    // Check subnet exists
    data.db
        .get_subnet_state(params.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            params.subnet_id
        )))?;

    data.db
        .get_stake_changes_by_height(params.subnet_id, params.block_height)
        .map_err(|e| {
            error!("Error getting stake changes from Db: {}", e);
            RpcError::DbError(e).into()
        })
}

// Kill subnet

#[derive(Serialize, Deserialize)]
pub struct KillSubnetResponse {
    txid: bitcoin::Txid,
}

pub async fn kill_subnet(
    data: Data<Arc<ServerData>>,
    Params(mut msg): Params<IpcKillSubnetMsg>,
) -> Result<KillSubnetResponse, JsonRpcError> {
    info!("killsubnet: {}", msg.subnet_id);

    let (validator_xpk, validator_sk) = validator_key(&data, msg.subnet_id)?;

    msg.pubkey = Some(validator_xpk);

    if let Err(err) = msg.validate() {
        error!("Invalid kill subnet message={msg:?}: {err}");
        return Err(RpcError::InvalidParams(err.to_string()).into());
    }
    let tip = run_blocking(&data, processed_tip).await?;

    let genesis_info = data
        .db
        .get_subnet_genesis_info(msg.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            msg.subnet_id
        )))?;

    let subnet_state = data
        .db
        .get_subnet_state(msg.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            msg.subnet_id
        )))?;

    msg.validate_for_subnet(&genesis_info, &subnet_state)
        .map_err(|e| {
            error!("Error validating kill subnet msg for subnet info: {}", e);
            RpcError::InvalidParams(e.to_string())
        })?;

    let current_block_height = last_processed_height(&data.db)?;

    let current_valid_requests = data
        .db
        .get_valid_kill_requests(msg.subnet_id, current_block_height)
        .map_err(|e| {
            error!("Error getting valid kill requests from Db: {}", e);
            RpcError::DbError(e)
        })?;

    // Check if the validator has already submitted a kill request
    if current_valid_requests
        .iter()
        .any(|kr| kr.validator_xpk == validator_xpk)
    {
        return Err(RpcError::InvalidParams(format!(
            "Validator {} has already submitted a kill request for subnet {}",
            validator_xpk, msg.subnet_id
        ))
        .into());
    }

    let multisig_address = subnet_state.multisig_address();

    let txid = run_blocking(&data, move |data| {
        msg.submit_to_bitcoin(&data.btc_rpc, &multisig_address, validator_sk, tip)
            .map_err(|e| JsonRpcError::internal(e.to_string()))
    })
    .await?;

    Ok(KillSubnetResponse { txid })
}

// Stake changes

#[derive(Serialize, Deserialize)]
pub struct GetKillRequestsParams {
    pub subnet_id: SubnetId,
}

pub async fn get_kill_requests(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetKillRequestsParams>,
) -> Result<Vec<db::KillRequest>, JsonRpcError> {
    info!("getkillrequests: {}", params.subnet_id);

    // Check subnet exists
    data.db
        .get_subnet_state(params.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            params.subnet_id
        )))?;

    let current_block_height = last_processed_height(&data.db)?;

    let valid_kill_requests = data
        .db
        .get_valid_kill_requests(params.subnet_id, current_block_height)
        .map_err(|e| {
            error!("Error getting valid kill requests from Db: {}", e);
            RpcError::DbError(e)
        })?;

    Ok(valid_kill_requests)
}

#[derive(Serialize, Deserialize)]
#[cfg(feature = "dev")]
pub struct DevKillSubnetParams {
    subnet_id: SubnetId,
    secret_keys: Vec<String>,
}

#[cfg(feature = "dev")]
pub async fn dev_kill_subnet(
    data: Data<Arc<ServerData>>,
    Params(params): Params<DevKillSubnetParams>,
) -> Result<Vec<KillSubnetResponse>, JsonRpcError> {
    run_blocking(&data, move |data| dev_kill_subnet_blocking(data, params)).await
}

#[cfg(feature = "dev")]
fn dev_kill_subnet_blocking(
    data: &ServerData,
    params: DevKillSubnetParams,
) -> Result<Vec<KillSubnetResponse>, JsonRpcError> {
    use std::str::FromStr;

    info!(
        "dev_killsubnet: {} with {} secret keys",
        params.subnet_id,
        params.secret_keys.len()
    );
    let tip = processed_tip(data)?;

    let genesis_info = data
        .db
        .get_subnet_genesis_info(params.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            params.subnet_id
        )))?;

    let subnet_state = data
        .db
        .get_subnet_state(params.subnet_id)
        .map_err(|e| {
            error!("Error getting subnet info from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or(RpcError::InvalidParams(format!(
            "Subnet {} not found.",
            params.subnet_id
        )))?;

    let current_block_height = last_processed_height(&data.db)?;

    let valid_kill_requests = data
        .db
        .get_valid_kill_requests(params.subnet_id, current_block_height)
        .map_err(|e| {
            error!("Error getting valid kill requests from Db: {}", e);
            RpcError::DbError(e)
        })?;

    let multisig_address = subnet_state.multisig_address();
    let mut responses = Vec::new();

    for secret_key_str in params.secret_keys {
        // Parse the secret key
        let secret_key = bitcoin::secp256k1::SecretKey::from_str(&secret_key_str).map_err(|e| {
            error!("Invalid secret key: {}", e);
            RpcError::InvalidParams(format!("Invalid secret key: {}", e))
        })?;

        // Get the public key from the secret key
        let secp = bitcoin::secp256k1::Secp256k1::new();
        let (validator_xpk, _) = secret_key.x_only_public_key(&secp);

        if valid_kill_requests
            .iter()
            .any(|kr| kr.validator_xpk == validator_xpk)
        {
            continue; // Skip if this validator has already submitted a kill request
        }

        // Create the kill subnet message
        let msg = IpcKillSubnetMsg {
            subnet_id: params.subnet_id,
            pubkey: Some(validator_xpk),
        };

        // Validate the message
        if let Err(err) = msg.validate() {
            error!("Invalid kill subnet message={msg:?}: {err}");
            return Err(RpcError::InvalidParams(err.to_string()).into());
        }

        // Validate for the specific subnet
        if let Err(err) = msg.validate_for_subnet(&genesis_info, &subnet_state) {
            error!("Error validating kill subnet msg for subnet info: {}", err);
            return Err(RpcError::InvalidParams(err.to_string()).into());
        }

        // Submit to Bitcoin
        let txid = msg
            .submit_to_bitcoin(&data.btc_rpc, &multisig_address, secret_key, tip)
            .map_err(|e| {
                error!("Error submitting kill subnet transaction: {}", e);
                JsonRpcError::internal(e.to_string())
            })?;

        info!("Kill subnet transaction submitted with txid: {}", txid);
        responses.push(KillSubnetResponse { txid });
    }

    Ok(responses)
}

#[cfg(feature = "emission_chain")]
pub async fn get_rewarded_collaterals(
    data: Data<Arc<ServerData>>,
    Params(params): Params<crate::rewards::GetRewardedCollateralsParams>,
) -> Result<crate::rewards::GetRewardedCollateralsResponse, JsonRpcError> {
    let reward_config = RewardConfig::new_from_env()
        .unwrap_or_else(|e| panic!("Failed to load reward config: {}", e));

    let (start_height, end_height) =
        reward_config
            .snapshot_boundaries(params.snapshot)
            .map_err(|e| {
                RpcError::InternalError(format!(
                "Error getting boundaries for snapshot {}. Is the server configured correctly?: {}",
                params.snapshot,
                e
            ))
            })?;

    let last_processed_block = last_processed_height(&data.db)?;

    info!(
        "get_validator_rewards snapshot={} start_height={} end_height={}. Last proccessed Bitcoin block={}",
        params.snapshot, start_height, end_height, last_processed_block
    );

    let result = data
        .db
        .get_snapshot_result(params.snapshot)
        .map_err(|e| {
            error!("Error getting reward result from Db: {}", e);
            RpcError::DbError(e)
        })?
        .ok_or_else(|| {
            info!("No cached rewards found for snapshot {}. Last processed block: {last_processed_block}", params.snapshot);
            RpcError::InvalidParams(format!(
                "No cached rewards found for snapshot {}",
                params.snapshot
            ))
        })?;

    Ok(crate::rewards::GetRewardedCollateralsResponse {
        collaterals: result
            .rewards_list
            .into_iter()
            .map(|(pk, amt)| (crate::eth_utils::eth_addr_from_x_only_pubkey(pk), amt))
            .collect(),
        total_rewarded_collateral: result.total_rewarded_collateral,
    })
}

/// A validator's EOTS key
#[derive(Serialize, Deserialize, Debug)]
pub struct EotsKeyEntry {
    pub pubkey: bitcoin::XOnlyPublicKey,
    pub pk_eots: bitcoin::XOnlyPublicKey,
}

/// `geteotskeys`: the EOTS key of every validator that joined with a collateral output.
pub async fn get_eots_keys(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetSubnetParams>,
) -> Result<Vec<EotsKeyEntry>, JsonRpcError> {
    let mut keys = data
        .db
        .get_ue_collaterals(params.subnet_id)
        .map_err(RpcError::DbError)?
        .into_iter()
        .map(|r| EotsKeyEntry {
            pubkey: r.pubkey,
            pk_eots: r.pk_eots,
        })
        .collect::<Vec<_>>();
    keys.sort_by_key(|k| k.pubkey);
    keys.dedup_by_key(|k| k.pubkey);
    Ok(keys)
}

#[derive(Serialize, Deserialize, Debug)]
pub struct GetEotsCommitmentsParams {
    pub subnet_id: SubnetId,
    pub pk_eots: bitcoin::XOnlyPublicKey,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct EotsCommitmentEntry {
    pub start: u64,
    pub count: u32,
    pub root: String,
    /// The Bitcoin block that holds the transaction that carried it
    pub block_height: u64,
}

/// `geteotscommitments`: every EOTS nonce commitment the monitor recorded for an EOTS key.
pub async fn get_eots_commitments(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetEotsCommitmentsParams>,
) -> Result<Vec<EotsCommitmentEntry>, JsonRpcError> {
    Ok(data
        .db
        .get_eots_commitments(params.subnet_id, &params.pk_eots)
        .map_err(RpcError::DbError)?
        .iter()
        .map(EotsCommitmentEntry::from)
        .collect())
}

impl From<&db::EotsCommitmentRecord> for EotsCommitmentEntry {
    fn from(r: &db::EotsCommitmentRecord) -> Self {
        Self {
            start: r.commitment.start,
            count: r.commitment.count,
            root: hex::encode(r.commitment.root),
            block_height: r.block_height,
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct GetEotsRecordsParams {
    pub subnet_id: SubnetId,
    /// The Bitcoin height up to which the caller holds the records; without it, none
    #[serde(default)]
    pub after_block_height: Option<u64>,
    /// With it, the answer at this Bitcoin height
    #[serde(default)]
    pub max_block_height: Option<u64>,
}

/// An EOTS key with its commitments recorded in the asked range of Bitcoin heights
#[derive(Serialize, Deserialize, Debug)]
pub struct EotsKeyRecords {
    pub pubkey: bitcoin::XOnlyPublicKey,
    pub pk_eots: bitcoin::XOnlyPublicKey,
    pub commitments: Vec<EotsCommitmentEntry>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct GetEotsRecordsResponse {
    /// The Bitcoin height of the answer
    pub block_height: u64,
    pub eots_keys: Vec<EotsKeyRecords>,
    pub checkpoint: Option<db::SubnetCheckpoint>,
}

/// `geteotsrecords`: from one state of the monitor, the EOTS keys and EOTS nonce commitments
/// recorded in Bitcoin blocks above `after_block_height`, and the latest checkpoint, at
/// `max_block_height` or at the last processed Bitcoin height.
pub async fn get_eots_records(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetEotsRecordsParams>,
) -> Result<GetEotsRecordsResponse, JsonRpcError> {
    debug!(
        "geteotsrecords: {} after_block_height={:?} max_block_height={:?}",
        params.subnet_id, params.after_block_height, params.max_block_height
    );
    Ok(eots_records_at(
        &data.db,
        params.subnet_id,
        params.after_block_height,
        params.max_block_height,
    )?)
}

/// The answer of `geteotsrecords`. A Bitcoin height the monitor has not processed is refused
/// with `RpcError::MonitorBehind`, also before the monitor holds a state of the subnet.
pub fn eots_records_at(
    db: &db::HeedDb,
    subnet_id: SubnetId,
    after_block_height: Option<u64>,
    max_block_height: Option<u64>,
) -> Result<GetEotsRecordsResponse, RpcError> {
    let (processed, records) = db
        .get_eots_records(subnet_id, after_block_height, max_block_height)
        .map_err(|e| {
            error!("Error getting EOTS records from Db: {}", e);
            RpcError::DbError(e)
        })?;
    if let Some(requested) = max_block_height.filter(|h| *h > processed) {
        warn!(
            "geteotsrecords: {} asks for Bitcoin height {requested}, monitor at {processed}",
            subnet_id
        );
        return Err(RpcError::MonitorBehind {
            requested,
            processed,
        });
    }
    let records = records
        .ok_or_else(|| RpcError::InvalidParams(format!("Subnet {} not found.", subnet_id)))?;
    Ok(GetEotsRecordsResponse {
        block_height: records.block_height,
        eots_keys: records
            .keys
            .iter()
            .map(|(pubkey, pk_eots, commitments)| EotsKeyRecords {
                pubkey: *pubkey,
                pk_eots: *pk_eots,
                commitments: commitments.iter().map(EotsCommitmentEntry::from).collect(),
            })
            .collect(),
        checkpoint: records.checkpoint,
    })
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SignEotsVoteParams {
    pub subnet_id: SubnetId,
    pub height: u64,
    /// The subnet block hash, hex
    pub block_hash: String,
}

/// An EOTS vote with its proof, hex-encoded
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct EotsVoteJson {
    pub pk_eots: String,
    pub height: u64,
    pub block_hash: String,
    pub signature: String,
    pub start: u64,
    pub proof: Vec<String>,
}

impl From<&eots::EotsVote> for EotsVoteJson {
    fn from(vote: &eots::EotsVote) -> Self {
        Self {
            pk_eots: hex::encode(vote.pk_eots),
            height: vote.height,
            block_hash: hex::encode(vote.block_hash),
            signature: hex::encode(eots::signature_to_bytes(&vote.signature)),
            start: vote.start,
            proof: vote.proof.iter().map(hex::encode).collect(),
        }
    }
}

fn hex32(what: &str, value: &str) -> Result<[u8; 32], JsonRpcError> {
    hex::decode(value)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or_else(|| RpcError::InvalidParams(format!("{what} must be 32 bytes in hex")).into())
}

fn refuse_checkpointed_height(
    latest: Option<&db::SubnetCheckpoint>,
    height: u64,
) -> Result<(), String> {
    match latest {
        Some(checkpoint) if height <= checkpoint.checkpoint_height => Err(format!(
            "height {height} is at or below the latest checkpointed height {}",
            checkpoint.checkpoint_height
        )),
        _ => Ok(()),
    }
}

/// `signeotsvote`: this validator's EOTS vote for a subnet block, or the vote it already signed
/// at that height. A different subnet block at a signed height is refused.
pub async fn sign_eots_vote(
    data: Data<Arc<ServerData>>,
    Params(params): Params<SignEotsVoteParams>,
) -> Result<EotsVoteJson, JsonRpcError> {
    run_blocking(&data, move |data| sign_eots_vote_blocking(data, params)).await
}

fn sign_eots_vote_blocking(
    data: &ServerData,
    params: SignEotsVoteParams,
) -> Result<EotsVoteJson, JsonRpcError> {
    let signer = data
        .eots_keys
        .signer_of(params.subnet_id)
        .map_err(|e| RpcError::InternalError(e.to_string()))?;
    let block_hash = hex32("block_hash", &params.block_hash)?;
    let mut signer = signer.lock().expect("EOTS signer lock");
    let already_signed = signer
        .signed(params.subnet_id, params.height)
        .map_err(|e| RpcError::InternalError(e.to_string()))?;
    if already_signed.is_none() {
        let latest = latest_checkpoint_at(&data.db, params.subnet_id, None, None)?;
        refuse_checkpointed_height(latest.as_ref(), params.height).map_err(|e| {
            error!("signeotsvote refused at height {}: {e}", params.height);
            JsonRpcError::from(RpcError::InvalidParams(e))
        })?;
        if let Some(checkpoint) = latest {
            signer
                .delete_up_to(params.subnet_id, checkpoint.checkpoint_height)
                .map_err(|e| RpcError::InternalError(e.to_string()))?;
        }
    }
    let commitments = data
        .db
        .get_eots_commitments(params.subnet_id, &signer.pk_eots())
        .map_err(RpcError::DbError)?
        .into_iter()
        .map(|r| r.commitment)
        .collect::<Vec<_>>();
    let vote = signer
        .sign(params.subnet_id, &commitments, params.height, &block_hash)
        .map_err(|e| {
            error!("signeotsvote refused at height {}: {e}", params.height);
            JsonRpcError::from(RpcError::InvalidParams(e.to_string()))
        })?;
    Ok(EotsVoteJson::from(&vote))
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SignSlashParams {
    pub subnet_id: SubnetId,
    pub txid: bitcoin::Txid,
    pub vout: u32,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SignSlashResponse {
    /// This validator's index in the configuration the output names
    pub index: u16,
    /// The pre-signature, hex
    pub signature: String,
}

/// `signslash`: this validator's pre-signature of the slash transaction of a collateral.
pub async fn sign_slash(
    data: Data<Arc<ServerData>>,
    Params(params): Params<SignSlashParams>,
) -> Result<SignSlashResponse, JsonRpcError> {
    let (_, validator_sk) = validator_key(&data, params.subnet_id)?;
    let outpoint = bitcoin::OutPoint::new(params.txid, params.vout);
    let record = data
        .db
        .get_ue_collaterals(params.subnet_id)
        .map_err(RpcError::DbError)?
        .into_iter()
        .find(|r| r.outpoint == outpoint)
        .ok_or_else(|| {
            RpcError::InvalidParams(format!(
                "{outpoint} is not a collateral of subnet {}",
                params.subnet_id
            ))
        })?;
    let txn = data.db.read_txn().map_err(RpcError::DbError)?;
    let script = collateral::collateral_script_of(&*data.db, &txn, &record)
        .map_err(|e| RpcError::InternalError(e.to_string()))?;
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let (index, signature) = crate::slash::sign_slash(
        &secp,
        &script,
        outpoint,
        record.value,
        &validator_sk.keypair(&secp),
    )
    .map_err(|e| RpcError::InvalidParams(e.to_string()))?;
    Ok(SignSlashResponse {
        index,
        signature: hex::encode(eots::signature_to_bytes(&signature)),
    })
}

/// A collateral output that is not slashable yet, with the configuration its script names.
#[derive(Serialize, Deserialize, Debug)]
pub struct UnslashableOutput {
    pub txid: bitcoin::Txid,
    pub vout: u32,
    pub pubkey: bitcoin::XOnlyPublicKey,
    /// The join (reveal) transaction of the collateral
    pub join_txid: bitcoin::Txid,
    /// The Bitcoin block of the join
    pub block_height: u64,
    pub committee_number: u64,
    pub threshold: multisig::Power,
    /// The keys of the named configuration in ascending order, with their powers
    pub keys: Vec<(bitcoin::XOnlyPublicKey, multisig::Power)>,
    /// Whether the validator key held for the subnet is one of them
    pub signer: bool,
}

/// `getunslashableoutputs`: the unspent collateral outputs of a subnet that the monitor has
/// not recorded as slashable, oldest first.
pub async fn get_unslashable_outputs(
    data: Data<Arc<ServerData>>,
    Params(params): Params<GetSubnetParams>,
) -> Result<Vec<UnslashableOutput>, JsonRpcError> {
    let validator = data
        .validator_keys
        .of_subnet(params.subnet_id)
        .ok()
        .map(|(k, _)| k);
    let mut outputs = Vec::new();
    let records = data
        .db
        .get_ue_collaterals(params.subnet_id)
        .map_err(RpcError::DbError)?;
    for record in records {
        if record.spent.is_some()
            || data
                .db
                .get_slash_presigs(params.subnet_id, &record.outpoint)
                .map_err(RpcError::DbError)?
                .is_some()
        {
            continue;
        }
        let configuration = {
            let txn = data.db.read_txn().map_err(RpcError::DbError)?;
            collateral::configuration_by_number(
                &*data.db,
                &txn,
                params.subnet_id,
                record.committee_number,
            )
            .map_err(|e| RpcError::InternalError(e.to_string()))?
            .ok_or_else(|| {
                RpcError::InternalError(format!("No committee {}", record.committee_number))
            })?
        };
        let keys = configuration.sorted_keys();
        outputs.push(UnslashableOutput {
            txid: record.outpoint.txid,
            vout: record.outpoint.vout,
            pubkey: record.pubkey,
            join_txid: record.join_txid,
            block_height: record.accepted_height,
            committee_number: record.committee_number,
            threshold: configuration.threshold,
            signer: validator.is_some_and(|v| keys.iter().any(|(k, _)| *k == v)),
            keys,
        });
    }
    outputs.sort_by_key(|o| (o.block_height, o.txid, o.vout));
    Ok(outputs)
}

/// The posted slash pre-signature entries a checkpoint carries: invalid signatures are dropped,
/// an entry is kept only when the valid ones reach the threshold, with the valid ones in ascending
/// order of index until their powers reach it. An entry of an output accepted above Bitcoin
/// height `parent_finality_height` is left out.
pub(crate) fn carried_slash_entries<D: DatabaseCore>(
    db: &D,
    txn: &heed::RoTxn,
    subnet_id: SubnetId,
    posted: &[crate::slash::PostedSlashSignatures],
    parent_finality_height: u64,
) -> Vec<crate::slash::SlashSignatureEntry> {
    let mut entries = Vec::new();
    for entry in posted {
        let (checked, unresolved) =
            match ipc_lib::check_posted_slash_signatures(db, txn, subnet_id, entry) {
                Ok(checked) => checked,
                Err(e) => {
                    warn!("Slash pre-signatures of {} left out: {e}", entry.outpoint());
                    continue;
                }
            };
        if unresolved > 0 {
            warn!(
                "{unresolved} slash pre-signatures of {} verify for no key of its configuration without an earlier signature, left out",
                entry.outpoint()
            );
        }
        if !checked.reaches_threshold() || checked.record.accepted_height > parent_finality_height {
            continue;
        }
        entries.push((
            checked.record.accepted_height,
            crate::slash::SlashSignatureEntry::new(
                entry.outpoint(),
                checked.signatures_to_threshold(),
            ),
        ));
    }
    entries.sort_by_key(|(height, e)| (*height, e.txid, e.vout));
    entries.into_iter().map(|(_, e)| e).collect()
}

/// Keeps the longest prefix of the slash pre-signature entries whose batch transfer reveal is
/// a standard transaction, by binary search.
fn fit_slash_entries(msg: &mut IpcCheckpointSubnetMsg) -> Result<(), IpcLibError> {
    let max = bitcoin::Weight::from_wu(u64::from(bitcoin::policy::MAX_STANDARD_TX_WEIGHT));
    let entries = std::mem::take(&mut msg.slash_signatures);
    let (mut fits, mut high) = (0, entries.len());
    while fits < high {
        let mid = (fits + high).div_ceil(2);
        msg.slash_signatures = entries[..mid].to_vec();
        if msg.batch_transfer_reveal_weight()? <= max {
            fits = mid;
        } else {
            high = mid - 1;
        }
    }
    msg.slash_signatures = entries[..fits].to_vec();
    Ok(())
}

pub fn make_rpc_server(server_data: Arc<ServerData>) -> RpcServer {
    let server = jsonrpc_v2::Server::new()
        .with_data(Data::new(server_data))
        // btc info
        .with_method("getblockhash", get_block_hash)
        .with_method("getblockcount", get_block_count)
        .with_method("getconfirmedcount", get_confirmed_block_height)
        .with_method("getfeeestimate", get_fee_estimate)
        // subnet
        .with_method("createsubnet", create_subnet)
        .with_method("joinsubnet", join_subnet)
        .with_method("getsubnet", get_subnet)
        .with_method("getsubnetbalance", get_subnet_balance)
        .with_method("getgenesisinfo", get_genesis_info)
        .with_method("fundsubnet", fund_subnet)
        .with_method("killsubnet", kill_subnet)
        // rootnet messages
        .with_method("getrootnetmessages", get_rootnet_messages)
        // token balance
        .with_method("gettokenbalance", get_token_balance)
        // checkpoints
        .with_method("gencheckpointpsbt", gen_checkpoint_psbt)
        .with_method("finalizecheckpointpsbt", finalize_checkpoint_psbt)
        .with_method("getsubnetcheckpoint", get_subnet_checkpoint)
        .with_method(
            "getcheckpointsmissingbatchtransfer",
            get_checkpoints_missing_batch_transfer,
        )
        // stake changes
        .with_method("stakecollateral", stake_collateral)
        .with_method("unstakecollateral", unstake_collateral)
        .with_method("unstakeue", unstake_ue)
        .with_method("importvalidatorkey", import_validator_key)
        .with_method("importeotskey", import_eots_key)
        .with_method("geteotskeys", get_eots_keys)
        .with_method("geteotscommitments", get_eots_commitments)
        .with_method("geteotsrecords", get_eots_records)
        .with_method("signeotsvote", sign_eots_vote)
        .with_method("signslash", sign_slash)
        .with_method("getunslashableoutputs", get_unslashable_outputs)
        .with_method("getstakechanges", get_stake_changes)
        // kill requests
        .with_method("getkillrequests", get_kill_requests);

    #[cfg(feature = "emission_chain")]
    let server = server.with_method("getrewardedcollaterals", get_rewarded_collaterals);

    #[cfg(feature = "dev")]
    // dev methods
    let server = server
        .with_method("dev_multisignpsbt", dev_multisign_psbt)
        .with_method("dev_killsubnet", dev_kill_subnet)
        .with_method("dev_gencheckpointpsbt", dev_gen_checkpoint_psbt);

    server.finish()
}

#[cfg(test)]
mod tests;
