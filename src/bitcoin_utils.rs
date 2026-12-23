use std::vec;

use log::{debug, error, trace};
use num_bigint::BigUint;
use num_traits::ops::bytes::ToBytes;
use thiserror::Error;

use bitcoin::{
    blockdata::{
        locktime::absolute::LockTime,
        script::{self, Builder},
        transaction::{self, OutPoint, Sequence, Transaction, TxIn, TxOut},
        witness::Witness,
    },
    hashes::Hash,
    key::UntweakedPublicKey,
    opcodes::{
        all::{OP_DROP, OP_PUSHNUM_1, OP_PUSHNUM_NEG1},
        Class, ClassifyContext, Opcode, OP_TRUE,
    },
    script::{Instruction, PushBytes},
    secp256k1::Secp256k1,
    taproot::{LeafVersion, TaprootBuilder},
    Address, Amount, Block, BlockHash, FeeRate, ScriptBuf, Txid, Weight, XOnlyPublicKey,
};

use bitcoincore_rpc::json::EstimateMode;
use bitcoincore_rpc::{Auth, Client, RawTx, RpcApi};

use crate::{network, HIGH_FEE, HIGH_FEE_RATE, WATCHONLY_WALLET_SUFFIX};

/// How long to wait between retries when bitcoind reports the wallet is mid-load.
const WALLET_LOAD_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
/// Maximum number of `load_wallet` attempts before giving up. 20 × 500 ms = 10 s,
const WALLET_LOAD_MAX_RETRIES: u32 = 20;

//
// BitcoinCore RPC
//

/// Checks that the Bitcoin L1 node runs on the deployment's network, has finished its
/// initial block download and keeps the transaction index. The error names the failed check.
pub fn check_node(rpc: &Client) -> Result<(), String> {
    let info = rpc
        .get_blockchain_info()
        .map_err(|e| format!("Bitcoin L1 node check failed: getblockchaininfo: {e}"))?;
    if info.chain != network() {
        return Err(format!(
            "Bitcoin L1 node check failed: the node runs on {}, the deployment's network is {}",
            info.chain,
            network()
        ));
    }
    if info.initial_block_download {
        return Err(
            "Bitcoin L1 node check failed: the node has not finished its initial block download"
                .to_string(),
        );
    }
    let index = rpc
        .get_index_info()
        .map_err(|e| format!("Bitcoin L1 node check failed: getindexinfo: {e}"))?;
    if index.txindex.is_none() {
        return Err(
            "Bitcoin L1 node check failed: the node keeps no transaction index".to_string(),
        );
    }
    Ok(())
}

pub fn make_rpc_client_from_env() -> Client {
    let rpc_user = std::env::var("RPC_USER").expect("RPC_USER env var not defined");
    let rpc_pass = std::env::var("RPC_PASS").expect("RPC_PASS env var not defined");
    let rpc_url = std::env::var("RPC_URL").expect("RPC_URL env var not defined");
    let wallet_name = std::env::var("WALLET_NAME").expect("WALLET_NAME env var not defined");

    let rpc = match init_rpc_client(rpc_user, rpc_pass, rpc_url, wallet_name.clone()) {
        Ok(rpc) => rpc,
        Err(e) => {
            panic!("Error making bitcoincore rpc client: {}", e);
        }
    };
    // The wallet named by WALLET_NAME is provisioned externally before the
    // monitor/provider start (by the deployment's bitcoin setup); we only load
    // it here. A wallet that won't load breaks every later RPC, so fail loud.
    load_wallet(&rpc, &wallet_name)
        .unwrap_or_else(|e| panic!("Error loading wallet {}: {}", wallet_name, e));
    rpc
}

pub fn make_watchonly_rpc_client_from_env() -> Client {
    let rpc_user = std::env::var("RPC_USER").expect("RPC_USER env var not defined");
    let rpc_pass = std::env::var("RPC_PASS").expect("RPC_PASS env var not defined");
    let rpc_url = std::env::var("RPC_URL").expect("RPC_URL env var not defined");
    let user_wallet_name = std::env::var("WALLET_NAME").expect("WALLET_NAME env var not defined");
    let wallet_name = format!("{}{}", user_wallet_name, WATCHONLY_WALLET_SUFFIX);

    let rpc = match init_rpc_client(rpc_user, rpc_pass, rpc_url, wallet_name.clone()) {
        Ok(rpc) => rpc,
        Err(e) => {
            panic!("Error making bitcoincore rpc client: {}", e);
        }
    };

    create_or_load_wallet(&rpc, &wallet_name, true)
        .unwrap_or_else(|_| panic!("Error creating {}", wallet_name));

    rpc
}

pub fn init_rpc_client(
    rpc_user: String,
    rpc_pass: String,
    rpc_url: String,
    wallet_name: String,
) -> Result<Client, BitcoinUtilsError> {
    // Append the wallet name into the URL.
    // Ensure there is no trailing slash, then add "/wallet/<wallet_name>".
    let full_url = format!("{}/wallet/{}", rpc_url.trim_end_matches('/'), wallet_name);
    let rpc = Client::new(&full_url, Auth::UserPass(rpc_user, rpc_pass))?;
    Ok(rpc)
}

/// Fetches blocks for the inclusive height range `[start, end]` in two batched
/// round-trips (hashes, then verbosity-0 blocks) rather than two per block,
/// returned in ascending-height order with their hash. `client` is a node-level
/// JSON-RPC client, e.g. `bitcoincore_rpc::Client::get_jsonrpc_client`.
pub fn fetch_blocks_batched(
    client: &bitcoincore_rpc::jsonrpc::Client,
    start: u64,
    end: u64,
) -> Result<Vec<(BlockHash, Block)>, bitcoincore_rpc::Error> {
    use bitcoincore_rpc::jsonrpc;
    use bitcoincore_rpc::Error;

    // 1) Resolve every height in the window to a hash in a single batched request.
    let hash_params: Vec<_> = (start..=end).map(|h| jsonrpc::arg([h])).collect();
    let hash_reqs: Vec<_> = hash_params
        .iter()
        .map(|p| client.build_request("getblockhash", Some(&**p)))
        .collect();
    let hashes: Vec<BlockHash> = client
        .send_batch(&hash_reqs)?
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            r.ok_or_else(|| {
                Error::ReturnedError(format!(
                    "missing getblockhash response for height {}",
                    start + i as u64
                ))
            })?
            .result::<BlockHash>()
            .map_err(Error::from)
        })
        .collect::<Result<_, _>>()?;

    // 2) Fetch each block as raw hex (verbosity 0) in a single batched request.
    let block_params: Vec<_> = hashes.iter().map(|h| jsonrpc::arg((h, 0))).collect();
    let block_reqs: Vec<_> = block_params
        .iter()
        .map(|p| client.build_request("getblock", Some(&**p)))
        .collect();
    let block_resps = client.send_batch(&block_reqs)?;

    let mut blocks = Vec::with_capacity(hashes.len());
    for (i, r) in block_resps.into_iter().enumerate() {
        let hex = r
            .ok_or_else(|| {
                Error::ReturnedError(format!("missing getblock response for {}", hashes[i]))
            })?
            .result::<String>()?;
        let block: Block = bitcoin::consensus::encode::deserialize_hex(&hex)?;
        blocks.push((hashes[i], block));
    }

    Ok(blocks)
}

/// Returns a provably unspendable internal key
pub fn unspenable_internal_key() -> XOnlyPublicKey {
    // the Gx of SECP, incremented till a valid x is found
    // See
    // https://github.com/bitcoin/bips/blob/master/bip-0341.mediawiki#constructing-and-spending-taproot-outputs,
    // bullet 3, for a proper way to choose such a key
    let nothing_up_my_sleeve_key = [
        0x79, 0xBE, 0x66, 0x7E, 0xF9, 0xDC, 0xBB, 0xAC, 0x55, 0xA0, 0x62, 0x95, 0xCE, 0x87, 0x0B,
        0x07, 0x02, 0x9B, 0xFC, 0xDB, 0x2D, 0xCE, 0x28, 0xD9, 0x59, 0xF2, 0x81, 0x5B, 0x16, 0xF8,
        0x17, 0x99,
    ];
    let mut int_key = BigUint::from_bytes_be(&nothing_up_my_sleeve_key);
    while UntweakedPublicKey::from_slice(&int_key.to_be_bytes()).is_err() {
        int_key += 1u32;
    }
    UntweakedPublicKey::from_slice(&int_key.to_be_bytes())
        .expect("Should not error creating an unspendable key")
}

/// An entry of `testmempoolaccept`, `allowed` is absent for a transaction not validated after a failure
#[derive(Debug, serde::Deserialize)]
struct MempoolAcceptEntry {
    txid: String,
    allowed: Option<bool>,
    #[serde(rename = "reject-reason")]
    reject_reason: Option<String>,
    #[serde(rename = "package-error")]
    package_error: Option<String>,
}

/// Why the transactions of `entries` are not accepted, `None` if all of them are.
fn mempool_rejection(entries: &[MempoolAcceptEntry]) -> Option<String> {
    if !entries.is_empty() && entries.iter().all(|e| e.allowed == Some(true)) {
        return None;
    }
    let mut reasons: Vec<String> = entries
        .iter()
        .find_map(|e| e.package_error.as_ref())
        .map(|pe| format!("package error {pe}"))
        .into_iter()
        .collect();
    for e in entries {
        match e.allowed {
            Some(true) => {}
            Some(false) => reasons.push(format!(
                "txid={} {}",
                e.txid,
                e.reject_reason
                    .as_deref()
                    .unwrap_or("rejected without a reason")
            )),
            None => reasons.push(format!("txid={} not validated", e.txid)),
        }
    }
    if reasons.is_empty() {
        reasons.push("empty testmempoolaccept result".to_string());
    }
    Some(reasons.join(", "))
}

/// Tests `txs` for mempool acceptance, as one package (parents first) when there are several,
/// and if all are accepted sends them to the mempool in order. The error names the node's
/// reject reason.
pub fn submit_to_mempool(
    rpc: &Client,
    txs: Vec<transaction::Transaction>,
) -> Result<(), BitcoinUtilsError> {
    let hexes: Vec<String> = txs.iter().map(|tx| tx.raw_hex()).collect();
    // A raw call: bitcoincore-rpc 0.19 requires `allowed` in every entry
    let entries: Vec<MempoolAcceptEntry> = rpc
        .call("testmempoolaccept", &[serde_json::json!(hexes)])
        .map_err(|e| {
            error!("Error testing mempool acceptance: {}", e);
            for (i, hex) in hexes.iter().enumerate() {
                error!("TX_{}: {}", i, hex);
            }
            BitcoinUtilsError::MempoolAcceptanceFailed(e.to_string())
        })?;

    if let Some(reason) = mempool_rejection(&entries) {
        error!("Rejected by mempool: {}", reason);
        return Err(BitcoinUtilsError::MempoolAcceptanceFailed(reason));
    }

    for tx in txs {
        let txid = rpc.send_raw_transaction(tx.raw_hex())?;
        debug!("Transaction sent to mempool: {}", txid);
    }

    Ok(())
}

/// Sends `tx` to the mempool on its own. Returns `false` when the node already holds `tx`, also
/// when another copy of `tx` reaches the node during the call, and `true` when `tx` is sent now.
/// The error names the transaction that spent an input of `tx` when the mempool holds it, else
/// the spent input.
pub fn submit_transaction(rpc: &Client, tx: &Transaction) -> Result<bool, BitcoinUtilsError> {
    let txid = tx.compute_txid();
    if node_holds(rpc, &txid)? {
        return Ok(false);
    }
    let error = match test_and_send(rpc, tx) {
        Ok(()) => return Ok(true),
        Err(e) => e,
    };
    if node_holds(rpc, &txid)? {
        return Ok(false);
    }
    match error {
        BitcoinUtilsError::MempoolAcceptanceFailed(reason) => {
            Err(spent_input(rpc, tx)?.unwrap_or(BitcoinUtilsError::MempoolAcceptanceFailed(reason)))
        }
        e => Err(e),
    }
}

/// Whether the node holds `txid`, in its mempool or in a Bitcoin block of the active chain.
fn node_holds(rpc: &Client, txid: &Txid) -> Result<bool, BitcoinUtilsError> {
    let args = [serde_json::json!(txid), serde_json::json!(true)];
    match rpc.call::<serde_json::Value>("getrawtransaction", &args) {
        // No Bitcoin block: in the mempool. 0 confirmations: in a stale Bitcoin block.
        Ok(tx) => Ok(tx["blockhash"].is_null() || tx["confirmations"].as_u64() >= Some(1)),
        // -5: no such transaction
        Err(bitcoincore_rpc::Error::JsonRpc(bitcoincore_rpc::jsonrpc::Error::Rpc(e)))
            if e.code == -5 =>
        {
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

/// Tests `tx` for mempool acceptance and sends it. A rejection is `MempoolAcceptanceFailed`.
fn test_and_send(rpc: &Client, tx: &Transaction) -> Result<(), BitcoinUtilsError> {
    // A raw call: bitcoincore-rpc 0.19 requires `allowed` in every entry
    let entries: Vec<MempoolAcceptEntry> =
        rpc.call("testmempoolaccept", &[serde_json::json!([tx.raw_hex()])])?;
    if let Some(reason) = mempool_rejection(&entries) {
        return Err(BitcoinUtilsError::MempoolAcceptanceFailed(reason));
    }
    rpc.send_raw_transaction(tx.raw_hex())?;
    Ok(())
}

/// The error for the first input of `tx` that another transaction spent, `None` if no spending is
/// established: no mempool transaction spends an input, and no input of a transaction the node
/// holds is spent.
fn spent_input(
    rpc: &Client,
    tx: &Transaction,
) -> Result<Option<BitcoinUtilsError>, BitcoinUtilsError> {
    let outpoints: Vec<serde_json::Value> = tx
        .input
        .iter()
        .map(
            |i| serde_json::json!({"txid": i.previous_output.txid, "vout": i.previous_output.vout}),
        )
        .collect();
    let spends: Vec<serde_json::Value> =
        rpc.call("gettxspendingprevout", &[serde_json::json!(outpoints)])?;
    for (input, spend) in tx.input.iter().zip(&spends) {
        if let Some(spender) = spend.get("spendingtxid").and_then(|s| s.as_str()) {
            return Ok(Some(BitcoinUtilsError::InputSpent(format!(
                "{} by transaction {spender}",
                input.previous_output
            ))));
        }
    }
    for input in &tx.input {
        let outpoint = input.previous_output;
        if node_holds(rpc, &outpoint.txid)?
            && rpc
                .get_tx_out(&outpoint.txid, outpoint.vout, Some(true))?
                .is_none()
        {
            return Ok(Some(BitcoinUtilsError::InputSpent(outpoint.to_string())));
        }
    }
    Ok(None)
}

/// The data leaf script of `data`: each 520-byte chunk as a minimal push followed by
/// `OP_DROP`, then `OP_TRUE`.
pub fn make_push_data_script(data: &[u8]) -> ScriptBuf {
    let mut builder = Builder::new();
    for chunk in data.chunks(DATA_CHUNK_SIZE) {
        builder = match chunk {
            [b @ 1..=16] => builder.push_opcode(Opcode::from(OP_PUSHNUM_1.to_u8() + b - 1)),
            [0x81] => builder.push_opcode(OP_PUSHNUM_NEG1),
            _ => builder.push_slice(convert_bytes_to_push_bytes(chunk)),
        };
        builder = builder.push_opcode(OP_DROP);
    }
    builder.push_opcode(OP_TRUE).into_script()
}

/// The largest push Bitcoin script allows
const DATA_CHUNK_SIZE: usize = 520;

/// Makes a simple OP_RETURN script
pub fn make_op_return_script<T: AsRef<PushBytes>>(data: T) -> ScriptBuf {
    Builder::new()
        .push_opcode(bitcoin::opcodes::all::OP_RETURN)
        .push_slice(data)
        .into_script()
}

/// The data of `script` if it is `OP_RETURN` followed by one minimal push and nothing else.
pub fn op_return_data(script: &bitcoin::Script) -> Option<&[u8]> {
    let mut instructions = script.instructions_minimal();
    match (
        instructions.next(),
        instructions.next(),
        instructions.next(),
    ) {
        (Some(Ok(Instruction::Op(op))), Some(Ok(Instruction::PushBytes(data))), None)
            if op == bitcoin::opcodes::all::OP_RETURN =>
        {
            Some(data.as_bytes())
        }
        _ => None,
    }
}

/// The data of the OP_RETURN output of a message: `op_return_data` of its script, if its value
/// is 0 or `burns_value` holds for the data.
pub fn message_op_return_data(
    output: &bitcoin::TxOut,
    burns_value: impl FnOnce(&[u8]) -> bool,
) -> Option<&[u8]> {
    let data = op_return_data(&output.script_pubkey)?;
    (output.value == bitcoin::Amount::ZERO || burns_value(data)).then_some(data)
}

/// Creates and submits two transactions to the Bitcoin network:
/// 1. A commit transaction that sends funds to a taproot script containing the data
/// 2. A reveal transaction that spends the taproot script by revealing its script path data
///
/// The commit transaction contains a taproot output that can only be spent by revealing the
/// data in the script path. This is enforced by using an unspendable internal key.
///
/// The reveal transaction spends this output by providing:
/// - The script containing the data (as a series of push operations)
/// - The control block proving this script was committed to
///
/// The commit transaction is funded and signed using the RPC wallet. It has enough value
/// to cover for commit and reveal tx fees.
/// The reveal transaction spends to the specified final address.
/// `extra_commit_output`, if given, becomes output 1 of the commit transaction, before
/// the wallet's change.
/// Both transactions have nLockTime `tip` and nSequence `0xfffffffe` on every input, and fee rate
/// `fee_rate`. Returns them with the fee of both.
#[allow(clippy::too_many_arguments)]
pub fn create_commit_reveal_txs(
    rpc: &Client,
    secp: &Secp256k1<bitcoin::secp256k1::All>,
    final_address: &Address,
    data: &[u8],
    amount_to_send: Option<Amount>,
    extra_commit_output: Option<TxOut>,
    tip: u64,
    fee_rate: FeeRate,
) -> Result<(Transaction, Transaction, Amount), BitcoinUtilsError> {
    trace!(
        "Creating commit-reveal tx for address={}, data={:02x?}",
        &final_address,
        &data
    );

    // construct the script that will contain the data
    let commit_script = make_push_data_script(data);

    // this transaction can only be spent through the script path
    let unspendable_pubkey = unspenable_internal_key();

    let amount_to_send = amount_to_send.unwrap_or(Amount::ZERO);

    let builder = TaprootBuilder::new().add_leaf(0, commit_script.clone())?;
    let commit_spend_info = builder
        .finalize(secp, unspendable_pubkey)
        .map_err(|_| BitcoinUtilsError::TaprootBuilderNotFinalizable)?;

    let commit_script_pubkey = script::ScriptBuf::new_p2tr(
        secp,
        commit_spend_info.internal_key(),
        commit_spend_info.merkle_root(),
    );

    // Both outputs must clear the node's default dust limit, whatever the current fee rate
    let commit_output_value = commit_script_pubkey
        .minimal_non_dust_custom(fee_rate)
        .max(commit_script_pubkey.minimal_non_dust())
        .max(final_address.script_pubkey().minimal_non_dust())
        .max(amount_to_send);

    let mut commit_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        // This will be filled by the wallet afterwards
        input: Vec::with_capacity(0),
        output: vec![TxOut {
            // This will be increased by the value needed for the reveal tx fee
            value: commit_output_value,
            script_pubkey: commit_script_pubkey.clone(),
        }],
    };
    if let Some(extra) = extra_commit_output {
        commit_tx.output.push(extra);
    }

    //
    // Building reveal tx
    //

    let control_block = commit_spend_info
        .control_block(&(commit_script.clone(), LeafVersion::TapScript))
        .ok_or(BitcoinUtilsError::CannotConstructControlBlock)?;

    let mut reveal_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                // This will be replaced by the commit txid after
                // signing with wallet
                txid: bitcoin::Txid::all_zeros(),
                vout: 0,
            },
            witness: Witness::from_slice(&[
                // First witness, the commit script
                commit_script.to_bytes(),
                // Second, the taproot control block
                control_block.serialize(),
            ]),
            sequence: Sequence::ENABLE_LOCKTIME_NO_RBF,
            ..Default::default()
        }],
        output: vec![TxOut {
            // Forward the value sent by the commit tx
            value: commit_output_value,
            // Send to the final address specified
            script_pubkey: final_address.script_pubkey(),
        }],
    };

    //
    // Adjust for reveal tx fee
    //

    // Get the weight of the reveal transaction
    let reveal_tx_weight = reveal_tx.weight();

    // Get the reveal transaction fee from the current fee rate
    // FeeRate x Weight = Fee
    let reveal_tx_fee =
        fee_rate
            .fee_wu(reveal_tx_weight)
            .ok_or(BitcoinUtilsError::FeeRateOverflow(
                fee_rate,
                reveal_tx_weight,
            ))?;

    trace!("Reveal TX fee: {}", reveal_tx_fee);

    // Increase the value of the commit tx to cover the reveal tx fee
    commit_tx
        .output
        .first_mut()
        .expect("Commit TX must have one output")
        .value += reveal_tx_fee;

    trace!(
        "Commit TX = {} Reveal TX = {}",
        commit_tx.raw_hex(),
        reveal_tx.raw_hex()
    );

    //
    // Fund commit tx
    //

    let (commit_tx, commit_tx_fee) = crate::wallet::fund_tx(
        rpc,
        commit_tx,
        tip,
        Sequence::ENABLE_LOCKTIME_NO_RBF,
        fee_rate,
    )?;
    reveal_tx.lock_time = commit_tx.lock_time;

    trace!("Commit TX funded: {}", commit_tx.raw_hex());

    //
    // Sign
    //

    let commit_tx = crate::wallet::sign_tx(rpc, commit_tx)?;

    trace!("Commit TX signed: {}", commit_tx.raw_hex());

    // Update the previous output of the reveal tx with the signed commit txid
    reveal_tx
        .input
        .first_mut()
        .expect("Reveal TX must have one input")
        .previous_output
        .txid = commit_tx.compute_txid();

    trace!(
        "Commit-Reveal IDs {} {}",
        commit_tx.compute_txid(),
        reveal_tx.compute_txid()
    );

    Ok((commit_tx, reveal_tx, commit_tx_fee + reveal_tx_fee))
}

/// A fee rate in BTC/kvB, rounded up to whole sat/vB.
fn sat_per_vb(per_kvb: Amount) -> u64 {
    per_kvb.to_sat().div_ceil(1000)
}

/// The Bitcoin L1 node's fee estimate for inclusion within `target` Bitcoin blocks, in sat/vB.
pub fn node_fee_estimate(
    rpc: &Client,
    target: u16,
    mode: EstimateMode,
) -> Result<Option<u64>, BitcoinUtilsError> {
    let estimate = rpc.estimate_smart_fee(target, Some(mode))?;
    Ok(estimate.fee_rate.map(sat_per_vb))
}

/// The greater of the node's minimum relay fee rate and mempool minimum fee rate, in sat/vB.
fn node_minimum_fee_rate(rpc: &Client) -> Result<u64, BitcoinUtilsError> {
    #[derive(serde::Deserialize)]
    struct MempoolInfo {
        #[serde(with = "bitcoin::amount::serde::as_btc")]
        mempoolminfee: Amount,
        #[serde(with = "bitcoin::amount::serde::as_btc")]
        minrelaytxfee: Amount,
    }
    let info: MempoolInfo = rpc.call("getmempoolinfo", &[])?;
    Ok(sat_per_vb(info.mempoolminfee.max(info.minrelaytxfee)))
}

/// `requested` if given, otherwise the node's fee estimate for `target` Bitcoin blocks, otherwise
/// `fallback`, raised to the node's minimum. A requested rate below the minimum is an error.
fn fee_rate_from(
    rpc: &Client,
    requested: Option<u64>,
    target: u16,
    mode: EstimateMode,
    fallback: Option<u64>,
) -> Result<FeeRate, BitcoinUtilsError> {
    let minimum = node_minimum_fee_rate(rpc)?;
    let rate = match requested {
        Some(rate) if rate < minimum => {
            return Err(BitcoinUtilsError::FeeRateBelowMinimum { rate, minimum })
        }
        Some(rate) => rate,
        None => node_fee_estimate(rpc, target, mode)?
            .or(fallback)
            .ok_or(BitcoinUtilsError::NoFeeRate)?
            .max(minimum),
    };
    trace!("Fee rate {rate} sat/vB (requested {requested:?}, minimum {minimum})");
    FeeRate::from_sat_per_vb(rate).ok_or(BitcoinUtilsError::FeeRateTooLarge(rate))
}

/// Fee rate of a wallet-paid transaction or an exit transaction, `requested` by its sender.
pub fn get_fee_rate(rpc: &Client, requested: Option<u64>) -> Result<FeeRate, BitcoinUtilsError> {
    fee_rate_from(
        rpc,
        requested,
        6,
        EstimateMode::Economical,
        crate::fallback_fee_rate(),
    )
}

/// The validator's fee estimate that it sends with its checkpoint signature.
pub fn checkpoint_fee_estimate(rpc: &Client) -> Result<FeeRate, BitcoinUtilsError> {
    fee_rate_from(
        rpc,
        None,
        2,
        EstimateMode::Conservative,
        crate::fallback_fee_rate(),
    )
}

/// A transaction that needs the sender's confirmation.
#[derive(Error, Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[error("needs the confirmation: fee {fee} at {fee_rate} sat/vB, {}", .conditions.join(", "))]
pub struct NeedsConfirmation {
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    pub fee: Amount,
    pub fee_rate: u64,
    pub conditions: Vec<&'static str>,
}

/// Refuses, unless `confirmed`, a `fee` at `fee_rate` above `HIGH_FEE_RATE`, above `HIGH_FEE` or
/// above 5% of the value `moved`, and a transaction that meets the other `condition`.
pub fn check_fee(
    fee_rate: FeeRate,
    fee: Amount,
    moved: Option<Amount>,
    condition: Option<&'static str>,
    confirmed: bool,
) -> Result<(), NeedsConfirmation> {
    let rate = fee_rate.to_sat_per_vb_ceil();
    let high_fee = if rate > HIGH_FEE_RATE {
        Some("fee rate above 100 sat/vB")
    } else if fee > HIGH_FEE {
        Some("fee above 0.1 BTC")
    } else if moved.is_some_and(|value| fee.to_sat() * 20 > value.to_sat()) {
        Some("fee above 5% of the value moved")
    } else {
        None
    };
    let conditions: Vec<_> = high_fee.into_iter().chain(condition).collect();
    if confirmed || conditions.is_empty() {
        return Ok(());
    }
    Err(NeedsConfirmation {
        fee,
        fee_rate: rate,
        conditions,
    })
}

pub fn create_or_load_wallet(
    rpc: &Client,
    wallet_name: &str,
    disable_private_keys: bool,
) -> Result<(), BitcoinUtilsError> {
    // Positional createwallet args up to load_on_startup (pos 7); null keeps the defaults
    // for blank/passphrase/avoid_reuse/descriptors. load_on_startup=true so a freshly
    // created wallet also survives bitcoind restarts
    let wallet = rpc.call::<bitcoincore_rpc::json::LoadWalletResult>(
        "createwallet",
        &[
            wallet_name.into(),
            disable_private_keys.into(),
            serde_json::Value::Null,
            serde_json::Value::Null,
            serde_json::Value::Null,
            serde_json::Value::Null,
            true.into(),
        ],
    );
    if wallet.is_ok() {
        let wallet_info = wallet.unwrap();
        trace!("Created wallet '{}': {:?}", wallet_name, wallet_info);
        return Ok(());
    }

    let create_err = wallet.unwrap_err();
    if !create_err.to_string().contains("already exists") {
        error!("Error creating wallet '{}': {}", wallet_name, create_err);
        return Err(BitcoinUtilsError::BitcoinRpcError(create_err));
    }

    trace!(
        "Wallet '{}' already exists. Attempting to load it.",
        wallet_name
    );
    load_wallet(rpc, wallet_name)
}

/// Load a wallet that already exists, retrying if bitcoind reports it is mid-loading.
/// bitcoind serialises wallet loads; if it is already mid-loading this wallet
/// (e.g. it auto-reloaded on startup and our call raced it), it returns -4
/// "Wallet already loading". Retry briefly before propagating — the load
/// finishes within a couple of seconds in practice.
pub fn load_wallet(rpc: &Client, wallet_name: &str) -> Result<(), BitcoinUtilsError> {
    for attempt in 1..=WALLET_LOAD_MAX_RETRIES {
        match rpc.call::<bitcoincore_rpc::json::LoadWalletResult>(
            "loadwallet",
            &[wallet_name.into(), true.into()],
        ) {
            Ok(_) => {
                break;
            }
            Err(e) => {
                let msg = e.to_string();

                if msg.contains("already loaded") {
                    break;
                }

                if attempt == WALLET_LOAD_MAX_RETRIES {
                    error!("Error loading wallet '{}': {}", wallet_name, e);
                    return Err(BitcoinUtilsError::BitcoinRpcError(e));
                }

                if msg.contains("already loading") {
                    debug!(
                        "bitcoind is mid-loading wallet '{}', retry {}/{}",
                        wallet_name, attempt, WALLET_LOAD_MAX_RETRIES,
                    );
                }
                std::thread::sleep(WALLET_LOAD_RETRY_DELAY);
            }
        }
    }
    trace!("Loaded wallet '{}'", wallet_name);
    Ok(())
}

pub fn convert_bytes_to_push_bytes(data: &[u8]) -> &PushBytes {
    unsafe { &*(data as *const [u8] as *const PushBytes) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevealInput<'a> {
    pub leaf: &'a [u8],
    pub control_block: &'a [u8],
    pub data: Vec<u8>,
}

/// The leaf and control block of a script-path spend (after an optional annex), else `None`
pub fn script_path_leaf(input: &TxIn) -> Option<(&[u8], &[u8])> {
    let witness: Vec<&[u8]> = input.witness.iter().collect();
    let annex = witness.len() >= 2 && witness[witness.len() - 1].first() == Some(&0x50);
    match &witness[..witness.len() - usize::from(annex)] {
        [.., leaf, control_block] => Some((leaf, control_block)),
        _ => None,
    }
}

impl RevealInput<'_> {
    /// A 33-byte control block (a single leaf) and a leaf that is the data leaf script of its data
    pub fn check_exact(&self) -> Result<(), BitcoinUtilsError> {
        if self.control_block.len() != 33 {
            return Err(BitcoinUtilsError::NotASingleLeaf);
        }
        if self.leaf != make_push_data_script(&self.data).as_bytes() {
            return Err(BitcoinUtilsError::NotTheDataScript);
        }
        Ok(())
    }
}

/// `None` when the input is not a script-path spend or its leaf is not a data script
pub fn reveal_input(input: &TxIn) -> Option<RevealInput<'_>> {
    let (leaf, control_block) = script_path_leaf(input)?;
    let data = concatenate_op_push_data(leaf).ok()?;
    Some(RevealInput {
        leaf,
        control_block,
        data,
    })
}

/// The commit transaction whose output `input` spends: taken from `block_txs`, the transactions of
/// the reveal transaction's Bitcoin block, otherwise from `fetch`.
pub fn commit_transaction<E>(
    input: &TxIn,
    block_txs: &[Transaction],
    fetch: impl FnOnce(&Txid) -> Result<Transaction, E>,
) -> Result<Transaction, E> {
    let commit_txid = input.previous_output.txid;
    match block_txs.iter().find(|t| t.compute_txid() == commit_txid) {
        Some(commit) => Ok(commit.clone()),
        None => fetch(&commit_txid),
    }
}

/// Whether `outpoint`, an output of a commit transaction, is spent by an input of the reveal
/// transaction `reveal`, by a transaction before `reveal` in `block_txs` (the transactions of its
/// Bitcoin block, at `block_height`), or by a transaction in the Bitcoin blocks from the commit
/// transaction's up to the one before `reveal`'s. Only when the commit transaction is in an
/// earlier Bitcoin block, `unspent_at` gives the height of a Bitcoin chain tip at which `outpoint`
/// is unspent, if it is: from a tip at `block_height` or above, `outpoint` was unspent before
/// `reveal` and no earlier Bitcoin block is read. Otherwise `commit_height` gives the height of the
/// commit transaction's Bitcoin block and `block_at` the transactions of the Bitcoin block at a
/// height.
pub fn spent_before_reveal<E>(
    outpoint: &OutPoint,
    reveal: &Transaction,
    block_height: u64,
    block_txs: &[Transaction],
    unspent_at: impl FnOnce(&OutPoint) -> Result<Option<u64>, E>,
    commit_height: impl FnOnce(&Txid) -> Result<u64, E>,
    mut block_at: impl FnMut(u64) -> Result<Vec<Transaction>, E>,
) -> Result<bool, E> {
    let spends = |tx: &Transaction| tx.input.iter().any(|i| i.previous_output == *outpoint);
    if spends(reveal) {
        return Ok(true);
    }
    let reveal_txid = reveal.compute_txid();
    let mut commit_in_block = false;
    for tx in block_txs {
        let txid = tx.compute_txid();
        if txid == reveal_txid {
            break;
        }
        if spends(tx) {
            return Ok(true);
        }
        commit_in_block |= txid == outpoint.txid;
    }
    if commit_in_block || unspent_at(outpoint)?.is_some_and(|tip| tip >= block_height) {
        return Ok(false);
    }
    for height in commit_height(&outpoint.txid)?..block_height {
        if block_at(height)?.iter().any(spends) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An unsigned commit and reveal pair for `data`: the commit spends a dummy outpoint and
/// carries `extra_outputs` after the commitment output. For tests and the db tester, which
/// have no wallet.
pub fn unsigned_commit_reveal(
    secp: &Secp256k1<bitcoin::secp256k1::All>,
    data: &[u8],
    extra_outputs: Vec<TxOut>,
) -> Result<(Transaction, Transaction), BitcoinUtilsError> {
    let commit_script = make_push_data_script(data);
    let info = TaprootBuilder::new()
        .add_leaf(0, commit_script.clone())?
        .finalize(secp, unspenable_internal_key())
        .map_err(|_| BitcoinUtilsError::TaprootBuilderNotFinalizable)?;
    let mut output = vec![TxOut {
        value: Amount::from_sat(1_000),
        script_pubkey: ScriptBuf::new_p2tr(secp, info.internal_key(), info.merkle_root()),
    }];
    output.extend(extra_outputs);
    let commit = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::new(
                bitcoin::Txid::from_byte_array(rand::random::<[u8; 32]>()),
                0,
            ),
            ..Default::default()
        }],
        output,
    };
    let control_block = info
        .control_block(&(commit_script.clone(), LeafVersion::TapScript))
        .ok_or(BitcoinUtilsError::CannotConstructControlBlock)?;
    let reveal = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::new(commit.compute_txid(), 0),
            witness: Witness::from_slice(&[commit_script.to_bytes(), control_block.serialize()]),
            ..Default::default()
        }],
        output: vec![TxOut {
            value: Amount::from_sat(500),
            script_pubkey: ScriptBuf::new_op_return([2]),
        }],
    };
    Ok((commit, reveal))
}

/// The data of a data leaf script, the concatenation of its pushes (`OP_1`…`OP_1NEGATE` included)
pub fn concatenate_op_push_data(leaf: &[u8]) -> Result<Vec<u8>, BitcoinUtilsError> {
    let script = ScriptBuf::from(leaf.to_vec());
    let mut data = Vec::with_capacity(leaf.len());
    let mut pending: Option<Vec<u8>> = None;
    for instruction in script.instructions_minimal() {
        let push = match instruction {
            Ok(Instruction::PushBytes(bytes)) => bytes.as_bytes().to_vec(),
            Ok(Instruction::Op(op)) => match op.classify(ClassifyContext::TapScript) {
                Class::PushNum(n) => vec![if n < 0 { 0x81 } else { n as u8 }],
                _ if op == OP_DROP => {
                    data.extend(pending.take().ok_or(BitcoinUtilsError::UnsuportedOpCode)?);
                    continue;
                }
                _ => return Err(BitcoinUtilsError::UnsuportedOpCode),
            },
            Err(_) => return Err(BitcoinUtilsError::ErrorParsingWitnessScript),
        };
        // Two pushes in a row: the first is not followed by OP_DROP
        if pending.replace(push).is_some() {
            return Err(BitcoinUtilsError::UnsuportedOpCode);
        }
    }
    Ok(data)
}

pub fn create_tx_from_txouts(txouts: Vec<TxOut>) -> Transaction {
    Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: Vec::with_capacity(0),
        output: txouts,
    }
}

#[derive(Error, Debug)]
pub enum BitcoinUtilsError {
    #[error(transparent)]
    BitcoinRpcError(#[from] bitcoincore_rpc::Error),

    #[error(transparent)]
    WalletError(#[from] crate::wallet::WalletError),

    #[error("transaction rejected by mempool: {0}")]
    MempoolAcceptanceFailed(String),

    #[error("input spent: {0}")]
    InputSpent(String),

    #[error("insufficient public keys provided")]
    InsufficientPublicKeys,

    #[error("no fee estimate and no fallback fee rate")]
    NoFeeRate,

    #[error("fee rate {rate} sat/vB is below the node's minimum {minimum} sat/vB")]
    FeeRateBelowMinimum { rate: u64, minimum: u64 },

    #[error("fee rate {0} sat/vB is too large")]
    FeeRateTooLarge(u64),

    #[error(transparent)]
    NeedsConfirmation(#[from] NeedsConfirmation),

    #[error("fee rate overflow: {0} * {1} > u64::MAX")]
    FeeRateOverflow(FeeRate, Weight),

    #[error("taproot builder is not finalizable")]
    TaprootBuilderNotFinalizable,

    #[error("an error occured when building a taproot transaction")]
    TaprootBuilderError(#[from] bitcoin::taproot::TaprootBuilderError),

    #[error("unsupported opcode")]
    UnsuportedOpCode,

    #[error("error parsing witness script")]
    ErrorParsingWitnessScript,

    #[error("cannot construct control block for the given script")]
    CannotConstructControlBlock,

    #[error("commitment output is not a single leaf")]
    NotASingleLeaf,

    #[error("witness leaf is not the data script of the message")]
    NotTheDataScript,
}

/// A BIP340-style tagged hash
pub fn tagged_sha256(tag: &[u8], data: &[u8]) -> [u8; 32] {
    use bitcoin::hashes::{sha256, HashEngine};
    let tag_hash = sha256::Hash::hash(tag);
    let mut engine = sha256::Hash::engine();
    engine.input(tag_hash.as_ref());
    engine.input(tag_hash.as_ref());
    engine.input(data);
    sha256::Hash::from_engine(engine).to_byte_array()
}

pub fn verify_schnorr_bytes(
    signature: &[u8; 64],
    digest: [u8; 32],
    key: &bitcoin::XOnlyPublicKey,
) -> Result<(), String> {
    let signature =
        bitcoin::secp256k1::schnorr::Signature::from_slice(signature).map_err(|e| e.to_string())?;
    bitcoin::secp256k1::Secp256k1::verification_only()
        .verify_schnorr(
            &signature,
            &bitcoin::secp256k1::Message::from_digest(digest),
            key,
        )
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{txids, wallet_output, WalletRpc, WalletState};
    use bitcoin::opcodes::all::OP_CSV;
    use bitcoincore_rpc::jsonrpc;
    use proptest::prelude::*;

    /// Bitcoin L1 node that answers the calls of `check_node`.
    struct NodeRpc {
        chain: &'static str,
        initial_block_download: bool,
        txindex: bool,
    }

    impl jsonrpc::client::Transport for NodeRpc {
        fn send_request(
            &self,
            request: jsonrpc::Request,
        ) -> Result<jsonrpc::Response, jsonrpc::Error> {
            let result = match request.method {
                "getnetworkinfo" => serde_json::json!({ "version": 270200 }),
                "getblockchaininfo" => serde_json::json!({
                    "chain": self.chain,
                    "blocks": 100,
                    "headers": 100,
                    "bestblockhash": BlockHash::all_zeros(),
                    "difficulty": 1.0,
                    "mediantime": 0,
                    "verificationprogress": 1.0,
                    "initialblockdownload": self.initial_block_download,
                    "chainwork": "00",
                    "size_on_disk": 0,
                    "pruned": false,
                    "warnings": "",
                }),
                "getindexinfo" => {
                    let synced = serde_json::json!({ "synced": true, "best_block_height": 100 });
                    let mut indexes = serde_json::json!({ "coinstatsindex": synced });
                    if self.txindex {
                        indexes["txindex"] = synced;
                    }
                    indexes
                }
                method => panic!("unexpected Bitcoin RPC method: {method}"),
            };
            Ok(jsonrpc::Response {
                result: Some(jsonrpc::arg(result)),
                error: None,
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
            f.write_str("test node")
        }
    }

    fn check(
        chain: &'static str,
        initial_block_download: bool,
        txindex: bool,
    ) -> Result<(), String> {
        let node = NodeRpc {
            chain,
            initial_block_download,
            txindex,
        };
        check_node(&Client::from_jsonrpc(jsonrpc::Client::with_transport(node)))
    }

    #[test]
    fn check_node_refuses_a_node_on_another_network() {
        for chain in ["main", "test", "testnet4", "signet"] {
            let err = check(chain, false, true).unwrap_err();
            assert!(err.contains("network"), "{chain}: {err}");
        }
    }

    #[test]
    fn check_node_refuses_a_node_in_initial_block_download() {
        let err = check("regtest", true, true).unwrap_err();
        assert!(err.contains("initial block download"), "{err}");
    }

    #[test]
    fn check_node_refuses_a_node_without_transaction_index() {
        let err = check("regtest", false, false).unwrap_err();
        assert!(err.contains("transaction index"), "{err}");
    }

    #[test]
    fn check_node_accepts_a_node_that_passes_all_checks() {
        assert_eq!(check("regtest", false, true), Ok(()));
    }

    #[test]
    fn mempool_rejection_reads_a_package_result_without_allowed() {
        let parse = |json: &str| -> Vec<MempoolAcceptEntry> { serde_json::from_str(json).unwrap() };
        // Bitcoin Core 27.2: the parent fails, the child has no `allowed`
        let failed = parse(
            r#"[{"txid":"15b6228e5da2c3971d87e21109e74ab871026d42a13aebdb1a2b88e169ff13bf","wtxid":"b24692f2c43a6dd756d51483f3085dc6c42db214d846265299dbe3747e1def14","allowed":false,"reject-reason":"missing-inputs"},{"txid":"bf9a64f0436ab2e313c9797cf3b464d70c65b623bb66f31ac20c410625de6567","wtxid":"f81fde140b190f7e2d4b2c14160e7eb83d0b72d0e06ee4e20f1a36c984205134"}]"#,
        );
        assert_eq!(
            mempool_rejection(&failed).unwrap(),
            "txid=15b6228e5da2c3971d87e21109e74ab871026d42a13aebdb1a2b88e169ff13bf missing-inputs, \
             txid=bf9a64f0436ab2e313c9797cf3b464d70c65b623bb66f31ac20c410625de6567 not validated"
        );

        let package_error = parse(
            r#"[{"txid":"aa","wtxid":"ab","package-error":"package-not-sorted"},{"txid":"ba","wtxid":"bb","package-error":"package-not-sorted"}]"#,
        );
        assert_eq!(
            mempool_rejection(&package_error).unwrap(),
            "package error package-not-sorted, txid=aa not validated, txid=ba not validated"
        );

        let accepted = parse(
            r#"[{"txid":"aa","wtxid":"ab","allowed":true,"vsize":200,"fees":{"base":0.00001}},{"txid":"ba","wtxid":"bb","allowed":true,"vsize":110,"fees":{"base":0.00001}}]"#,
        );
        assert_eq!(mempool_rejection(&accepted), None);
        assert!(mempool_rejection(&[]).is_some());
    }

    /// A transaction that spends a wallet output.
    fn transaction_to_submit() -> Transaction {
        Transaction {
            version: transaction::Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: wallet_output(0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: script::Builder::new().push_opcode(OP_TRUE).into_script(),
            }],
        }
    }

    #[test]
    fn submit_transaction_sends_a_new_transaction_on_its_own() {
        let wallet = WalletRpc::default();
        let tx = transaction_to_submit();

        assert!(submit_transaction(&wallet.client(), &tx).is_ok());

        let state = wallet.0.lock().unwrap();
        let sends = state
            .calls
            .iter()
            .filter(|c| *c == "sendrawtransaction")
            .count();
        assert_eq!(sends, 1);
        assert_eq!(state.submitted, vec![tx]);
        assert!(!state.calls.iter().any(|c| c == "submitpackage"));
    }

    #[test]
    fn submit_transaction_counts_a_transaction_in_the_mempool_or_in_a_bitcoin_block_as_submitted() {
        for in_block in [false, true] {
            let wallet = WalletRpc::default();
            let tx = transaction_to_submit();
            {
                let mut state = wallet.0.lock().unwrap();
                if in_block {
                    state.confirmed.push(tx.clone());
                } else {
                    state.submitted.push(tx.clone());
                }
            }

            assert!(
                submit_transaction(&wallet.client(), &tx).is_ok(),
                "in a Bitcoin block: {in_block}"
            );
        }
    }

    #[test]
    fn submit_transaction_sends_again_a_transaction_in_a_stale_bitcoin_block() {
        let wallet = WalletRpc::default();
        let tx = transaction_to_submit();
        wallet.0.lock().unwrap().stale.push(tx.clone());

        assert!(submit_transaction(&wallet.client(), &tx).unwrap());
        assert_eq!(wallet.0.lock().unwrap().submitted, vec![tx]);
    }

    /// The error per node answer. An input spent by a mempool transaction names that transaction.
    #[test]
    fn submit_transaction_refuses_an_invalid_transaction_a_spent_input_and_an_rpc_failure() {
        type SetUp = fn(&mut WalletState, &Transaction);
        type Expected = fn(&BitcoinUtilsError) -> bool;
        let cases: [(&str, SetUp, Expected); 4] = [
            (
                "invalid",
                |state, tx| state.invalid.push(tx.compute_txid()),
                |e| matches!(e, BitcoinUtilsError::MempoolAcceptanceFailed(_)),
            ),
            (
                "input spent in the mempool",
                |state, tx| {
                    state.submitted.push(Transaction {
                        version: transaction::Version::TWO,
                        lock_time: LockTime::ZERO,
                        input: tx.input.clone(),
                        output: vec![],
                    })
                },
                |e| matches!(e, BitcoinUtilsError::InputSpent(_)),
            ),
            (
                "input spent in a Bitcoin block",
                |state, tx| state.spent_in_block.push(tx.input[0].previous_output),
                |e| matches!(e, BitcoinUtilsError::InputSpent(_)),
            ),
            (
                "RPC failure",
                |state, tx| state.failing.push(tx.compute_txid()),
                |e| matches!(e, BitcoinUtilsError::BitcoinRpcError(_)),
            ),
        ];
        let tx = transaction_to_submit();
        for (case, set_up, expected) in cases {
            let wallet = WalletRpc::default();
            set_up(&mut wallet.0.lock().unwrap(), &tx);

            let error = submit_transaction(&wallet.client(), &tx).unwrap_err();

            assert!(expected(&error), "{case}: {error}");
            let spender = txids(&wallet.0.lock().unwrap().submitted);
            if let Some(spender) = spender.first() {
                assert!(
                    error.to_string().contains(&spender.to_string()),
                    "{case}: {error}"
                );
            }
        }
    }

    #[test]
    fn test_unspendable_internal_key_does_not_change() {
        let key = unspenable_internal_key();
        assert_eq!(key, unspenable_internal_key());
        assert_eq!(
            format!("{key}"),
            "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81799"
        );
    }

    fn input_with_witness(elements: &[Vec<u8>]) -> TxIn {
        TxIn {
            witness: Witness::from_slice(elements),
            ..Default::default()
        }
    }

    #[test]
    fn reveal_input_reads_the_data_of_the_executed_leaf() {
        let data = b"IPCXYZ some message bytes".to_vec();
        let leaf = make_push_data_script(&data).to_bytes();
        let control_block = vec![0xc0u8; 33];

        let input = input_with_witness(&[leaf.clone(), control_block.clone()]);
        let found = reveal_input(&input).unwrap();
        assert_eq!(found.data, data);
        assert_eq!(found.leaf, leaf.as_slice());
        assert_eq!(found.control_block, control_block.as_slice());

        // An annex after the control block, and stack elements below the leaf, are skipped
        let annexed = input_with_witness(&[leaf.clone(), control_block.clone(), vec![0x50, 1, 2]]);
        assert_eq!(reveal_input(&annexed).unwrap().data, data);
        let with_stack = input_with_witness(&[vec![7u8; 3], leaf.clone(), control_block.clone()]);
        assert_eq!(reveal_input(&with_stack).unwrap().data, data);

        // Data of more than one chunk
        let long = vec![0x42u8; 1_300];
        let input = input_with_witness(&[make_push_data_script(&long).to_bytes(), control_block]);
        assert_eq!(reveal_input(&input).unwrap().data, long);
    }

    #[test]
    fn data_leaf_pushes_are_minimal_at_the_chunk_boundary() {
        // 521 bytes: a full chunk, then a one-byte chunk whose minimal push depends on its value
        let full = vec![0x42u8; 520];
        let mut full_push = vec![0x4d, 0x08, 0x02];
        full_push.extend(&full);
        for (last, push) in [
            (0x01u8, vec![0x51]),
            (0x10, vec![0x60]),
            (0x81, vec![0x4f]),
            (0x11, vec![0x01, 0x11]),
            (0x00, vec![0x01, 0x00]),
        ] {
            let mut data = full.clone();
            data.push(last);
            let mut expected = full_push.clone();
            expected.push(0x75);
            expected.extend(&push);
            expected.extend([0x75, 0x51]);
            let leaf = make_push_data_script(&data).to_bytes();
            assert_eq!(leaf, expected, "last byte {last:#04x}");
            assert!(
                ScriptBuf::from(leaf.clone())
                    .instructions_minimal()
                    .all(|i| i.is_ok()),
                "last byte {last:#04x}: a non-minimal push"
            );
            assert_eq!(concatenate_op_push_data(&leaf).unwrap(), data);
            let input = input_with_witness(&[leaf, vec![0xc0u8; 33]]);
            assert_eq!(reveal_input(&input).unwrap().data, data);
        }

        // A single byte of data
        assert_eq!(
            make_push_data_script(&[0x05]).to_bytes(),
            vec![0x55, 0x75, 0x51]
        );
        assert_eq!(
            concatenate_op_push_data(&[0x55, 0x75, 0x51]).unwrap(),
            vec![0x05]
        );
        assert_eq!(make_push_data_script(&[]).to_bytes(), vec![0x51]);
        assert_eq!(concatenate_op_push_data(&[0x51]).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn data_leaf_decoder_rejects_other_scripts() {
        // A non-minimal push of a one-byte chunk, as rust-bitcoin's push_slice writes it
        assert!(concatenate_op_push_data(&[0x01, 0x05, 0x75, 0x51]).is_err());
        // A push without OP_DROP before another push, and OP_DROP without a push
        assert!(concatenate_op_push_data(&[0x55, 0x56, 0x75, 0x51]).is_err());
        assert!(concatenate_op_push_data(&[0x75, 0x51]).is_err());
        // Another opcode
        assert!(concatenate_op_push_data(&[0x55, 0x75, 0xb2, 0x51]).is_err());
        // A truncated push
        assert!(concatenate_op_push_data(&[0x02, 0x05]).is_err());
    }

    #[test]
    fn reveal_input_ignores_inputs_without_a_data_leaf() {
        let data = b"IPCXYZ some message bytes".to_vec();
        let leaf = make_push_data_script(&data).to_bytes();

        // A key-path spend, with and without an annex, and an empty witness
        assert!(reveal_input(&input_with_witness(&[vec![0u8; 64]])).is_none());
        assert!(reveal_input(&input_with_witness(&[vec![0u8; 64], vec![0x50]])).is_none());
        assert!(reveal_input(&input_with_witness(&[])).is_none());

        // The data script as a stack element under another leaf
        let other_leaf = Builder::new()
            .push_opcode(OP_CSV)
            .push_opcode(OP_DROP)
            .into_script()
            .to_bytes();
        assert!(reveal_input(&input_with_witness(&[leaf, other_leaf, vec![0xc0u8; 33]])).is_none());
    }

    #[test]
    fn check_exact_requires_the_data_script_and_a_single_leaf() {
        let data = b"IPCXYZ some message bytes".to_vec();
        let leaf = make_push_data_script(&data).to_bytes();
        let checked = |elements: &[Vec<u8>]| {
            reveal_input(&input_with_witness(elements))
                .unwrap()
                .check_exact()
        };
        assert!(checked(&[leaf.clone(), vec![0xc0u8; 33]]).is_ok());

        // A two-leaf control block
        assert!(matches!(
            checked(&[leaf.clone(), vec![0xc0u8; 65]]),
            Err(BitcoinUtilsError::NotASingleLeaf)
        ));

        // An extra empty push: the leaf decodes to the same data but is not its data script
        let mut extra = leaf.clone();
        extra.pop();
        extra.extend([
            bitcoin::opcodes::all::OP_PUSHBYTES_0.to_u8(),
            OP_DROP.to_u8(),
            OP_TRUE.to_u8(),
        ]);
        assert_eq!(concatenate_op_push_data(&extra).unwrap(), data);
        assert!(matches!(
            checked(&[extra, vec![0xc0u8; 33]]),
            Err(BitcoinUtilsError::NotTheDataScript)
        ));
    }

    #[test]
    fn commit_transaction_is_taken_from_the_block_before_the_lookup() {
        let secp = Secp256k1::new();
        let (commit, reveal) = unsigned_commit_reveal(&secp, b"IPCXYZ data", vec![]).unwrap();
        let (other, _) = unsigned_commit_reveal(&secp, b"IPCXYZ other", vec![]).unwrap();
        let input = &reveal.input[0];

        let found = commit_transaction(input, &[other.clone(), commit.clone()], |_| {
            Err::<Transaction, _>("looked up")
        });
        assert_eq!(found, Ok(commit.clone()));

        let mut looked_up = None;
        let found = commit_transaction(input, &[other], |txid| {
            looked_up = Some(*txid);
            Ok::<_, &str>(commit.clone())
        });
        assert_eq!(found, Ok(commit.clone()));
        assert_eq!(looked_up, Some(commit.compute_txid()));

        assert_eq!(
            commit_transaction(input, &[], |_| Err::<Transaction, _>("not found")),
            Err("not found")
        );
    }

    /// The commit transaction, its reveal transaction, a transaction spending its output 1 and
    /// an unrelated transaction.
    fn collateral_spends() -> (Transaction, Transaction, Transaction, Transaction) {
        let secp = Secp256k1::new();
        let collateral = TxOut {
            value: Amount::from_sat(10_000),
            script_pubkey: ScriptBuf::new(),
        };
        let (commit, reveal) =
            unsigned_commit_reveal(&secp, b"IPCXYZ data", vec![collateral]).unwrap();
        let (other, _) = unsigned_commit_reveal(&secp, b"IPCXYZ other", vec![]).unwrap();
        let spend = Transaction {
            version: transaction::Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(commit.compute_txid(), 1),
                ..Default::default()
            }],
            output: vec![],
        };
        (commit, reveal, spend, other)
    }

    #[test]
    fn spent_before_reveal_counts_spends_up_to_the_reveal_transaction() {
        let (commit, reveal, spend, other) = collateral_spends();
        let outpoint = OutPoint::new(commit.compute_txid(), 1);
        let mut reveal_spending = reveal.clone();
        reveal_spending.input.push(spend.input[0].clone());
        // The reveal transaction is at height 10. The commit transaction is at height 7 when it
        // is not among the transactions of the reveal transaction's Bitcoin block.
        // Name, reveal transaction, transactions of its Bitcoin block, transactions of the other
        // Bitcoin blocks by height, whether the output is spent, Bitcoin heights looked up.
        type Case<'a> = (
            &'a str,
            &'a Transaction,
            Vec<Transaction>,
            Vec<(u64, Vec<Transaction>)>,
            bool,
            Vec<u64>,
        );
        let cases: Vec<Case> = vec![
            (
                "another input of the reveal transaction",
                &reveal_spending,
                vec![commit.clone(), reveal_spending.clone()],
                vec![],
                true,
                vec![],
            ),
            (
                "an earlier transaction in the same Bitcoin block",
                &reveal,
                vec![commit.clone(), spend.clone(), reveal.clone()],
                vec![],
                true,
                vec![],
            ),
            (
                "the commit transaction's Bitcoin block",
                &reveal,
                vec![other.clone(), reveal.clone()],
                vec![(7, vec![commit.clone(), spend.clone()])],
                true,
                vec![7],
            ),
            (
                "a Bitcoin block in between",
                &reveal,
                vec![reveal.clone()],
                vec![(7, vec![commit.clone()]), (8, vec![spend.clone()])],
                true,
                vec![7, 8],
            ),
            (
                "a later transaction in the same Bitcoin block",
                &reveal,
                vec![commit.clone(), reveal.clone(), spend.clone()],
                vec![],
                false,
                vec![],
            ),
            (
                "a later Bitcoin block",
                &reveal,
                vec![reveal.clone(), other.clone()],
                vec![(7, vec![commit.clone()]), (11, vec![spend.clone()])],
                false,
                vec![7, 8, 9],
            ),
        ];
        for (case, reveal, block_txs, chain, spent, heights) in cases {
            let mut tip_asked = false;
            let mut commit_asked = None;
            let mut asked = vec![];
            let result = spent_before_reveal(
                &outpoint,
                reveal,
                10,
                &block_txs,
                |_| {
                    tip_asked = true;
                    Ok(None)
                },
                |txid| {
                    commit_asked = Some(*txid);
                    Ok::<_, &str>(7)
                },
                |height| {
                    asked.push(height);
                    Ok(chain
                        .iter()
                        .find(|(h, _)| *h == height)
                        .map(|(_, txs)| txs.clone())
                        .unwrap_or_default())
                },
            );
            assert_eq!(result, Ok(spent), "{case}");
            assert_eq!(asked, heights, "{case}");
            assert_eq!(tip_asked, !heights.is_empty(), "{case}");
            let commit_lookup = (!heights.is_empty()).then(|| commit.compute_txid());
            assert_eq!(commit_asked, commit_lookup, "{case}");
        }
    }

    #[test]
    fn spent_before_reveal_reads_no_bitcoin_block_when_unspent_at_the_tip() {
        let (commit, reveal, _, _) = collateral_spends();
        let outpoint = OutPoint::new(commit.compute_txid(), 1);
        let block_txs = [reveal.clone()];
        // The reveal transaction is at height 10: (height of the tip at which the output is
        // unspent, whether Bitcoin blocks are read).
        for (tip, read) in [
            (Some(10), false),
            (Some(12), false),
            (Some(9), true),
            (None, true),
        ] {
            let mut asked = vec![];
            let result = spent_before_reveal(
                &outpoint,
                &reveal,
                10,
                &block_txs,
                |asked_outpoint| {
                    assert_eq!(*asked_outpoint, outpoint);
                    Ok::<_, &str>(tip)
                },
                |_| Ok(7),
                |height| {
                    asked.push(height);
                    Ok(vec![])
                },
            );
            assert_eq!(result, Ok(false), "{tip:?}");
            assert_eq!(!asked.is_empty(), read, "{tip:?}");
        }
    }

    #[test]
    fn spent_before_reveal_returns_lookup_errors() {
        let (commit, reveal, _, _) = collateral_spends();
        let outpoint = OutPoint::new(commit.compute_txid(), 1);
        let block_txs = [reveal.clone()];
        assert_eq!(
            spent_before_reveal(
                &outpoint,
                &reveal,
                10,
                &block_txs,
                |_| Err("no tip"),
                |_| Ok(7),
                |_| Ok(vec![])
            ),
            Err("no tip")
        );
        assert_eq!(
            spent_before_reveal(
                &outpoint,
                &reveal,
                10,
                &block_txs,
                |_| Ok(None),
                |_| Err("no commit"),
                |_| Ok(vec![])
            ),
            Err("no commit")
        );
        assert_eq!(
            spent_before_reveal(
                &outpoint,
                &reveal,
                10,
                &block_txs,
                |_| Ok(None),
                |_| Ok(7),
                |height| {
                    if height == 8 {
                        Err("no Bitcoin block")
                    } else {
                        Ok(vec![])
                    }
                }
            ),
            Err("no Bitcoin block")
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn reveal_input_never_panics(
            elements in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..600), 0..5),
        ) {
            let _ = reveal_input(&input_with_witness(&elements));
        }

        #[test]
        fn reveal_input_reads_back_any_data(data in prop::collection::vec(any::<u8>(), 0..1500)) {
            let input = input_with_witness(&[make_push_data_script(&data).to_bytes(), vec![0xc0u8; 33]]);
            prop_assert_eq!(reveal_input(&input).unwrap().data, data);
        }
    }

    /// `OP_RETURN` and one minimal push of `data`, written byte by byte
    fn minimal_script(data: &[u8]) -> ScriptBuf {
        let mut bytes = vec![0x6a];
        match data.len() {
            0..=75 => bytes.push(data.len() as u8),
            76..=255 => bytes.extend_from_slice(&[0x4c, data.len() as u8]),
            _ => unreachable!(),
        }
        bytes.extend_from_slice(data);
        ScriptBuf::from_bytes(bytes)
    }

    #[test]
    fn op_return_data_accepts_minimal_pushes_at_length_boundaries() {
        for length in [0, 1, 46, 62, 75, 76, 77, 78, 255] {
            let data = vec![0x42; length];
            assert_eq!(
                op_return_data(&minimal_script(&data)),
                Some(data.as_slice()),
                "payload length {length}"
            );
        }
    }

    #[test]
    fn op_return_data_rejects_second_pushes_and_trailing_opcodes() {
        for length in [46, 62, 75, 76, 78, 255] {
            for suffix in [&[0x00][..], &[0x01, 0x42][..], &[0x75][..]] {
                let mut bytes = minimal_script(&vec![0x42; length]).into_bytes();
                bytes.extend_from_slice(suffix);
                assert_eq!(
                    op_return_data(&ScriptBuf::from_bytes(bytes)),
                    None,
                    "payload length {length}, suffix {suffix:x?}"
                );
            }
        }
    }

    #[test]
    fn op_return_data_rejects_scripts_without_leading_op_return() {
        for length in [46, 75, 76, 78, 255] {
            for prefix in [None, Some(0x51), Some(0x75)] {
                let script = minimal_script(&vec![0x42; length]);
                let mut bytes: Vec<u8> = prefix.into_iter().collect();
                bytes.extend_from_slice(&script.as_bytes()[1..]);
                assert_eq!(
                    op_return_data(&ScriptBuf::from_bytes(bytes)),
                    None,
                    "payload length {length}, prefix {prefix:x?}"
                );
            }
        }
    }

    #[test]
    fn op_return_data_rejects_nonminimal_pushes_of_the_same_payload() {
        for length in [0, 1, 46, 62, 75, 76, 77, 78, 255] {
            for opcode in [0x4c, 0x4d, 0x4e] {
                if opcode == 0x4c && length >= 76 {
                    continue;
                }
                let mut bytes = vec![0x6a, opcode];
                match opcode {
                    0x4c => bytes.push(length as u8),
                    0x4d => bytes.extend_from_slice(&(length as u16).to_le_bytes()),
                    0x4e => bytes.extend_from_slice(&(length as u32).to_le_bytes()),
                    _ => unreachable!(),
                }
                bytes.extend_from_slice(&vec![0x42; length]);
                assert_eq!(
                    op_return_data(&ScriptBuf::from_bytes(bytes)),
                    None,
                    "payload length {length}, push opcode {opcode:x}"
                );
            }
        }
    }

    #[test]
    fn op_return_data_rejects_missing_or_truncated_pushes() {
        let mut scripts = vec![vec![0x6a], vec![0x6a, 0x4c]];
        for length in [1, 75, 76, 255] {
            let mut bytes = minimal_script(&vec![0x42; length]).into_bytes();
            bytes.pop();
            scripts.push(bytes);
        }
        for bytes in scripts {
            assert_eq!(
                op_return_data(&ScriptBuf::from_bytes(bytes.clone())),
                None,
                "script {bytes:x?}"
            );
        }
    }

    /// A commit-reveal pair has nLockTime `tip` and nSequence `0xfffffffe` on every input.
    #[test]
    fn the_commit_reveal_pair_signals_no_replacement_and_has_nlocktime_tip() {
        let wallet = WalletRpc::default();
        let rpc = wallet.client();
        let address = crate::wallet::get_new_address(&rpc).unwrap();
        let (commit, reveal, _) = create_commit_reveal_txs(
            &rpc,
            &Secp256k1::new(),
            &address,
            &[1],
            None,
            None,
            500,
            crate::TEST_FEE_RATE,
        )
        .unwrap();
        for tx in [commit, reveal] {
            assert_eq!(tx.lock_time, LockTime::from_height(500).unwrap());
            assert!(!tx.input.is_empty());
            assert!(tx
                .input
                .iter()
                .all(|input| input.sequence == Sequence::ENABLE_LOCKTIME_NO_RBF));
        }
    }

    /// A node with fee estimate `estimate` and mempool minimum fee rate `minimum`, in sat/vB.
    fn fee_node(estimate: Option<f64>, minimum: f64) -> WalletRpc {
        let wallet = WalletRpc::default();
        {
            let mut state = wallet.0.lock().unwrap();
            state.estimate = estimate.map(|rate| rate / 100_000.0);
            state.no_estimate = estimate.is_none();
            state.mempool_min_fee = Some(minimum / 100_000.0);
        }
        wallet
    }

    #[test]
    fn the_fee_rate_is_the_given_one_otherwise_the_estimate_otherwise_the_fallback() {
        let rate = |estimate, minimum, requested, fallback| {
            fee_rate_from(
                &fee_node(estimate, minimum).client(),
                requested,
                6,
                EstimateMode::Economical,
                fallback,
            )
            .map(|rate| rate.to_sat_per_vb_ceil())
            .map_err(|e| e.to_string())
        };
        assert_eq!(rate(Some(10.0), 1.0, Some(5), None), Ok(5));
        assert_eq!(rate(Some(10.0), 1.0, Some(5), Some(30)), Ok(5));
        assert_eq!(rate(Some(10.0), 1.0, Some(40), Some(30)), Ok(40));
        assert_eq!(rate(None, 1.0, Some(5), Some(30)), Ok(5));
        assert_eq!(rate(Some(10.0), 1.0, None, Some(30)), Ok(10));
        assert!(rate(Some(10.0), 3.0, Some(1), None)
            .unwrap_err()
            .contains("below the node's minimum"));
        assert_eq!(rate(Some(4.5), 1.0, None, None), Ok(5));
        assert_eq!(rate(Some(1.0), 3.0, None, None), Ok(3));
        assert_eq!(rate(None, 1.0, None, Some(2)), Ok(2));
        assert_eq!(rate(None, 3.0, None, Some(2)), Ok(3));
        assert_eq!(
            rate(None, 1.0, None, None),
            Err("no fee estimate and no fallback fee rate".to_string())
        );
        assert!(rate(None, 1.0, Some(u64::MAX), None)
            .unwrap_err()
            .contains("too large"));

        // The higher of the minimum relay fee rate and the mempool minimum, rounded up
        for (relay, mempool) in [(3.001, 1.0), (1.0, 3.001)] {
            let node = fee_node(Some(1.0), mempool);
            node.0.lock().unwrap().min_relay_fee = Some(relay / 100_000.0);
            let rpc = node.client();
            let rate = |requested, fallback| {
                fee_rate_from(&rpc, requested, 6, EstimateMode::Economical, fallback)
            };
            assert_eq!(rate(None, None).unwrap().to_sat_per_vb_ceil(), 4);
            assert!(matches!(
                rate(Some(3), None),
                Err(BitcoinUtilsError::FeeRateBelowMinimum {
                    rate: 3,
                    minimum: 4
                })
            ));
            assert_eq!(rate(Some(4), None).unwrap().to_sat_per_vb_ceil(), 4);
            node.0.lock().unwrap().no_estimate = true;
            assert_eq!(rate(None, Some(1)).unwrap().to_sat_per_vb_ceil(), 4);
        }
    }

    #[test]
    fn the_wallet_rate_estimate_is_for_6_bitcoin_blocks_and_the_checkpoint_one_for_2() {
        let node = fee_node(Some(2.001), 1.0);
        assert_eq!(
            get_fee_rate(&node.client(), None)
                .unwrap()
                .to_sat_per_vb_ceil(),
            3
        );
        assert_eq!(
            checkpoint_fee_estimate(&node.client())
                .unwrap()
                .to_sat_per_vb_ceil(),
            3
        );
        assert_eq!(node.0.lock().unwrap().estimate_targets, vec![6, 2]);
    }

    #[test]
    fn the_fallback_rate_is_read_from_its_file_at_each_use() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fallback_fee_rate");
        std::env::set_var("FALLBACK_FEE_RATE_FILE", &file);
        let rpc = fee_node(None, 1.0).client();
        assert!(matches!(
            get_fee_rate(&rpc, None),
            Err(BitcoinUtilsError::NoFeeRate)
        ));
        assert!(matches!(
            checkpoint_fee_estimate(&rpc),
            Err(BitcoinUtilsError::NoFeeRate)
        ));
        std::fs::write(&file, "4\n").unwrap();
        assert_eq!(get_fee_rate(&rpc, None).unwrap().to_sat_per_vb_ceil(), 4);
        std::fs::write(&file, "6").unwrap();
        assert_eq!(get_fee_rate(&rpc, None).unwrap().to_sat_per_vb_ceil(), 6);
        assert_eq!(
            checkpoint_fee_estimate(&rpc).unwrap().to_sat_per_vb_ceil(),
            6
        );
        // A node estimate comes first
        let rpc = fee_node(Some(4.5), 1.0).client();
        assert_eq!(
            checkpoint_fee_estimate(&rpc).unwrap().to_sat_per_vb_ceil(),
            5
        );
    }

    #[test]
    fn each_condition_of_a_high_fee_needs_the_confirmation() {
        let rate = |r| FeeRate::from_sat_per_vb(r).unwrap();
        let sat = Amount::from_sat;
        for (fee_rate, fee, moved, condition) in [
            (
                101,
                sat(1_000),
                Some(sat(1_000_000)),
                "fee rate above 100 sat/vB",
            ),
            (
                10,
                sat(10_000_001),
                Some(sat(1_000_000_000)),
                "fee above 0.1 BTC",
            ),
            (
                10,
                sat(27_751),
                Some(sat(555_000)),
                "fee above 5% of the value moved",
            ),
        ] {
            assert_eq!(
                check_fee(rate(fee_rate), fee, moved, None, false),
                Err(NeedsConfirmation {
                    fee,
                    fee_rate,
                    conditions: vec![condition]
                })
            );
            assert_eq!(check_fee(rate(fee_rate), fee, moved, None, true), Ok(()));
        }
        assert_eq!(
            check_fee(rate(100), sat(27_750), Some(sat(555_000)), None, false),
            Ok(())
        );
        assert_eq!(
            check_fee(rate(100), sat(10_000_000), None, None, false),
            Ok(())
        );
        assert_eq!(
            check_fee(
                rate(10),
                sat(10_000_000),
                Some(sat(1_000_000_000)),
                None,
                false
            ),
            Ok(())
        );
        // 5% of the value moved is not rounded down
        assert_eq!(
            check_fee(rate(1), sat(1), Some(sat(19)), None, false),
            Err(NeedsConfirmation {
                fee: sat(1),
                fee_rate: 1,
                conditions: vec!["fee above 5% of the value moved"]
            })
        );
        assert_eq!(
            check_fee(rate(1), sat(1), Some(sat(20)), None, false),
            Ok(())
        );
    }
}
