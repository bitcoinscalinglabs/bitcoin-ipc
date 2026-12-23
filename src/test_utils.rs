use bitcoin::{
    hashes::Hash,
    key::{Keypair, Secp256k1},
    secp256k1::{PublicKey, SecretKey},
    Amount, BlockHash, ScriptBuf, Txid, XOnlyPublicKey,
};
use proptest::prelude::{any, Strategy};
use rand::Rng;

use crate::collateral::{process_join_ue, CheckedJoinUe};
use crate::db::{DatabaseCore, HeedDb, SubnetGenesisInfo, UeCollateral};
use crate::eots::EotsNonceCommitment;
use crate::ipc_lib::{
    CheckpointSigner, IpcCheckpointSubnetMsg, IpcCreateSubnetMsg, IpcJoinSubnetMsg, IpcJoinUeMsg,
    IpcLibError, IpcMessage,
};
use crate::slash::{sign_slash, SlashSignatureEntry};
use bitcoin::{Address, OutPoint};
use bitcoincore_rpc::{json::ListUnspentResultEntry, jsonrpc};
use std::sync::{Arc, Mutex};

use crate::{
    db,
    ipc_lib::{
        IpcCrossSubnetErcTransfer, IpcCrossSubnetTransfer, IpcErcTokenRegistration, IpcUnstake,
        IpcWithdrawal,
    },
    SubnetId,
};
use crate::{
    multisig::{collateral_to_power, Power, WeightedKey},
    network,
};

pub fn generate_xonly_pubkeys(n: usize) -> Vec<XOnlyPublicKey> {
    let secp = Secp256k1::new();
    (0..n)
        .map(|_| {
            let secret_key = SecretKey::new(&mut rand::thread_rng());
            let public_key = PublicKey::from_secret_key(&secp, &secret_key);
            XOnlyPublicKey::from(public_key)
        })
        .collect()
}

pub fn generate_equal_weighted_keys(n: usize) -> Vec<WeightedKey> {
    generate_xonly_pubkeys(n)
        .into_iter()
        .map(|pubkey| (pubkey, 1))
        .collect()
}

#[allow(dead_code)]
pub fn generate_random_weighted_keys(n: usize) -> Vec<WeightedKey> {
    let power: Power = rand::thread_rng().gen_range(0..=5000);

    generate_xonly_pubkeys(n)
        .into_iter()
        .map(|pubkey| (pubkey, power))
        .collect()
}

pub fn generate_keypairs(n: usize) -> Vec<Keypair> {
    let secp = Secp256k1::new();
    let mut keypairs: Vec<Keypair> = (0..n)
        .map(|_| {
            let mut secret_key = SecretKey::new(&mut rand::thread_rng());
            if secret_key.x_only_public_key(&secp).1 == bitcoin::key::Parity::Odd {
                secret_key = secret_key.negate();
            }
            Keypair::from_secret_key(&secp, &secret_key)
        })
        .collect();
    // sort keypairs by x-only public key
    keypairs.sort_by_key(|k| k.x_only_public_key());
    keypairs
}

pub fn generate_subnet_id() -> SubnetId {
    // The FVM address network must be set for SubnetId serde roundtrips
    crate::eth_utils::set_fvm_network();
    SubnetId::from_txid(&Txid::from_slice(&rand::random::<[u8; 32]>()).unwrap())
}

pub fn generate_subnet(n_val: usize) -> db::SubnetState {
    use crate::{
        db, eth_utils::eth_addr_from_x_only_pubkey, multisig::create_subnet_multisig_address,
        network,
    };
    use bitcoin::Amount;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::str::FromStr;

    assert!(n_val >= 1, "number of validators must be at least 1");

    let subnet_id = generate_subnet_id();
    let keypairs = generate_keypairs(n_val);

    // Create subnet validators
    let validators: Vec<db::SubnetValidator> = keypairs
        .iter()
        .enumerate()
        .map(|(i, kp)| {
            let (pubkey, _) = kp.x_only_public_key();
            let subnet_address = eth_addr_from_x_only_pubkey(pubkey);

            // Generate a random IP for testing
            let ip = SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, (i + 1) as u8)),
                8080 + i as u16,
            );

            // Generate a random txid for the join transaction
            let join_txid = Txid::from_slice(&rand::random::<[u8; 32]>()).unwrap();

            // Use regtest address format for testing
            let backup_address =
                bitcoin::Address::from_str("bcrt1qvr3jycfxtrkk8u6hp5caxc25tueek5f90mpnsv").unwrap();

            let collateral = Amount::from_sat(100000);
            let power = collateral_to_power(
                &collateral,
                &Amount::from_sat(10000),
                &Amount::from_sat(10_000),
            )
            .expect("expect good collateral");

            db::SubnetValidator {
                pubkey,
                subnet_address,
                collateral,
                power,
                backup_address,
                ip,
                join_txid,
            }
        })
        .collect();

    // Create subnet parameters
    let min_validators = std::cmp::max(1, n_val / 2) as Power; // Set threshold to n/2 rounded up

    // Create committee
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let committee_keys: Vec<WeightedKey> = validators.iter().map(|v| (v.pubkey, 1)).collect();

    // Create multisig address
    let multisig_address = create_subnet_multisig_address(
        &secp,
        &subnet_id,
        &committee_keys,
        min_validators,
        network(),
    )
    .unwrap();
    let multisig_address = multisig_address.as_unchecked();

    let committee = db::SubnetCommittee {
        configuration_number: 0,
        validators,
        threshold: min_validators,
        multisig_address: multisig_address.clone(),
    };

    // Create SubnetState
    db::SubnetState {
        id: subnet_id,
        committee_number: 1,
        committee,
        waiting_committee: None,
        last_checkpoint_number: None,
        killed: db::SubnetKillState::NotKilled,
        marked_for_kill_checkpoint_number: None,
        // Activated at genesis, in epoch 1
        epoch: 1,
        h_0: Some(0),
        last_rotation_epoch: 1,
        pending_multisig_changes: Vec::new(),
    }
}

pub fn create_test_db() -> crate::db::HeedDb {
    // Ensure FVM address network is set for SubnetId serde roundtrips.
    crate::eth_utils::set_fvm_network();

    let temp_dir = tempfile::tempdir().unwrap();
    let db_path = temp_dir.path().to_str().unwrap();
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(crate::db::HeedDb::new(db_path, false))
        .unwrap()
}

pub fn create_rand_txid() -> Txid {
    Txid::from_slice(&rand::random::<[u8; 32]>()).unwrap()
}

pub fn create_rand_blockhash() -> BlockHash {
    BlockHash::from_slice(&rand::random::<[u8; 32]>()).unwrap()
}

pub fn create_rand_addr() -> bitcoin::Address {
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let sk = SecretKey::new(&mut rand::thread_rng());
    let pk = PublicKey::from_secret_key(&secp, &sk);
    let xpk = XOnlyPublicKey::from(pk);
    bitcoin::Address::p2tr(&secp, xpk, None, network())
}

pub fn create_rand_eth_addr() -> alloy_primitives::Address {
    alloy_primitives::Address::from_slice(&rand::random::<[u8; 20]>())
}

pub fn create_rand_ipc_unstake(amount_sats: Option<u64>) -> IpcUnstake {
    let amount = Amount::from_sat(amount_sats.unwrap_or(40000));
    let pubkey = generate_xonly_pubkeys(1)[0];
    let address = create_rand_addr().into_unchecked();

    IpcUnstake {
        amount,
        address,
        pubkey,
    }
}

pub fn create_rand_ipc_withdrawal(amount_sats: Option<u64>) -> IpcWithdrawal {
    let amount = Amount::from_sat(amount_sats.unwrap_or(50000));
    let address = create_rand_addr().into_unchecked();

    IpcWithdrawal { amount, address }
}

pub fn create_rand_ipc_cross_subnet_transfer(
    destination_subnet: &db::SubnetState,
    amount_sats: Option<u64>,
) -> IpcCrossSubnetTransfer {
    let amount = Amount::from_sat(amount_sats.unwrap_or(30000));
    let subnet_user_address = create_rand_eth_addr();

    IpcCrossSubnetTransfer {
        amount,
        destination_subnet_id: destination_subnet.id,
        subnet_multisig_address: None,
        subnet_user_address,
    }
}

pub fn create_rand_erc_token_registration() -> IpcErcTokenRegistration {
    IpcErcTokenRegistration {
        home_token_address: create_rand_eth_addr(),
        name: "TestToken".to_string(),
        symbol: "TT".to_string(),
        decimals: 18,
        initial_supply: alloy_primitives::U256::from(1_000_000u64),
    }
}

pub fn create_rand_erc_transfer(
    home_subnet_id: SubnetId,
    destination_subnet_id: SubnetId,
) -> IpcCrossSubnetErcTransfer {
    let amount = alloy_primitives::U256::from(1000u64);

    IpcCrossSubnetErcTransfer {
        home_subnet_id,
        home_token_address: create_rand_eth_addr(),
        amount,
        destination_subnet_id,
        recipient: create_rand_eth_addr(),
    }
}

pub fn create_rand_utxo_entry(
    amount: Option<Amount>,
) -> bitcoincore_rpc::json::ListUnspentResultEntry {
    bitcoincore_rpc::json::ListUnspentResultEntry {
        txid: create_rand_txid(),
        vout: 0,
        address: None,
        label: None,
        redeem_script: None,
        witness_script: None,
        script_pub_key: ScriptBuf::new(),
        amount: amount.unwrap_or(Amount::from_btc(500.0).unwrap()),
        confirmations: 1,
        spendable: true,
        solvable: true,
        descriptor: None,
        safe: true,
    }
}

pub fn secret(n: u8) -> SecretKey {
    let mut bytes = [0; 32];
    bytes[31] = n;
    SecretKey::from_slice(&bytes).unwrap()
}

pub fn pubkey(n: u8) -> XOnlyPublicKey {
    secret(n).x_only_public_key(&Secp256k1::new()).0
}

pub fn subnet(n: u8) -> SubnetId {
    SubnetId::from_txid20(&[n; 20])
}

pub async fn database() -> (tempfile::TempDir, HeedDb) {
    // Database keys hold SubnetId's string form, which depends on this process-global.
    crate::eth_utils::set_fvm_network();
    let dir = tempfile::tempdir().unwrap();
    let db = HeedDb::new(dir.path().to_str().unwrap(), false)
        .await
        .unwrap();
    (dir, db)
}

/// Stores the genesis information of the not yet bootstrapped subnet `id`: six whitelisted
/// keys `pubkey(1..=6)`, `min_validators` 4 and a minimum collateral of 100_000 sat.
pub fn create(db: &HeedDb, id: SubnetId) {
    let genesis = SubnetGenesisInfo {
        subnet_id: id,
        create_subnet_msg: IpcCreateSubnetMsg {
            min_validator_stake: Amount::from_sat(100_000),
            power_unit_exponent: 4,
            min_validators: 4,
            bottomup_check_period: 30,
            active_validators_limit: 10,
            min_cross_msg_fee: Amount::from_sat(1),
            whitelist: (1..=6).map(pubkey).collect(),
            epoch_length: 10,
            min_timeout: 1,
            max_timeout: 1000,
            min_deposit: Amount::from_sat(330),
            kill_vote_period: 36,
            kill_delay_period: 5,
        },
        create_msg_block_height: 100,
        bootstrapped: false,
        genesis_block_height: None,
        genesis_validators: vec![],
    };
    let mut txn = db.write_txn().unwrap();
    db.save_subnet_genesis_info(&mut txn, id, &genesis).unwrap();
    txn.commit().unwrap();
}

/// A validated join of the validator `owner` with the EOTS key `eots`, spending the
/// outpoint `(tx_marker, 1)`.
pub fn checked(id: SubnetId, owner: u8, eots: u8, tx_marker: u8) -> CheckedJoinUe {
    let secp = Secp256k1::new();
    let join = IpcJoinSubnetMsg {
        subnet_id: id,
        collateral: Amount::from_sat(100_000),
        ip: "192.0.2.1:8080".parse().unwrap(),
        backup_address: Address::p2tr(&secp, pubkey(owner), None, network()).into_unchecked(),
        pubkey: pubkey(owner),
    };
    CheckedJoinUe {
        msg: IpcJoinUeMsg::new_signed(
            &secp,
            join,
            1000,
            &secret(owner),
            &secret(eots),
            EotsNonceCommitment {
                start: 129,
                count: 17,
                root: [0x35; 32],
            },
        ),
        outpoint: OutPoint::new(Txid::from_byte_array([tx_marker; 32]), 1),
        committee_number: 0,
    }
}

pub fn process(
    db: &HeedDb,
    join: &CheckedJoinUe,
    reveal_marker: u8,
) -> Result<Option<db::SubnetState>, IpcLibError> {
    let mut txn = db.write_txn()?;
    let state = process_join_ue(
        db,
        &mut txn,
        join,
        Txid::from_byte_array([reveal_marker; 32]),
        102,
        BlockHash::from_byte_array([0x42; 32]),
    )?;
    txn.commit()?;
    Ok(state)
}

/// The slash pre-signatures of `record` by the whitelisted keys `pubkey(signers)`.
pub fn slash_entry(db: &HeedDb, record: &UeCollateral, signers: &[u8]) -> SlashSignatureEntry {
    let secp = Secp256k1::new();
    let txn = db.read_txn().unwrap();
    let script = crate::collateral::collateral_script_of(db, &txn, record).unwrap();
    let mut signatures: Vec<_> = signers
        .iter()
        .map(|n| {
            sign_slash(
                &secp,
                &script,
                record.outpoint,
                record.value,
                &secret(*n).keypair(&secp),
            )
            .unwrap()
        })
        .collect();
    signatures.sort_by_key(|(index, _)| *index);
    SlashSignatureEntry::new(record.outpoint, signatures)
}

/// A subnet in epoch 0 with four joined validators `pubkey(1..=4)`.
pub struct EpochZeroFixture {
    pub _dir: tempfile::TempDir,
    pub db: HeedDb,
    pub id: SubnetId,
}

impl EpochZeroFixture {
    /// The join of validator `n` times out at `timeouts[n - 1]`.
    pub async fn new(timeouts: [u32; 4]) -> Self {
        let (dir, db) = database().await;
        let id = subnet(91);
        create(&db, id);
        for n in 1..=4 {
            let mut join = checked(id, n, n + 20, n + 10);
            join.msg = IpcJoinUeMsg::new_signed(
                &Secp256k1::new(),
                join.msg.join.clone(),
                timeouts[n as usize - 1],
                &secret(n),
                &secret(n + 20),
                join.msg.nonce_commitment,
            );
            process(&db, &join, n + 30).unwrap();
        }
        Self { _dir: dir, db, id }
    }

    pub fn state(&self) -> db::SubnetState {
        self.db.get_subnet_state(self.id).unwrap().unwrap()
    }

    pub fn signer(&self) -> CheckpointSigner {
        let g = self.db.get_subnet_genesis_info(self.id).unwrap().unwrap();
        CheckpointSigner::of_configuration(&self.id, &g.whitelist_configuration()).unwrap()
    }

    /// A regular checkpoint of epoch 0 whose reveal carries the slash pre-signatures of
    /// the collaterals of `owners`.
    pub fn message(&self, owners: &[u8]) -> IpcCheckpointSubnetMsg {
        let mut records = self.db.get_ue_collaterals(self.id).unwrap();
        records.sort_by_key(|r| r.outpoint);
        let signatures = records
            .iter()
            .filter(|r| owners.iter().any(|n| pubkey(*n) == r.pubkey))
            .map(|r| slash_entry(&self.db, r, &[1, 2, 3]))
            .collect();
        IpcCheckpointSubnetMsg {
            subnet_id: self.id,
            checkpoint_hash: bitcoin::hashes::sha256::Hash::from_byte_array([0x93; 32]),
            checkpoint_height: 30,
            next_committee_configuration_number: 0,
            withdrawals: vec![],
            transfers: vec![],
            token_registrations: vec![],
            token_supply_adjustments: vec![],
            token_transfers: vec![],
            slash_signatures: signatures,
            unstakes: vec![],
            change_address: Some(self.signer().address.as_unchecked().clone()),
            change_output: None,
            is_kill_checkpoint: false,
            is_rotation_checkpoint: false,
        }
    }

    /// The checkpoint transaction of `msg` and its batch transfer reveal. The checkpoint
    /// transaction is stored.
    pub fn transactions(
        &self,
        msg: &IpcCheckpointSubnetMsg,
    ) -> (bitcoin::Transaction, bitcoin::Transaction) {
        let signer = self.signer();
        let unspent = bitcoincore_rpc::json::ListUnspentResultEntry {
            txid: Txid::from_byte_array([0x94; 32]),
            vout: 1,
            address: None,
            label: None,
            redeem_script: None,
            witness_script: None,
            script_pub_key: signer.address.script_pubkey(),
            amount: Amount::from_sat(10_000_000),
            confirmations: 10,
            spendable: true,
            solvable: true,
            descriptor: None,
            safe: true,
        };
        let change = msg
            .change_address
            .as_ref()
            .unwrap()
            .clone()
            .assume_checked();
        let tx = msg
            .build_checkpoint_psbt(&signer, &change, false, crate::TEST_FEE_RATE, &[unspent])
            .unwrap()
            .unsigned_tx;
        let reveal = msg
            .make_reveal_batch_transfer_tx(tx.compute_txid(), crate::TEST_FEE_RATE, &change)
            .unwrap()
            .unwrap();
        let mut txn = self.db.write_txn().unwrap();
        self.db.save_transaction(&mut txn, &tx).unwrap();
        txn.commit().unwrap();
        (tx, reveal)
    }

    pub fn reveal(
        &self,
        reveal: &bitcoin::Transaction,
        height: u64,
    ) -> Result<db::SubnetCheckpoint, IpcLibError> {
        let (_, IpcMessage::BatchTransfer(mut batch)) = IpcMessage::from_reveal_inputs(reveal)
            .into_iter()
            .next()
            .unwrap()
        else {
            panic!("batch reveal")
        };
        let mut txn = self.db.write_txn()?;
        let checkpoint = batch.process(
            &self.db,
            &mut txn,
            height,
            BlockHash::from_byte_array([height as u8; 32]),
            reveal,
        )?;
        txn.commit()?;
        Ok(checkpoint)
    }

    pub fn accept(
        &self,
        msg: &IpcCheckpointSubnetMsg,
        tx: &bitcoin::Transaction,
        height: u64,
    ) -> db::SubnetCheckpoint {
        let mut txn = self.db.write_txn().unwrap();
        let checkpoint = msg
            .save_to_db(
                &self.db,
                &mut txn,
                height,
                BlockHash::from_byte_array([height as u8; 32]),
                tx.compute_txid(),
            )
            .unwrap();
        txn.commit().unwrap();
        checkpoint
    }

    pub fn cutoff(&self, height: u64) -> Vec<crate::epochs::CutoffOutcome> {
        let mut txn = self.db.write_txn().unwrap();
        let outcomes = crate::epochs::process_cutoffs(
            &self.db,
            &mut txn,
            height,
            BlockHash::from_byte_array([height as u8; 32]),
        )
        .unwrap();
        txn.commit().unwrap();
        outcomes
    }
}

/// A rotation checkpoint of the latest configuration of `f`, 30 subnet blocks after the last
/// checkpoint, that carries the configuration number `number`.
pub fn rotation(f: &EpochZeroFixture, number: u64) -> IpcCheckpointSubnetMsg {
    let mut msg = f.message(&[]);
    msg.is_rotation_checkpoint = true;
    let last =
        f.db.get_checkpoint(f.id, f.state().last_checkpoint_number.unwrap())
            .unwrap()
            .unwrap();
    msg.checkpoint_height = last.checkpoint_height + 30;
    msg.checkpoint_hash = bitcoin::hashes::sha256::Hash::hash(&msg.checkpoint_height.to_le_bytes());
    msg.next_committee_configuration_number = number;
    msg.change_address = Some(f.state().latest_committee().multisig_address.clone());
    msg
}

const ADDRESSES: [&str; 3] = [
    "bcrt1q3fznspr3e02artm9df7tk827a2xhny2m4zzr6n",
    "bcrt1qgtzpfqlfkz4nhkpvz2enqtucm2pzhdvlssxnss",
    "bcrt1pm0mnpeqhjsjw46rn2gk859837pv8j42g5zlhqczlqexsqwupflxq2y2hlx",
];

/// One of three fixed regtest addresses, `index` taken modulo three
pub fn address_at(index: usize) -> Address<bitcoin::address::NetworkUnchecked> {
    std::str::FromStr::from_str(ADDRESSES[index % ADDRESSES.len()]).unwrap()
}

pub fn arb_keypair() -> impl Strategy<Value = Keypair> {
    any::<[u8; 32]>().prop_filter_map("a valid secret key", |bytes| {
        SecretKey::from_slice(&bytes)
            .ok()
            .map(|sk| Keypair::from_secret_key(&Secp256k1::new(), &sk))
    })
}

pub fn arb_xonly() -> impl Strategy<Value = XOnlyPublicKey> {
    arb_keypair().prop_map(|k| k.x_only_public_key().0)
}

/// A positive amount of at most the 21 million bitcoin supply
pub fn arb_amount() -> impl Strategy<Value = Amount> {
    (1u64..21_000_000 * 100_000_000).prop_map(Amount::from_sat)
}

#[cfg(test)]
mod tests {
    use crate::{eth_utils::evm_address_to_delegated_fvm, ipc_lib::L1_DELEGATED_NAMESPACE};

    use super::*;

    #[test]
    fn generate_keypairs_for_testing() {
        let keypairs = generate_keypairs(2);

        for keypair in keypairs.iter() {
            let (x_only, _parity) = keypair.x_only_public_key();
            let addr = alloy_primitives::Address::from_raw_public_key(
                &keypair.public_key().serialize_uncompressed()[1..],
            );

            println!(
                "SK = {}\nXPK = {}\nADDR = {}\nFIL = {}\n",
                keypair.secret_key().display_secret(),
                x_only,
                addr,
                evm_address_to_delegated_fvm(&addr, L1_DELEGATED_NAMESPACE),
            );
        }
    }
}

/// The state of the Bitcoin L1 node and wallet that `WalletRpc` answers from.
#[derive(Default)]
pub struct WalletState {
    pub funds: Vec<ListUnspentResultEntry>,
    /// In the mempool
    pub submitted: Vec<bitcoin::Transaction>,
    /// In a Bitcoin block, with all outputs spent
    pub confirmed: Vec<bitcoin::Transaction>,
    /// Only in a stale Bitcoin block
    pub stale: Vec<bitcoin::Transaction>,
    /// Outputs of transactions the node does not know
    pub missing: Vec<OutPoint>,
    /// Outputs that a transaction in a Bitcoin block spent; the node holds their transactions
    pub spent_in_block: Vec<OutPoint>,
    /// Transactions the node refuses as invalid
    pub invalid: Vec<Txid>,
    /// Every call about one of these transactions fails
    pub failing: Vec<Txid>,
    /// Another copy of the transaction that this method gets reaches the mempool just before
    pub copy_before: Option<&'static str>,
    pub tip: u64,
    /// The next `sendrawtransaction` is refused by the node
    pub fail_next_send: bool,
    /// The next `sendrawtransaction` waits at this gate
    pub gate: Option<Arc<Gate>>,
    /// The methods called, in order
    pub calls: Vec<String>,
    /// The node's fee estimate in BTC/kvB, 0.0001 when unset
    pub estimate: Option<f64>,
    /// The node gives no fee estimate
    pub no_estimate: bool,
    /// The node's mempool minimum fee rate in BTC/kvB, 0.00001 when unset
    pub mempool_min_fee: Option<f64>,
    /// The node's minimum relay fee rate in BTC/kvB, 0.00001 when unset
    pub min_relay_fee: Option<f64>,
    /// The confirmation target of every `estimatesmartfee`, in Bitcoin blocks
    pub estimate_targets: Vec<u64>,
    /// The fee of every funded transaction in BTC, 0.00001 when unset
    pub fund_fee: Option<f64>,
    /// The options of every `fundrawtransaction`, in order
    pub fund_options: Vec<serde_json::Value>,
}

impl WalletState {
    /// A submitted transaction spends `outpoint`
    fn spent(&self, outpoint: &OutPoint) -> bool {
        self.submitted
            .iter()
            .any(|tx| tx.input.iter().any(|i| i.previous_output == *outpoint))
    }
}

/// The wallet's own outputs, by index.
pub fn wallet_output(vout: u32) -> OutPoint {
    OutPoint::new(Txid::from_byte_array([0xfd; 32]), vout)
}

/// A wait in the wallet, released by the test or after 10 seconds.
#[derive(Default)]
pub struct Gate {
    stalled: std::sync::atomic::AtomicBool,
    timed_out: std::sync::atomic::AtomicBool,
    open: Mutex<bool>,
    opened: std::sync::Condvar,
}

impl Gate {
    pub fn wait(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        self.stalled.store(true, SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut open = self.open.lock().unwrap();
        while !*open {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                self.timed_out.store(true, SeqCst);
                break;
            }
            open = self.opened.wait_timeout(open, left).unwrap().0;
        }
    }

    pub fn stalled(&self) -> bool {
        self.stalled.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_all();
    }

    /// Entered, not opened, not timed out: the wait is on.
    pub fn held(&self) -> bool {
        self.stalled()
            && !self.timed_out.load(std::sync::atomic::Ordering::SeqCst)
            && !*self.open.lock().unwrap()
    }
}

fn send_error() -> jsonrpc::error::RpcError {
    jsonrpc::error::RpcError {
        code: -25,
        message: "connection lost".to_string(),
        data: None,
    }
}

/// Bitcoin L1 node and wallet answering from a `WalletState`.
#[derive(Clone, Default)]
pub struct WalletRpc(pub Arc<Mutex<WalletState>>);

impl WalletRpc {
    pub fn client(&self) -> bitcoincore_rpc::Client {
        bitcoincore_rpc::Client::from_jsonrpc(jsonrpc::Client::with_transport(self.clone()))
    }
}

fn raw_transaction(raw: &serde_json::Value) -> bitcoin::Transaction {
    bitcoin::consensus::deserialize(&hex::decode(raw.as_str().unwrap()).unwrap()).unwrap()
}

impl jsonrpc::client::Transport for WalletRpc {
    fn send_request(&self, request: jsonrpc::Request) -> Result<jsonrpc::Response, jsonrpc::Error> {
        self.0
            .lock()
            .unwrap()
            .calls
            .push(request.method.to_string());
        let args: Vec<serde_json::Value> = request
            .params
            .map(|p| serde_json::from_str(p.get()).unwrap())
            .unwrap_or_default();
        let about = match request.method {
            "getrawtransaction" => vec![serde_json::from_value(args[0].clone()).unwrap()],
            "testmempoolaccept" => args[0]
                .as_array()
                .unwrap()
                .iter()
                .map(|raw| raw_transaction(raw).compute_txid())
                .collect(),
            "sendrawtransaction" => vec![raw_transaction(&args[0]).compute_txid()],
            _ => vec![],
        };
        if about
            .iter()
            .any(|txid| self.0.lock().unwrap().failing.contains(txid))
        {
            return Ok(jsonrpc::Response {
                result: None,
                error: Some(jsonrpc::error::RpcError {
                    code: -28,
                    message: "Loading block index".to_string(),
                    data: None,
                }),
                id: request.id,
                jsonrpc: Some("2.0".into()),
            });
        }
        let result = match request.method {
            "getblockcount" => serde_json::json!(self.0.lock().unwrap().tip),
            "getnewaddress" => {
                serde_json::json!(Address::p2tr(
                    &Secp256k1::new(),
                    pubkey(9),
                    None,
                    crate::network()
                )
                .to_string())
            }
            "estimatesmartfee" => {
                let mut state = self.0.lock().unwrap();
                state.estimate_targets.push(args[0].as_u64().unwrap());
                if state.no_estimate {
                    serde_json::json!({"errors": ["Insufficient data or no feerate found"], "blocks": 0})
                } else {
                    serde_json::json!({"feerate": state.estimate.unwrap_or(0.0001), "blocks": 6})
                }
            }
            "getmempoolinfo" => {
                let state = self.0.lock().unwrap();
                serde_json::json!({
                    "mempoolminfee": state.mempool_min_fee.unwrap_or(0.00001),
                    "minrelaytxfee": state.min_relay_fee.unwrap_or(0.00001)
                })
            }
            "listunspent" => {
                let addresses: Vec<String> = serde_json::from_value(args[2].clone()).unwrap();
                let state = self.0.lock().unwrap();
                serde_json::to_value(
                    state
                        .funds
                        .iter()
                        .filter(|fund| {
                            addresses.contains(
                                &fund
                                    .address
                                    .as_ref()
                                    .unwrap()
                                    .clone()
                                    .assume_checked()
                                    .to_string(),
                            )
                        })
                        .collect::<Vec<_>>(),
                )
                .unwrap()
            }
            "fundrawtransaction" => {
                // Wallet templates use legacy serialization. Decode their fields separately,
                // then add the first wallet output that is neither spent nor an input already.
                use bitcoin::consensus::Decodable;
                let bytes = hex::decode(args[0].as_str().unwrap()).unwrap();
                let mut cursor = bitcoin::io::Cursor::new(bytes);
                let mut tx = bitcoin::Transaction {
                    version: Decodable::consensus_decode(&mut cursor).unwrap(),
                    input: Decodable::consensus_decode(&mut cursor).unwrap(),
                    output: Decodable::consensus_decode(&mut cursor).unwrap(),
                    lock_time: Decodable::consensus_decode(&mut cursor).unwrap(),
                };
                let mut state = self.0.lock().unwrap();
                state.fund_options.push(args[1].clone());
                let previous_output = (0..)
                    .map(wallet_output)
                    .find(|outpoint| {
                        !state.spent(outpoint)
                            && tx.input.iter().all(|i| i.previous_output != *outpoint)
                    })
                    .unwrap();
                tx.input.push(bitcoin::TxIn {
                    previous_output,
                    ..Default::default()
                });
                serde_json::json!({
                    "hex": bitcoin::consensus::encode::serialize_hex(&tx),
                    "fee": state.fund_fee.unwrap_or(0.00001),
                    "changepos": -1
                })
            }
            "signrawtransactionwithwallet" => serde_json::json!({"hex": args[0], "complete": true}),
            "testmempoolaccept" => {
                let hexes: Vec<String> = serde_json::from_value(args[0].clone()).unwrap();
                let mut state = self.0.lock().unwrap();
                serde_json::json!(hexes
                    .iter()
                    .map(|raw| {
                        let tx: bitcoin::Transaction =
                            bitcoin::consensus::deserialize(&hex::decode(raw).unwrap()).unwrap();
                        if state.copy_before == Some("testmempoolaccept") {
                            state.copy_before = None;
                            state.submitted.push(tx.clone());
                        }
                        let txid = tx.compute_txid();
                        let reason = if txids(&state.submitted).contains(&txid) {
                            Some("txn-already-in-mempool")
                        } else if txids(&state.confirmed).contains(&txid)
                            || tx.input.iter().any(|i| {
                                state.missing.contains(&i.previous_output)
                                    || state.spent_in_block.contains(&i.previous_output)
                            })
                        {
                            Some("missing-inputs")
                        } else if state.invalid.contains(&txid) {
                            Some("mandatory-script-verify-flag-failed")
                        } else if tx.input.iter().any(|i| state.spent(&i.previous_output)) {
                            Some("txn-mempool-conflict")
                        } else {
                            None
                        };
                        match reason {
                            Some(reason) => serde_json::json!({"txid": txid, "allowed": false, "reject-reason": reason}),
                            None => serde_json::json!({"txid": txid, "allowed": true}),
                        }
                    })
                    .collect::<Vec<_>>())
            }
            "getrawtransaction" => {
                let txid: Txid = serde_json::from_value(args[0].clone()).unwrap();
                let state = self.0.lock().unwrap();
                let find = |txs: &[bitcoin::Transaction]| {
                    txs.iter()
                        .find(|tx| tx.compute_txid() == txid)
                        .map(bitcoin::consensus::encode::serialize_hex)
                };
                // The raw transaction and the confirmations of its Bitcoin block, none in the mempool
                let (raw, confirmations) = match (
                    find(&state.submitted),
                    find(&state.confirmed),
                    find(&state.stale),
                ) {
                    (Some(raw), _, _) => (raw, None),
                    (_, Some(raw), _) => (raw, Some(1)),
                    (_, _, Some(raw)) => (raw, Some(0)),
                    _ if state.spent_in_block.iter().any(|o| o.txid == txid) => {
                        (String::new(), Some(1))
                    }
                    _ => {
                        return Ok(jsonrpc::Response {
                            result: None,
                            error: Some(jsonrpc::error::RpcError {
                                code: -5,
                                message: "No such mempool or blockchain transaction".to_string(),
                                data: None,
                            }),
                            id: request.id,
                            jsonrpc: Some("2.0".into()),
                        })
                    }
                };
                match confirmations {
                    _ if args.get(1) != Some(&serde_json::json!(true)) => serde_json::json!(raw),
                    None => serde_json::json!({"txid": txid}),
                    Some(confirmations) => serde_json::json!({
                        "txid": txid,
                        "blockhash": bitcoin::BlockHash::from_byte_array([0xbb; 32]),
                        "confirmations": confirmations,
                    }),
                }
            }
            "gettxspendingprevout" => {
                let outpoints: Vec<serde_json::Value> =
                    serde_json::from_value(args[0].clone()).unwrap();
                let state = self.0.lock().unwrap();
                serde_json::json!(outpoints
                    .into_iter()
                    .map(|mut entry| {
                        let outpoint = OutPoint::new(
                            serde_json::from_value(entry["txid"].clone()).unwrap(),
                            entry["vout"].as_u64().unwrap() as u32,
                        );
                        if let Some(spender) = state
                            .submitted
                            .iter()
                            .find(|tx| tx.input.iter().any(|i| i.previous_output == outpoint))
                        {
                            entry["spendingtxid"] = serde_json::json!(spender.compute_txid());
                        }
                        entry
                    })
                    .collect::<Vec<_>>())
            }
            "gettxout" => {
                let outpoint = OutPoint::new(
                    serde_json::from_value(args[0].clone()).unwrap(),
                    args[1].as_u64().unwrap() as u32,
                );
                let state = self.0.lock().unwrap();
                if state.spent_in_block.contains(&outpoint) || state.spent(&outpoint) {
                    serde_json::Value::Null
                } else {
                    serde_json::json!({
                        "bestblock": BlockHash::all_zeros(),
                        "confirmations": 1,
                        "value": 0.0001,
                        "scriptPubKey": {"asm": "", "hex": "51"},
                        "coinbase": false
                    })
                }
            }
            "sendrawtransaction" => {
                let tx = raw_transaction(&args[0]);
                let txid = tx.compute_txid();
                let gate = self.0.lock().unwrap().gate.take();
                if let Some(gate) = gate {
                    gate.wait();
                }
                let mut state = self.0.lock().unwrap();
                if state.copy_before == Some("sendrawtransaction") {
                    state.copy_before = None;
                    state.submitted.push(tx);
                    return Ok(jsonrpc::Response {
                        result: None,
                        error: Some(jsonrpc::error::RpcError {
                            code: -26,
                            message: "txn-already-in-mempool".to_string(),
                            data: None,
                        }),
                        id: request.id,
                        jsonrpc: Some("2.0".into()),
                    });
                }
                if std::mem::take(&mut state.fail_next_send) {
                    return Ok(jsonrpc::Response {
                        result: None,
                        error: Some(send_error()),
                        id: request.id,
                        jsonrpc: Some("2.0".into()),
                    });
                }
                state.submitted.push(tx);
                serde_json::json!(txid)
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
        f.write_str("test wallet")
    }
}

pub fn txids(txs: &[bitcoin::Transaction]) -> Vec<Txid> {
    txs.iter().map(|tx| tx.compute_txid()).collect()
}

/// A transaction spending `inputs`, with `outputs`
pub fn transaction(inputs: &[OutPoint], outputs: Vec<bitcoin::TxOut>) -> bitcoin::Transaction {
    bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: inputs
            .iter()
            .map(|previous_output| bitcoin::TxIn {
                previous_output: *previous_output,
                ..Default::default()
            })
            .collect(),
        output: outputs,
    }
}

/// A deposit transaction of `sats` to `subnet_id`, its output 1 paying `script_pubkey`
pub fn deposit_tx(
    subnet_id: crate::SubnetId,
    sats: u64,
    script_pubkey: &bitcoin::Script,
) -> bitcoin::Transaction {
    let msg = crate::ipc_lib::IpcFundSubnetMsg {
        subnet_id,
        amount: Amount::from_sat(sats),
        address: create_rand_eth_addr(),
    };
    let mut tx = msg.to_tx(&create_rand_addr()).unwrap();
    tx.output[1].script_pubkey = script_pubkey.into();
    tx.input = transaction(&[OutPoint::new(create_rand_txid(), 0)], vec![]).input;
    tx
}

/// Processes `tx` in the Bitcoin block at `height` as the monitor does with a deposit or a
/// checkpoint transaction: the spends it records, then its message. A rejected message records
/// nothing.
pub fn process_tx(db: &HeedDb, tx: &bitcoin::Transaction, height: u64) {
    use crate::ipc_lib::IpcValidate;
    let txid = tx.compute_txid();
    let block_hash = BlockHash::from_byte_array([height as u8; 32]);
    let mut txn = db.write_txn().unwrap();
    crate::fund_utxos::record_spends(db, &mut txn, tx, height).unwrap();
    if let Ok(msg) = crate::ipc_lib::IpcFundSubnetMsg::from_tx(tx) {
        let mut wtxn = db.nested_write_txn(&mut txn).unwrap();
        let script_pubkey = &tx.output[1].script_pubkey;
        if msg
            .save_to_db(db, &mut wtxn, script_pubkey, height, block_hash, txid)
            .is_ok()
        {
            wtxn.commit().unwrap();
        }
    } else if let Ok(msg) = IpcCheckpointSubnetMsg::from_checkpoint_tx(db, &txn, tx) {
        msg.validate().unwrap();
        msg.save_to_db(db, &mut txn, height, block_hash, txid)
            .unwrap();
    }
    db.set_last_processed_block(&mut txn, height).unwrap();
    txn.commit().unwrap();
}

/// Sets the last processed Bitcoin height
pub fn set_last_processed(db: &HeedDb, height: u64) {
    let mut txn = db.write_txn().unwrap();
    db.set_last_processed_block(&mut txn, height).unwrap();
    txn.commit().unwrap();
}
