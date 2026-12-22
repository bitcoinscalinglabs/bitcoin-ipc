use crate::{
    eots::{EotsNonceCommitment, Signature64},
    ipc_lib::{
        IpcCreateSubnetMsg, IpcCrossSubnetErcTransfer, IpcErcTokenRegistration, IpcFundSubnetMsg,
    },
    multisig::{
        create_subnet_multisig_address, multisig_threshold, Configuration, Power, WeightedKey,
    },
    network, wallet, SubnetId,
};
use async_trait::async_trait;
use bitcoin::{address::NetworkUnchecked, Address, BlockHash, Txid, XOnlyPublicKey};
use heed::{types::*, Database as HeedDatabase, Env, EnvOpenOptions, RoTxn, RwTxn};
use log::{debug, error, trace};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{io, ops::Bound, path::Path};
use thiserror::Error;

/// Genesis committee configuration number
pub const GENESIS_COMMITTEE_CONF_NUM: u64 = 0;

const LAST_PROCESSED_BLOCK_KEY: &str = "monitor:last_processed_block";
// subnet_genesis_info:<subnet_id>
const SUBNET_GENESIS_INFO_KEY: &str = "subnet_genesis_info:";
// subnet_state:<subnet_id>
const SUBNET_STATE_KEY: &str = "subnet_state:";
// rootnet_msgs:<subnet_id>:<nonce>
const ROOTNET_MSGS_KEY: &str = "rootnet_msgs:";
// checkpoints:<subnet_id>:<nonce>
const CHECKPOINTS_KEY: &str = "checkpoints:";
// transactions:<txid>
const TRANSACTIONS_KEY: &str = "transactions:";
// committee:<subnet_id>:<committee_number>
const COMMITTEE_KEY: &str = "committee:";
// stake_changes:<subnet_id>:<configuration_number>
const STAKE_CHANGES_KEY: &str = "stake_changes:";
// kill_requests:<subnet_id>:<block_height>:<txid>
const KILL_REQUESTS_KEY: &str = "kill_requests:";

// ue_collaterals:<subnet_id>:<join_txid>:<pubkey>
const UE_COLLATERALS_KEY: &str = "ue_collaterals:";
// ue_outpoint:<txid>:<vout>, the same records by their collateral outpoint
const UE_OUTPOINT_KEY: &str = "ue_outpoint:";
const EOTS_COMMITMENTS_KEY: &str = "eots_commitments:";
const SLASH_PRESIGS_KEY: &str = "slash_presigs:";
// epoch_committee:<subnet_id>:<epoch>, the number of the configuration of the epoch
const EPOCH_COMMITTEES_KEY: &str = "epoch_committee:";
// token_balance:<home_subnet_id>:<home_token_address>:<holder_subnet_id>
const TOKEN_BALANCE_KEY: &str = "token_balance:";
// token_registration:<home_subnet_id>:<home_token_address>
const TOKEN_REGISTRATION_KEY: &str = "token_registration:";
// fund_utxo:<subnet_id>:<txid>:<vout>
const FUND_UTXO_KEY: &str = "fund_utxo:";
// fund_outpoint:<txid>:<vout>, the same records by their outpoint
const FUND_OUTPOINT_KEY: &str = "fund_outpoint:";
// saved_output_spend:<txid>:<vout>, spends of the outputs of a saved transaction
const SAVED_OUTPUT_SPEND_KEY: &str = "saved_output_spend:";

// Number of LMDB databases (`heed::Database`) we open/create in this environment.
const MAX_DBS: u32 = 32;

// Kill request validity duration in blocks
#[cfg(feature = "dev")]
const KILL_REQUEST_VALID_BLOCKS: u64 = 3;
#[cfg(not(feature = "dev"))]
const KILL_REQUEST_VALID_BLOCKS: u64 = 36;

// Kill period delay in number of checkpoints
#[cfg(feature = "dev")]
pub const KILL_PERIOD_NUMBER_OF_CHECKPOINTS: u64 = 2;
#[cfg(not(feature = "dev"))]
pub const KILL_PERIOD_NUMBER_OF_CHECKPOINTS: u64 = 5;

pub type Wtxn<'a> = &'a mut heed::RwTxn<'a>;

fn subnet_state_key(subnet_id: SubnetId) -> String {
    format!("{SUBNET_STATE_KEY}:{}", subnet_id)
}

fn all_subnets_prefix() -> String {
    SUBNET_STATE_KEY.to_string()
}

fn subnet_genesis_info_key(subnet_id: SubnetId) -> String {
    format!("{SUBNET_GENESIS_INFO_KEY}:{}", subnet_id)
}

fn rootnet_msgs_prefix(subnet_id: SubnetId) -> String {
    format!("{ROOTNET_MSGS_KEY}:{}:", subnet_id)
}

fn rootnet_msgs_height_prefix(subnet_id: SubnetId, block_height: u64) -> String {
    format!("{}{:020}:", rootnet_msgs_prefix(subnet_id), block_height)
}

fn rootnet_msgs_key(subnet_id: SubnetId, block_height: u64, nonce: u64) -> String {
    format!(
        "{}{:020}",
        rootnet_msgs_height_prefix(subnet_id, block_height),
        nonce
    )
}

fn checkpoints_key(subnet_id: SubnetId, number: u64) -> String {
    format!("{CHECKPOINTS_KEY}:{}:{}", subnet_id, number)
}

fn transaction_key(txid: &Txid) -> String {
    format!("{TRANSACTIONS_KEY}:{}", txid)
}

fn deserialize_transaction(tx_bytes: &[u8]) -> Result<bitcoin::Transaction, DbError> {
    bitcoin::consensus::deserialize(tx_bytes)
        .map_err(|_| DbError::TypeConversionError("Failed to deserialize transaction".to_string()))
}

fn committee_key(subnet_id: SubnetId, committee_number: u64) -> String {
    format!("{COMMITTEE_KEY}:{}:{}", subnet_id, committee_number)
}

fn epoch_committee_key(subnet_id: SubnetId, epoch: u64) -> String {
    format!("{EPOCH_COMMITTEES_KEY}{}:{}", subnet_id, epoch)
}

fn stake_changes_prefix(subnet_id: SubnetId) -> String {
    format!("{STAKE_CHANGES_KEY}:{}:", subnet_id)
}

fn stake_changes_height_prefix(subnet_id: SubnetId, block_height: u64) -> String {
    format!("{}{:020}:", stake_changes_prefix(subnet_id), block_height)
}

fn stake_change_key(subnet_id: SubnetId, block_height: u64, configuration_number: u64) -> String {
    format!(
        "{}{:020}",
        stake_changes_height_prefix(subnet_id, block_height),
        configuration_number
    )
}

// Rootnet messages and configuration updates are keyed by Bitcoin height, then number. Numbers
// grow with the height, so key order is number order.

/// The number that ends a key of a rootnet message or a configuration update.
fn number_in_key(key: &str) -> Result<u64, DbError> {
    key.rsplit(':')
        .next()
        .and_then(|number| number.parse().ok())
        .ok_or_else(|| DbError::TypeConversionError(format!("No number at the end of key {key}")))
}

/// The last key under `prefix`, without decoding its value.
fn last_key<DC>(
    db: &HeedDatabase<Str, DC>,
    txn: &RoTxn,
    prefix: &str,
) -> Result<Option<String>, DbError> {
    Ok(db
        .remap_data_type::<DecodeIgnore>()
        .rev_prefix_iter(txn, prefix)?
        .next()
        .transpose()?
        .map(|(key, ())| key.to_owned()))
}

/// The key under `prefix` that ends with `number`, searched back from the last key.
fn numbered_key<DC>(
    db: &HeedDatabase<Str, DC>,
    txn: &RoTxn,
    prefix: &str,
    number: u64,
) -> Result<Option<String>, DbError> {
    for entry in db
        .remap_data_type::<DecodeIgnore>()
        .rev_prefix_iter(txn, prefix)?
    {
        let (key, ()) = entry?;
        let found = number_in_key(key)?;
        if found <= number {
            return Ok((found == number).then(|| key.to_owned()));
        }
    }
    Ok(None)
}

/// Refuses `key`, numbered `number`, unless it is the next key under `prefix`: numbered one after
/// the last key (`first` under an empty prefix), at a Bitcoin height not below the last key's.
fn check_next_key<DC>(
    db: &HeedDatabase<Str, DC>,
    txn: &RoTxn,
    prefix: &str,
    key: &str,
    number: u64,
    first: u64,
) -> Result<(), DbError> {
    let last = last_key(db, txn, prefix)?;
    let next = match &last {
        Some(last) => number_in_key(last)? + 1,
        None => first,
    };
    if number != next || last.is_some_and(|last| key <= last.as_str()) {
        return Err(DbError::KeyModificationError(
            key.to_string(),
            format!("the next number is {next}, at a Bitcoin height not below the last one"),
        ));
    }
    Ok(())
}

fn kill_requests_prefix(subnet_id: SubnetId) -> String {
    format!("{KILL_REQUESTS_KEY}:{}", subnet_id)
}

fn kill_request_key(subnet_id: SubnetId, block_height: u64, txid: Txid) -> String {
    format!(
        "{KILL_REQUESTS_KEY}:{}:{}:{}",
        subnet_id, block_height, txid
    )
}

fn ue_collaterals_prefix(subnet_id: SubnetId) -> String {
    format!("{UE_COLLATERALS_KEY}:{}:", subnet_id)
}

fn ue_collateral_key(subnet_id: SubnetId, join_txid: Txid, pubkey: &XOnlyPublicKey) -> String {
    format!(
        "{UE_COLLATERALS_KEY}:{}:{}:{}",
        subnet_id, join_txid, pubkey
    )
}

fn ue_outpoint_key(outpoint: &bitcoin::OutPoint) -> String {
    format!("{UE_OUTPOINT_KEY}{}", outpoint)
}

fn fund_utxos_prefix(subnet_id: SubnetId) -> String {
    format!("{FUND_UTXO_KEY}{subnet_id}:")
}

fn fund_utxo_key(subnet_id: SubnetId, outpoint: &bitcoin::OutPoint) -> String {
    format!("{FUND_UTXO_KEY}{subnet_id}:{outpoint}")
}

fn fund_outpoint_key(outpoint: &bitcoin::OutPoint) -> String {
    format!("{FUND_OUTPOINT_KEY}{outpoint}")
}

fn saved_output_spend_key(outpoint: &bitcoin::OutPoint) -> String {
    format!("{SAVED_OUTPUT_SPEND_KEY}{outpoint}")
}

/// The key of the copy of the value of `key` at Bitcoin height `height`.
fn history_key(key: &str, height: u64) -> String {
    format!("{key}:{height:020}")
}

/// Writes `value` as the value of `key` at Bitcoin height `height`.
fn put_at<T: Serialize + 'static>(
    db: &HeedDatabase<Str, Bytes>,
    txn: &mut RwTxn,
    key: &str,
    height: u64,
    value: &T,
) -> Result<(), DbError> {
    db.remap_data_type::<SerdeBincode<T>>()
        .put(txn, &history_key(key, height), value)?;
    Ok(())
}

/// The value of `key` at Bitcoin height `height`: the last copy at or below `height`.
fn get_at<T: DeserializeOwned + 'static>(
    db: &HeedDatabase<Str, Bytes>,
    txn: &RoTxn,
    key: &str,
    height: u64,
) -> Result<Option<T>, DbError> {
    let (first, last) = (history_key(key, 0), history_key(key, height));
    let range = (
        Bound::Included(first.as_str()),
        Bound::Included(last.as_str()),
    );
    Ok(db
        .remap_data_type::<SerdeBincode<T>>()
        .rev_range(txn, &range)?
        .next()
        .transpose()?
        .map(|(_, value)| value))
}

fn eots_commitments_prefix(subnet_id: SubnetId, pk_eots: &XOnlyPublicKey) -> String {
    format!("{EOTS_COMMITMENTS_KEY}:{}:{}:", subnet_id, pk_eots)
}

fn eots_commitment_key(subnet_id: SubnetId, pk_eots: &XOnlyPublicKey, start: u64) -> String {
    format!(
        "{EOTS_COMMITMENTS_KEY}:{}:{}:{:020}",
        subnet_id, pk_eots, start
    )
}

fn eots_commitments_subnet_prefix(subnet_id: SubnetId) -> String {
    format!("{EOTS_COMMITMENTS_KEY}:{}:", subnet_id)
}

fn slash_presigs_prefix(subnet_id: SubnetId) -> String {
    format!("{SLASH_PRESIGS_KEY}:{}:", subnet_id)
}

fn slash_presigs_key(subnet_id: SubnetId, outpoint: &bitcoin::OutPoint) -> String {
    format!("{SLASH_PRESIGS_KEY}:{}:{}", subnet_id, outpoint)
}

// reward_candidates:<snapshot>:<subnet_id>
const REWARD_CANDIDATES_KEY: &str = "reward_candidates:";

// reward_results:<snapshot>
const REWARD_RESULTS_KEY: &str = "reward_results:";

pub(crate) fn reward_candidates_prefix(snapshot: u64) -> String {
    format!("{REWARD_CANDIDATES_KEY}:{snapshot}:")
}

pub(crate) fn reward_candidate_key(snapshot: u64, subnet_id: SubnetId) -> String {
    format!("{REWARD_CANDIDATES_KEY}:{snapshot}:{subnet_id}")
}

pub(crate) fn reward_result_key(snapshot: u64) -> String {
    format!("{REWARD_RESULTS_KEY}:{snapshot}")
}

#[derive(Serialize, Deserialize)]
struct MonitorInfo {
    pub last_processed_block: u64,
}

/// State of a validator in a subnet
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SubnetValidator {
    /// The public key of the validator
    pub pubkey: XOnlyPublicKey,
    /// The ethereum address of the validator pubkey
    pub subnet_address: alloy_primitives::Address,
    /// The power of the validator
    pub power: Power,
    /// The current balance of the validator's stake
    pub collateral: bitcoin::Amount,
    /// Validator backup address
    pub backup_address: Address<NetworkUnchecked>,
    /// The IP address of the validator, as
    /// advertised in the subnet's join message
    pub ip: std::net::SocketAddr,
    /// The transaction ID of the join message
    pub join_txid: bitcoin::Txid,
}

pub(crate) trait SubnetValidators {
    fn total_power(&self) -> Power;
    fn threshold(&self) -> Power;
    fn multisig_address(&self, subnet_id: &SubnetId) -> Address<NetworkUnchecked>;
    fn to_committee(&self, subnet_id: &SubnetId, configuration_number: u64) -> SubnetCommittee;

    fn add_validator(&mut self, validator: &SubnetValidator) -> Result<(), DbError>;
    #[allow(unused)]
    fn remove_validator(
        &mut self,
        validator_xpk: &XOnlyPublicKey,
    ) -> Result<SubnetValidator, DbError>;
}

impl SubnetValidators for Vec<SubnetValidator> {
    fn total_power(&self) -> Power {
        self.iter().map(|v| v.power).sum()
    }

    fn threshold(&self) -> Power {
        multisig_threshold(self.total_power())
    }

    fn multisig_address(&self, subnet_id: &SubnetId) -> Address<NetworkUnchecked> {
        let secp = bitcoin::secp256k1::Secp256k1::new();
        let pubkeys = self.iter().map(|v| (v.pubkey, v.power)).collect::<Vec<_>>();
        let multisig_address =
            create_subnet_multisig_address(&secp, subnet_id, &pubkeys, self.threshold(), network())
                .expect("Multisig address should be valid");

        multisig_address.into_unchecked()
    }

    fn to_committee(&self, subnet_id: &SubnetId, configuration_number: u64) -> SubnetCommittee {
        SubnetCommittee {
            configuration_number,
            threshold: self.threshold(),
            validators: self.to_vec(),
            multisig_address: self.multisig_address(subnet_id),
        }
    }

    fn add_validator(&mut self, validator: &SubnetValidator) -> Result<(), DbError> {
        // Check if the validator already exists
        if self.iter().any(|v| v.pubkey == validator.pubkey) {
            return Err(DbError::InvalidChange(format!(
                "Validator with public key {} already exists",
                validator.pubkey
            )));
        }

        // Add the validator
        self.push(validator.clone());

        Ok(())
    }

    fn remove_validator(
        &mut self,
        validator_xpk: &XOnlyPublicKey,
    ) -> Result<SubnetValidator, DbError> {
        // Find the validator
        let position = self.iter().position(|v| &v.pubkey == validator_xpk);

        // Check if the validator exists
        if let Some(pos) = position {
            // Remove and return the validator
            let validator = self.remove(pos);
            Ok(validator)
        } else {
            Err(DbError::InvalidChange(format!(
                "Validator with public key {} not found",
                validator_xpk
            )))
        }
    }
}

/// The committee of a subnet
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SubnetCommittee {
    /// The configuration number id of this committee
    pub configuration_number: u64,
    /// The threshold for the multisig
    pub threshold: Power,
    /// The current list of validators, with their balances
    pub validators: Vec<SubnetValidator>,
    /// The subnet multisig address
    pub multisig_address: Address<NetworkUnchecked>,
}

impl PartialEq for SubnetCommittee {
    fn eq(&self, other: &Self) -> bool {
        // this should suffice as we have the keys and the
        // threshold in the script_pubkey for which we derive the address
        self.multisig_address == other.multisig_address
    }
}

impl Eq for SubnetCommittee {}

impl SubnetCommittee {
    pub fn size(&self) -> u16 {
        self.validators
            .len()
            .try_into()
            .expect("SubnetCommittee size should be < u16::max")
    }

    pub fn total_power(&self) -> Power {
        self.validators.total_power()
    }

    pub fn validator_weighted_keys(&self) -> Vec<WeightedKey> {
        self.validators
            .iter()
            .map(|v| (v.pubkey, v.power))
            .collect()
    }

    pub fn configuration(&self) -> Configuration {
        Configuration {
            keys: self.validator_weighted_keys(),
            threshold: self.threshold,
        }
    }

    pub fn address_checked(&self) -> Address {
        self.multisig_address
            .clone()
            .require_network(network())
            .expect("Multisig should be valid current network")
    }

    pub fn pubkeys(&self) -> Vec<XOnlyPublicKey> {
        self.validators.iter().map(|v| v.pubkey).collect()
    }

    pub fn get_unspent(
        &self,
        rpc: &bitcoincore_rpc::Client,
    ) -> Result<Vec<bitcoincore_rpc::json::ListUnspentResultEntry>, wallet::WalletError> {
        let address = self
            .multisig_address
            .clone()
            .require_network(network())
            .expect("Multisig should be valid for saved subnet genesis info");
        wallet::get_unspent_for_address(rpc, &address)
    }

    pub fn is_validator(&self, pubkey: &XOnlyPublicKey) -> bool {
        self.validators.iter().any(|v| &v.pubkey == pubkey)
    }

    pub fn join_new_validator(
        &mut self,
        subnet_id: &SubnetId,
        validator: &SubnetValidator,
    ) -> Result<(), DbError> {
        // Increase configuration number by 2
        // since there is one stake change for the metadata (public key)
        // and one stake change for the deposit
        //
        // This is *required* to match the IPC contract logic
        self.configuration_number += 2;
        self.validators.add_validator(validator)?;
        self.threshold = self.validators.threshold();
        self.multisig_address = self.validators.multisig_address(subnet_id);
        Ok(())
    }

    pub fn modify_validator(
        &mut self,
        subnet_id: &SubnetId,
        validator: &SubnetValidator,
    ) -> Result<(), DbError> {
        // Increase configuration number by 1
        // since there is one stake change for stake/unstake
        self.configuration_number += 1;

        // Find the validator in the committee and update their information
        let validator_position = self
            .validators
            .iter()
            .position(|v| v.pubkey == validator.pubkey)
            .ok_or_else(|| {
                DbError::InvalidChange(format!(
                    "Validator {} not found in committee",
                    validator.pubkey
                ))
            })?;

        // Replace the validator with the updated one
        self.validators[validator_position] = validator.clone();

        // Update the configuration's threshold and multisig address
        self.threshold = self.validators.threshold();
        self.multisig_address = self.validators.multisig_address(subnet_id);

        Ok(())
    }

    pub fn remove_validator(
        &mut self,
        subnet_id: &SubnetId,
        pubkey: &XOnlyPublicKey,
    ) -> Result<(), DbError> {
        // Increase configuration number by 1
        // since there is one stake change for stake/unstake
        self.configuration_number += 1;

        // Remove the validator from the committee
        self.validators.remove_validator(pubkey)?;

        // Update the configuration's threshold and multisig address
        self.threshold = self.validators.threshold();
        self.multisig_address = self.validators.multisig_address(subnet_id);

        Ok(())
    }
}

/// Subnet checkpoint
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SubnetCheckpoint {
    /// The number of the checkpoint (starting from 0)
    pub checkpoint_number: u64,
    /// The block hash of the child subnet at which the checkpoint was cut
    pub checkpoint_hash: bitcoin::hashes::sha256::Hash,
    /// The block height of the checkpoint on the child subnet
    pub checkpoint_height: u64,
    /// The block height of the checkpoint on Bitcoin
    pub block_height: u64,
    /// The txid of the checkpoint on Bitcoin
    pub txid: bitcoin::Txid,
    /// The txid of the batch transfer, if there are any transfers
    pub batch_transfer_txid: Option<bitcoin::Txid>,
    /// The block height of the batch transfer, if there are any transfers
    pub batch_transfer_block_height: Option<u64>,
    /// The number of the committee that signed the checkpoint
    pub signed_committee_number: u64,
    /// The number of the next committee (different if rotation happened)
    pub next_committee_number: u64,
    /// The next committee configuration number
    pub next_configuration_number: u64,
    /// If this is the kill checkpoint
    pub is_kill_checkpoint: bool,
    pub epoch: u64,
    pub is_rotation_checkpoint: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SubnetKillState {
    NotKilled,
    ToBeKilled,
    Killed { parent_height: u64 },
}

/// The current state of a subnet
/// Must only exist if the subnet is bootstrapped
///
/// Note: many more fields will be added here
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SubnetState {
    /// Duplicate of the subnet ID, for easy access
    pub id: SubnetId,
    /// The current committee number
    pub committee_number: u64,
    /// The configuration whose multisig holds the funds: `C_e` until the rotation checkpoint of
    /// epoch `e+1` is in a Bitcoin block, then `C_{e+1}`
    pub committee: SubnetCommittee,
    /// The current configuration `C_{e+1}` from the cutoff `H_e` until its rotation checkpoint is
    /// in a Bitcoin block, then `None`
    pub waiting_committee: Option<SubnetCommittee>,
    /// The number of the last checkpoint
    pub last_checkpoint_number: Option<u64>,
    /// The kill state of the subnet
    pub killed: SubnetKillState,
    /// The checkpoint number that was last when
    /// the subnet was marked for kill. That checkpoint
    /// has nothing to do with the kill request, it's
    /// just for reference since we wait N checkpoints
    /// as the kill delay period.
    ///
    /// If killed = ToBeKilled, but marked_for_kill_checkpoint_number is None,
    /// that means the subnet had no checkpoints when it was marked for killing.
    pub marked_for_kill_checkpoint_number: Option<u64>,
    /// The current epoch, 0 until activation
    pub epoch: u64,
    /// The first cutoff height `H_0`, `None` until activation
    pub h_0: Option<u64>,
    /// The epoch of the last processed rotation checkpoint, below `epoch` while one is awaited
    pub last_rotation_epoch: u64,
    /// The multisig joins, stakes and unstakes accepted since the cutoff `H_e`, applied in `C_{e+2}`
    /// at the cutoff `H_{e+1}`
    pub pending_multisig_changes: Vec<PendingMultisigChange>,
}

/// A multisig-based join, stake or unstake accepted after activation.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum PendingMultisigChange {
    Join(SubnetValidator),
    Stake {
        pubkey: XOnlyPublicKey,
        #[serde(with = "bitcoin::amount::serde::as_sat")]
        amount: bitcoin::Amount,
    },
    Unstake {
        pubkey: XOnlyPublicKey,
        #[serde(with = "bitcoin::amount::serde::as_sat")]
        amount: bitcoin::Amount,
    },
}

impl SubnetState {
    /// Returns the total stake of the current committee
    pub fn total_collateral(&self) -> bitcoin::Amount {
        self.committee.validators.iter().map(|v| v.collateral).sum()
    }

    /// Returns the multisig address of the current committee
    pub fn multisig_address(&self) -> Address {
        self.committee
            .multisig_address
            .clone()
            .require_network(network())
            .expect("Multisig should be valid for saved subnet genesis info")
    }

    pub fn committee_address_label(&self) -> (bitcoin::Address, String) {
        let address = self.multisig_address();
        let label = format!("{}-{}", self.id, self.committee_number);
        (address, label)
    }

    pub fn is_validator(&self, pubkey: &XOnlyPublicKey) -> bool {
        self.committee.is_validator(pubkey)
    }

    pub fn is_waiting_validator(&self, pubkey: &XOnlyPublicKey) -> bool {
        self.waiting_committee
            .as_ref()
            .is_some_and(|nc| nc.is_validator(pubkey))
    }

    pub fn needs_rotation(&self) -> bool {
        self.waiting_committee
            .as_ref()
            .is_some_and(|nc| self.committee != *nc)
    }

    /// The current configuration `C_{e+1}`, computed at the cutoff `H_e`
    pub fn latest_committee(&self) -> &SubnetCommittee {
        self.waiting_committee.as_ref().unwrap_or(&self.committee)
    }

    pub fn adopt_committee(
        &mut self,
        epoch: u64,
        committee_number: u64,
        committee: SubnetCommittee,
    ) {
        trace!(
            "subnet id {} rotating to committee {}. prev={:?} next={:?}",
            self.id,
            committee_number,
            self.committee,
            committee
        );
        self.committee = committee;
        self.committee_number = committee_number;
        self.waiting_committee = None;
        self.last_rotation_epoch = epoch;
    }

    pub fn is_killed(&self) -> bool {
        matches!(self.killed, SubnetKillState::Killed { .. })
    }

    pub fn is_killed_or_pending(&self) -> bool {
        self.killed != SubnetKillState::NotKilled
    }

    /// Activated: `H_0` is set
    pub fn is_activated(&self) -> bool {
        self.h_0.is_some()
    }

    /// Active or to be killed
    pub fn receives_transfers(&self) -> bool {
        self.is_activated() && !self.is_killed()
    }

    /// Active or to be killed at Bitcoin height `height`: activated at or below `height` and not
    /// killed at or below it. Neither height changes once set.
    pub fn receives_transfers_at(&self, height: u64) -> bool {
        self.h_0.is_some_and(|h_0| h_0 <= height)
            && !matches!(self.killed, SubnetKillState::Killed { parent_height } if parent_height <= height)
    }

    pub fn should_kill(&self) -> bool {
        self.killed == SubnetKillState::ToBeKilled
            && self
                .last_checkpoint_number
                .is_some_and(|last_checkpoint_number| {
                    if let Some(marked_checkpoint_number) = self.marked_for_kill_checkpoint_number {
                        last_checkpoint_number - marked_checkpoint_number
                            >= KILL_PERIOD_NUMBER_OF_CHECKPOINTS
                    } else {
                        (last_checkpoint_number + 1) >= KILL_PERIOD_NUMBER_OF_CHECKPOINTS
                    }
                })
    }
}

/// Genesis info for a subnet
#[derive(Serialize, Deserialize, Debug)]
pub struct SubnetGenesisInfo {
    /// Duplicate of the subnet ID, for easy access
    pub subnet_id: SubnetId,
    /// The original create subnet msg, which holds
    /// the configuration alongside the validator whitelist
    ///
    /// The pre-boostrap multisig is constructed from the whitelist
    pub create_subnet_msg: IpcCreateSubnetMsg,
    /// The height of the block where the create subnet
    /// message was included
    pub create_msg_block_height: u64,
    /// Marks if the subnet is bootstrapped
    /// The struct should never be modified after bootstrapping
    pub bootstrapped: bool,
    /// The height of the block where the subnet was bootstrapped
    pub genesis_block_height: Option<u64>,
    /// The list of validators that boostrapped the subnet
    pub genesis_validators: Vec<SubnetValidator>,
}

impl SubnetGenesisInfo {
    /// Returns if the subnet has enough validators to bootstrap
    pub fn enough_to_bootstrap(&self) -> bool {
        self.genesis_validators.len() as u16 >= self.create_subnet_msg.min_validators
    }

    /// The whitelist configuration `C_wlist`
    pub fn whitelist_configuration(&self) -> Configuration {
        self.create_subnet_msg.whitelist_configuration()
    }

    pub fn multisig_address(&self) -> Address {
        let secp = bitcoin::secp256k1::Secp256k1::new();
        let configuration = self.whitelist_configuration();
        create_subnet_multisig_address(
            &secp,
            &self.subnet_id,
            &configuration.keys,
            configuration.threshold,
            network(),
        )
        .expect("Multisig should be valid for saved subnet genesis info")
    }

    pub fn whitelist_address_label(&self) -> (bitcoin::Address, String) {
        let address = self.multisig_address();
        let label = format!("{}-{}", self.subnet_id, 0);
        (address, label)
    }

    pub fn to_subnet(&self) -> SubnetState {
        // `C_gen`: the genesis validators with power 1 each
        let genesis_configuration: Vec<SubnetValidator> = self
            .genesis_validators
            .iter()
            .map(|v| SubnetValidator {
                power: 1,
                collateral: self.create_subnet_msg.power_unit(),
                ..v.clone()
            })
            .collect();
        SubnetState {
            id: self.subnet_id,
            committee_number: 1,
            last_checkpoint_number: None,
            committee: genesis_configuration
                .to_committee(&self.subnet_id, GENESIS_COMMITTEE_CONF_NUM),
            waiting_committee: None,
            killed: SubnetKillState::NotKilled,
            marked_for_kill_checkpoint_number: None,
            epoch: 0,
            h_0: None,
            last_rotation_epoch: 0,
            pending_multisig_changes: Vec::new(),
        }
    }
}

/// Message emmited on the Bitcoin chain
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "kind")]
pub enum RootnetMessage {
    #[serde(rename = "fund")]
    FundSubnet {
        msg: IpcFundSubnetMsg,
        block_height: u64,
        block_hash: BlockHash,
        nonce: u64,
        txid: Txid,
    },
    /// ERC20 cross-subnet transfer
    #[serde(rename = "erc_transfer")]
    ErcTransfer {
        msg: IpcCrossSubnetErcTransfer,
        block_height: u64,
        block_hash: BlockHash,
        nonce: u64,
        txid: Txid,
    },
    /// ERC20 token metadata registration (fanned out to all known subnets)
    #[serde(rename = "erc_registration")]
    ErcRegistration {
        home_subnet_id: SubnetId,
        registration: IpcErcTokenRegistration,
        block_height: u64,
        block_hash: BlockHash,
        nonce: u64,
        txid: Txid,
    },
}

impl RootnetMessage {
    pub fn nonce(&self) -> u64 {
        match self {
            RootnetMessage::FundSubnet { nonce, .. } => *nonce,
            RootnetMessage::ErcTransfer { nonce, .. } => *nonce,
            RootnetMessage::ErcRegistration { nonce, .. } => *nonce,
        }
    }

    pub fn block_height(&self) -> u64 {
        match self {
            RootnetMessage::FundSubnet { block_height, .. } => *block_height,
            RootnetMessage::ErcTransfer { block_height, .. } => *block_height,
            RootnetMessage::ErcRegistration { block_height, .. } => *block_height,
        }
    }
}

// Staking

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StakingChange {
    Deposit {
        #[serde(with = "bitcoin::amount::serde::as_sat")]
        amount: bitcoin::Amount,
    },
    Withdraw {
        #[serde(with = "bitcoin::amount::serde::as_sat")]
        amount: bitcoin::Amount,
    },
    Join {
        pubkey: bitcoin::secp256k1::PublicKey,
    },
}

/// Stake change event emmited on the Bitcoin chain
///
/// These events are saved in db as seen on the chain
/// However they will be returned to the consumer only
/// after there was a checkpoint on Bitcoin where the
/// stake changes were actually made (like rotating to)
/// another multisig or such)
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct StakeChangeRequest {
    /// Change request
    pub change: StakingChange,
    /// XOnlyPublicKey of the validator requesting stake change
    pub validator_xpk: XOnlyPublicKey,
    /// The ethereum address of the validator pubkey
    pub validator_subnet_address: alloy_primitives::Address,
    /// Configuration number is practically an incremental "nonce"
    /// of a single change request/event
    pub configuration_number: u64,
    /// State of the committee after the change was applied
    pub committee_after_change: SubnetCommittee,

    /// The block height of the Bitcoin block where the change request was recorded
    pub block_height: u64,
    /// The block hash of the Bitcoin block where the change request was recorded
    pub block_hash: BlockHash,
    /// The block height of the child subnet at which the checkpoint was
    pub checkpoint_block_height: Option<u64>,
    /// The block hash of the child subnet at which the checkpoint was
    pub checkpoint_block_hash: Option<BlockHash>,
    pub txid: Txid,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct KillRequest {
    pub validator_xpk: bitcoin::XOnlyPublicKey,
    pub block_height: u64,
    pub block_hash: bitcoin::BlockHash,
    pub txid: Txid,
}

/// A collateral locked under the unilateral-exit script by an accepted `join-ue`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UeCollateral {
    pub subnet_id: SubnetId,
    pub pubkey: XOnlyPublicKey,
    /// Output 1 of the join-ue commit transaction
    pub outpoint: bitcoin::OutPoint,
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    pub value: bitcoin::Amount,
    /// Maturity height
    pub timeout: u32,
    pub pk_eots: XOnlyPublicKey,
    /// The number of the configuration the collateral script names (0 for `C_wlist`)
    pub committee_number: u64,
    pub ip: std::net::SocketAddr,
    pub backup_address: Address<NetworkUnchecked>,
    /// The reveal txid, the validator's `join_txid` in the configuration
    pub join_txid: Txid,
    /// Bitcoin height of the join that accepted the collateral
    pub accepted_height: u64,
    /// The transaction that spent the outpoint, once a Bitcoin block spends it
    pub spent: Option<Spend>,
}

/// A transaction spending a recorded output, and its Bitcoin height.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spend {
    pub height: u64,
    pub txid: Txid,
}

/// A fund UTXO: an accepted output locked under the multisig of a configuration of the subnet.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FundUtxo {
    pub subnet_id: SubnetId,
    pub outpoint: bitcoin::OutPoint,
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    pub value: bitcoin::Amount,
    /// The number of the configuration whose multisig the output pays (0 for `C_wlist`)
    pub committee_number: u64,
    pub accepted_height: u64,
    /// The outpoint's txid, except for a credited transfer: its batch-transfer txid
    pub accepted_txid: Txid,
    pub spent: Option<Spend>,
}

/// An EOTS nonce commitment of an accepted join-ue or stake transaction.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct EotsCommitmentRecord {
    pub subnet_id: SubnetId,
    pub pk_eots: XOnlyPublicKey,
    pub commitment: EotsNonceCommitment,
    pub block_height: u64,
    pub txid: Txid,
}

/// The EOTS records of a subnet at one Bitcoin height, read from one state of the database.
#[derive(Debug, Clone)]
pub struct EotsRecords {
    /// The Bitcoin height of the answer
    pub block_height: u64,
    /// Validator key, EOTS key and the key's commitments recorded in the asked range, by
    /// validator key
    pub keys: Vec<(XOnlyPublicKey, XOnlyPublicKey, Vec<EotsCommitmentRecord>)>,
    /// The latest checkpoint recorded at or below `block_height`
    pub checkpoint: Option<SubnetCheckpoint>,
}

/// The slash pre-signatures that made a collateral output slashable.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SlashPresigRecord {
    pub subnet_id: SubnetId,
    pub outpoint: bitcoin::OutPoint,
    /// The signatures by the signer's index in the named configuration
    pub signatures: Vec<(u16, Signature64)>,
    pub block_height: u64,
    pub batch_transfer_txid: Txid,
}

/// Keeps track of reward-related information for a subnet during a snapshot.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SubnetRewardInfo {
    /// The last committee number detected for the subnet, either in previous or in the current snapshot.
    pub most_recent_committee_number: u64,
    /// The collateral amounts rewarded to each validator in the subnet during the snapshot.
    /// Acts as a lazy accumulator, see `RewardTracker`
    pub rewarded_amounts: Option<Vec<(XOnlyPublicKey, bitcoin::Amount)>>,
}

/// The result of a snapshot reward calculation.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SnapshotResult {
    /// The list of rewards for all eligible validators
    pub rewards_list: Vec<(XOnlyPublicKey, bitcoin::Amount)>,
    /// The total collateral rewarded in the snapshot.
    /// Stored for convenience, this should be derivable from `rewards_list`.
    pub total_rewarded_collateral: bitcoin::Amount,
}

pub trait DatabaseRewardExtensions: DatabaseCore {
    /// Returns all subnets that were active throughout the Bitcoin height interval
    /// `[height_from, height_to]` (both sides inclusive).
    /// A subnet is considered active if:
    /// - It was created at or before `height_from`
    /// - It was bootstrapped at or before `height_from`
    /// - It was not killed at or before `height_to`
    fn get_all_active_subnets(
        &self,
        height_from: u64,
        height_to: u64,
    ) -> Result<Vec<SubnetState>, DbError>;
    fn get_all_active_subnets_txn(
        &self,
        txn: &RoTxn,
        height_from: u64,
        height_to: u64,
    ) -> Result<Vec<SubnetState>, DbError>;

    /// Returns the reward-related information for a subnet, if it is a candidate
    /// for rewards in snapshot `snapshot`, and None otherwise.
    fn get_reward_candidate_info(
        &self,
        snapshot: u64,
        subnet_id: SubnetId,
    ) -> Result<Option<SubnetRewardInfo>, DbError>;
    fn get_reward_candidate_info_txn(
        &self,
        txn: &RoTxn,
        snapshot: u64,
        subnet_id: SubnetId,
    ) -> Result<Option<SubnetRewardInfo>, DbError>;

    fn put_reward_candidate_info(
        &self,
        txn: &mut RwTxn,
        snapshot: u64,
        subnet_id: SubnetId,
        reward_info: &SubnetRewardInfo,
    ) -> Result<(), DbError>;

    fn delete_reward_candidate_info(
        &self,
        txn: &mut RwTxn,
        snapshot: u64,
        subnet_id: SubnetId,
    ) -> Result<(), DbError>;

    fn iter_reward_candidate_info(
        &self,
        snapshot: u64,
    ) -> Result<Vec<(SubnetId, SubnetRewardInfo)>, DbError>;
    fn iter_reward_candidate_info_txn(
        &self,
        txn: &RoTxn,
        snapshot: u64,
    ) -> Result<Vec<(SubnetId, SubnetRewardInfo)>, DbError>;

    /// Returns the result of snapshot.
    /// If the snapshot has not yet been finalized it returns an error.
    fn get_snapshot_result(&self, snapshot: u64) -> Result<Option<SnapshotResult>, DbError>;

    fn put_snapshot_result(
        &self,
        txn: &mut RwTxn,
        snapshot: u64,
        result: &SnapshotResult,
    ) -> Result<(), DbError>;
}

#[derive(Clone)]
pub struct HeedDb {
    pub(crate) env: Env,
    monitor_info: HeedDatabase<Str, SerdeBincode<MonitorInfo>>,
    subnet_db: HeedDatabase<Str, SerdeBincode<SubnetState>>,
    subnet_genesis_db: HeedDatabase<Str, SerdeBincode<SubnetGenesisInfo>>,
    checkpoints_db: HeedDatabase<Str, SerdeBincode<SubnetCheckpoint>>,
    // TODO use SerdeBincode for this as well
    // There's a conflict of bincode and `serde(tag = "type")` for RootnetMessage
    rootnet_msgs_db: HeedDatabase<Str, SerdeJson<RootnetMessage>>,
    transactions_db: HeedDatabase<Str, SerdeBincode<Vec<u8>>>,
    committee_db: HeedDatabase<Str, SerdeBincode<SubnetCommittee>>,
    stake_changes_db: HeedDatabase<Str, SerdeBincode<StakeChangeRequest>>,
    kill_requests_db: HeedDatabase<Str, SerdeBincode<KillRequest>>,
    pub(crate) reward_candidates_db: HeedDatabase<Str, SerdeBincode<SubnetRewardInfo>>,
    pub(crate) reward_results_db: HeedDatabase<Str, SerdeBincode<SnapshotResult>>,
    /// Per-token per-subnet balance ledger.
    token_balances_db: HeedDatabase<Str, SerdeBincode<alloy_primitives::U256>>,
    /// Registration records of ERC20 tokens, by home subnet and token: the registering Bitcoin height.
    token_registrations_db: HeedDatabase<Str, SerdeBincode<u64>>,
    ue_collaterals_db: HeedDatabase<Str, SerdeBincode<UeCollateral>>,
    eots_commitments_db: HeedDatabase<Str, SerdeBincode<EotsCommitmentRecord>>,
    slash_presigs_db: HeedDatabase<Str, SerdeBincode<SlashPresigRecord>>,
    epoch_committees_db: HeedDatabase<Str, SerdeBincode<u64>>,
    fund_utxos_db: HeedDatabase<Str, SerdeBincode<FundUtxo>>,
    saved_output_spends_db: HeedDatabase<Str, SerdeBincode<Spend>>,
    /// Copies of overwritten values, per Bitcoin height that changed them (`put_at`, `get_at`).
    history_db: HeedDatabase<Str, Bytes>,
}

impl HeedDb {
    fn ue_collaterals_with_prefix(
        &self,
        txn: &RoTxn,
        prefix: &str,
    ) -> Result<Vec<UeCollateral>, DbError> {
        let db = self.ue_collaterals_db;
        let mut collaterals = Vec::new();
        for item in db.prefix_iter(txn, prefix)? {
            let (_key, collateral) = item?;
            collaterals.push(collateral);
        }
        Ok(collaterals)
    }

    pub async fn new(database_path: &str, read_only: bool) -> Result<Self, DbError> {
        let database_path = Path::new(&database_path);

        if !database_path.exists() {
            if read_only {
                return Err(DbError::DbEnvironmentNotFound(
                    database_path.display().to_string(),
                ));
            }

            debug!(
                "Database directory does not exist, creating: {}",
                database_path.display()
            );

            // Ensure the directory exists
            std::fs::create_dir_all(database_path).map_err(|e| {
                error!("Error creating database directory: {}", e);
                e
            })?;
        }

        let flags = if read_only {
            debug!(
                "Opening database '{}' in read-only mode",
                database_path.display()
            );
            heed::EnvFlags::READ_ONLY
        } else {
            heed::EnvFlags::empty()
        };
        let env = unsafe {
            EnvOpenOptions::new()
                .flags(flags)
                // TODO set max_dbs automatically
                .max_dbs(MAX_DBS)
                .map_size(crate::database_size_gib() << 30)
                .open(database_path)?
        };

        if read_only {
            // In read-only mode, we need to open existing databases
            let rtxn = env.read_txn()?;
            let monitor_info = env
                .open_database(&rtxn, Some("monitor_info"))?
                .ok_or(DbError::DbNotFound("monitor_info".to_string()))?;
            let subnet_db = env
                .open_database(&rtxn, Some("subnet_db"))?
                .ok_or(DbError::DbNotFound("subnet_db".to_string()))?;
            let subnet_genesis_db = env
                .open_database(&rtxn, Some("subnet_genesis_db"))?
                .ok_or(DbError::DbNotFound("subnet_genesis_db".to_string()))?;
            let checkpoints_db = env
                .open_database(&rtxn, Some("checkpoints_db"))?
                .ok_or(DbError::DbNotFound("checkpoints_db".to_string()))?;
            let rootnet_msgs_db = env
                .open_database(&rtxn, Some("rootnet_msgs_db"))?
                .ok_or(DbError::DbNotFound("rootnet_msgs_db".to_string()))?;
            let transactions_db = env
                .open_database(&rtxn, Some("transactions_db"))?
                .ok_or(DbError::DbNotFound("transactions_db".to_string()))?;
            let committee_db = env
                .open_database(&rtxn, Some("committee_db"))?
                .ok_or(DbError::DbNotFound("committee_db".to_string()))?;
            let stake_changes_db = env
                .open_database(&rtxn, Some("stake_changes_db"))?
                .ok_or(DbError::DbNotFound("stake_changes_db".to_string()))?;
            let kill_requests_db = env
                .open_database(&rtxn, Some("kill_requests_db"))?
                .ok_or(DbError::DbNotFound("kill_requests_db".to_string()))?;
            let reward_candidates_db = env
                .open_database(&rtxn, Some("reward_candidates_db"))?
                .ok_or(DbError::DbNotFound("reward_candidates_db".to_string()))?;
            let reward_results_db = env
                .open_database(&rtxn, Some("reward_results_db"))?
                .ok_or(DbError::DbNotFound("reward_results_db".to_string()))?;
            let token_balances_db = env
                .open_database(&rtxn, Some("token_balances_db"))?
                .ok_or(DbError::DbNotFound("token_balances_db".to_string()))?;
            let token_registrations_db = env
                .open_database(&rtxn, Some("token_registrations_db"))?
                .ok_or(DbError::DbNotFound("token_registrations_db".to_string()))?;
            let ue_collaterals_db = env
                .open_database(&rtxn, Some("ue_collaterals_db"))?
                .ok_or(DbError::DbNotFound("ue_collaterals_db".to_string()))?;
            let eots_commitments_db = env
                .open_database(&rtxn, Some("eots_commitments_db"))?
                .ok_or(DbError::DbNotFound("eots_commitments_db".to_string()))?;
            let slash_presigs_db = env
                .open_database(&rtxn, Some("slash_presigs_db"))?
                .ok_or(DbError::DbNotFound("slash_presigs_db".to_string()))?;
            let epoch_committees_db = env
                .open_database(&rtxn, Some("epoch_committees_db"))?
                .ok_or(DbError::DbNotFound("epoch_committees_db".to_string()))?;
            let fund_utxos_db = env
                .open_database(&rtxn, Some("fund_utxos_db"))?
                .ok_or(DbError::DbNotFound("fund_utxos_db".to_string()))?;
            let saved_output_spends_db = env
                .open_database(&rtxn, Some("saved_output_spends_db"))?
                .ok_or(DbError::DbNotFound("saved_output_spends_db".to_string()))?;
            let history_db = env
                .open_database(&rtxn, Some("history_db"))?
                .ok_or(DbError::DbNotFound("history_db".to_string()))?;
            rtxn.commit()?;

            Ok(Self {
                env,
                monitor_info,
                subnet_db,
                subnet_genesis_db,
                checkpoints_db,
                rootnet_msgs_db,
                transactions_db,
                committee_db,
                stake_changes_db,
                kill_requests_db,
                reward_candidates_db,
                reward_results_db,
                token_balances_db,
                token_registrations_db,
                ue_collaterals_db,
                eots_commitments_db,
                slash_presigs_db,
                epoch_committees_db,
                fund_utxos_db,
                saved_output_spends_db,
                history_db,
            })
        } else {
            // In write mode, we can create the databases if they don't exist
            let mut txn = env.write_txn()?;
            let monitor_info = env.create_database(&mut txn, Some("monitor_info"))?;
            let subnet_db = env.create_database(&mut txn, Some("subnet_db"))?;
            let subnet_genesis_db = env.create_database(&mut txn, Some("subnet_genesis_db"))?;
            let checkpoints_db = env.create_database(&mut txn, Some("checkpoints_db"))?;
            let rootnet_msgs_db = env.create_database(&mut txn, Some("rootnet_msgs_db"))?;
            let transactions_db = env.create_database(&mut txn, Some("transactions_db"))?;
            let committee_db = env.create_database(&mut txn, Some("committee_db"))?;
            let stake_changes_db = env.create_database(&mut txn, Some("stake_changes_db"))?;
            let kill_requests_db = env.create_database(&mut txn, Some("kill_requests_db"))?;
            let reward_candidates_db =
                env.create_database(&mut txn, Some("reward_candidates_db"))?;
            let reward_results_db = env.create_database(&mut txn, Some("reward_results_db"))?;
            let token_balances_db = env.create_database(&mut txn, Some("token_balances_db"))?;
            let token_registrations_db =
                env.create_database(&mut txn, Some("token_registrations_db"))?;
            let ue_collaterals_db = env.create_database(&mut txn, Some("ue_collaterals_db"))?;
            let eots_commitments_db = env.create_database(&mut txn, Some("eots_commitments_db"))?;
            let slash_presigs_db = env.create_database(&mut txn, Some("slash_presigs_db"))?;
            let epoch_committees_db = env.create_database(&mut txn, Some("epoch_committees_db"))?;
            let fund_utxos_db = env.create_database(&mut txn, Some("fund_utxos_db"))?;
            let saved_output_spends_db =
                env.create_database(&mut txn, Some("saved_output_spends_db"))?;
            let history_db = env.create_database(&mut txn, Some("history_db"))?;
            txn.commit()?;

            Ok(Self {
                env,
                monitor_info,
                subnet_db,
                subnet_genesis_db,
                checkpoints_db,
                rootnet_msgs_db,
                transactions_db,
                committee_db,
                stake_changes_db,
                kill_requests_db,
                reward_candidates_db,
                reward_results_db,
                token_balances_db,
                token_registrations_db,
                ue_collaterals_db,
                eots_commitments_db,
                slash_presigs_db,
                epoch_committees_db,
                fund_utxos_db,
                saved_output_spends_db,
                history_db,
            })
        }
    }
}

/// The recorded state at a Bitcoin height that the monitor has processed. Every read returns a
/// record as it was at that height: a field that a Bitcoin block above it wrote reads as empty.
pub struct StateAt<'t> {
    // pub(crate) for the db tester, which reads a Bitcoin block's state before marking it processed
    pub(crate) db: &'t HeedDb,
    pub(crate) txn: &'t RoTxn<'t>,
    pub(crate) height: u64,
}

impl HeedDb {
    /// The state at `height`, or at the last processed Bitcoin height when `height` is `None`.
    /// The last processed Bitcoin height is read in `txn`.
    pub fn state_at<'t>(
        &'t self,
        txn: &'t RoTxn<'t>,
        height: Option<u64>,
    ) -> Result<StateAt<'t>, DbError> {
        let processed = self
            .monitor_info
            .get(txn, LAST_PROCESSED_BLOCK_KEY)?
            .map(|info| info.last_processed_block);
        match (processed, height) {
            (Some(processed), height) if height.is_none_or(|h| h <= processed) => Ok(StateAt {
                db: self,
                txn,
                height: height.unwrap_or(processed),
            }),
            (processed, height) => Err(DbError::NotProcessed {
                requested: height.unwrap_or(0),
                processed: processed.unwrap_or(0),
            }),
        }
    }
}

impl StateAt<'_> {
    pub fn height(&self) -> u64 {
        self.height
    }

    pub fn subnet_state(&self, subnet_id: SubnetId) -> Result<Option<SubnetState>, DbError> {
        self.db
            .get_subnet_state_at_txn(self.txn, subnet_id, self.height)
    }

    pub fn checkpoint(
        &self,
        subnet_id: SubnetId,
        number: u64,
    ) -> Result<Option<SubnetCheckpoint>, DbError> {
        let checkpoint = self.db.get_checkpoint_txn(self.txn, subnet_id, number)?;
        Ok(checkpoint
            .filter(|c| c.block_height <= self.height)
            .map(|mut c| {
                if c.batch_transfer_block_height
                    .is_some_and(|h| h > self.height)
                {
                    c.batch_transfer_txid = None;
                    c.batch_transfer_block_height = None;
                }
                c
            }))
    }

    /// The configuration updates recorded at or below the height that no checkpoint recorded at or
    /// below it has applied.
    pub fn unapplied_stake_changes(
        &self,
        subnet_id: SubnetId,
    ) -> Result<Vec<StakeChangeRequest>, DbError> {
        let prefix = stake_changes_prefix(subnet_id);
        let mut changes = Vec::new();
        // Checkpoints apply the updates in number order: the unapplied ones are the last ones.
        for entry in self
            .db
            .stake_changes_db
            .rev_prefix_iter(self.txn, &prefix)?
        {
            let (_, mut change) = entry?;
            if change.block_height > self.height {
                continue;
            }
            if change
                .checkpoint_block_height
                .is_some_and(|h| h <= self.height)
            {
                break;
            }
            change.checkpoint_block_height = None;
            change.checkpoint_block_hash = None;
            changes.push(change);
        }
        changes.reverse();
        Ok(changes)
    }

    /// Every collateral UTXO record accepted at or below the height, spent ones included.
    pub fn ue_collaterals(&self, subnet_id: SubnetId) -> Result<Vec<UeCollateral>, DbError> {
        let prefix = ue_collaterals_prefix(subnet_id);
        let records = self.db.ue_collaterals_with_prefix(self.txn, &prefix)?;
        Ok(records
            .into_iter()
            .filter_map(|r| self.collateral_at(r))
            .collect())
    }

    pub fn ue_collateral_by_outpoint(
        &self,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<UeCollateral>, DbError> {
        let record = self
            .db
            .get_ue_collateral_by_outpoint_txn(self.txn, outpoint)?;
        Ok(record.and_then(|r| self.collateral_at(r)))
    }

    fn collateral_at(&self, mut record: UeCollateral) -> Option<UeCollateral> {
        record.spent = record.spent.filter(|s| s.height <= self.height);
        (record.accepted_height <= self.height).then_some(record)
    }

    pub fn slash_presigs(
        &self,
        subnet_id: SubnetId,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<SlashPresigRecord>, DbError> {
        let record = self
            .db
            .get_slash_presigs_txn(self.txn, subnet_id, outpoint)?;
        Ok(record.filter(|r| r.block_height <= self.height))
    }

    pub fn token_balance(
        &self,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
        holder_subnet_id: SubnetId,
    ) -> Result<alloy_primitives::U256, DbError> {
        let key = token_balance_key(home_subnet_id, home_token_address, holder_subnet_id);
        Ok(get_at(&self.db.history_db, self.txn, &key, self.height)?.unwrap_or_default())
    }

    pub fn token_registered(
        &self,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
    ) -> Result<bool, DbError> {
        let key = token_registration_key(home_subnet_id, home_token_address);
        let registered = self.db.token_registrations_db.get(self.txn, &key)?;
        Ok(registered.is_some_and(|h| h <= self.height))
    }

    /// Every fund UTXO record of the subnet, in key order, as stored
    pub(crate) fn fund_utxo_records(&self, subnet_id: SubnetId) -> Result<Vec<FundUtxo>, DbError> {
        let prefix = fund_utxos_prefix(subnet_id);
        self.db
            .fund_utxos_db
            .prefix_iter(self.txn, &prefix)?
            .map(|entry| Ok(entry?.1))
            .collect()
    }
}

pub trait DatabaseCore {
    fn write_txn(&self) -> Result<RwTxn, DbError>;

    /// Opens a read transaction.
    fn read_txn(&self) -> Result<RoTxn, DbError>;

    /// Opens a write transaction nested in `parent` (committing it merges into `parent`,
    /// dropping it aborts only the nested transaction).
    fn nested_write_txn<'p>(&'p self, parent: &'p mut RwTxn) -> Result<RwTxn<'p>, DbError>;

    // Monitor Info
    /// None before the first processed Bitcoin block.
    fn get_last_processed_block(&self) -> Result<Option<u64>, DbError>;
    fn set_last_processed_block(&self, txn: &mut RwTxn, block_height: u64) -> Result<(), DbError>;

    // Genesis Info
    fn get_subnet_genesis_info(
        &self,
        subnet_id: SubnetId,
    ) -> Result<Option<SubnetGenesisInfo>, DbError>;
    fn get_subnet_genesis_info_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Option<SubnetGenesisInfo>, DbError>;
    fn save_subnet_genesis_info(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        genesis_info: &SubnetGenesisInfo,
    ) -> Result<(), DbError>;

    // Subnet State
    fn get_subnet_state(&self, subnet_id: SubnetId) -> Result<Option<SubnetState>, DbError>;
    fn get_subnet_state_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Option<SubnetState>, DbError>;
    /// The subnet state at Bitcoin height `height`
    fn get_subnet_state_at_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        height: u64,
    ) -> Result<Option<SubnetState>, DbError>;
    /// Saves the subnet state, which a Bitcoin block at `height` changed
    fn save_subnet_state(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        subnet_state: &SubnetState,
        height: u64,
    ) -> Result<(), DbError>;

    /// Returns all subnet states stored in the database.
    fn get_all_subnets(&self) -> Result<Vec<SubnetState>, DbError>;

    /// Returns all subnet states within a transaction (sees uncommitted writes).
    fn get_all_subnets_txn(&self, txn: &RoTxn) -> Result<Vec<SubnetState>, DbError>;

    /// Gets a subnet by its multisig address
    fn get_subnet_by_multisig_address(
        &self,
        multisig_address: &Address<NetworkUnchecked>,
    ) -> Result<Option<SubnetState>, DbError>;
    fn get_subnet_by_multisig_address_txn(
        &self,
        txn: &RoTxn,
        multisig_address: &Address<NetworkUnchecked>,
    ) -> Result<Option<SubnetState>, DbError>;

    // Rootnet Messages
    fn get_all_rootnet_msgs(&self, subnet_id: SubnetId) -> Result<Vec<RootnetMessage>, DbError>;

    fn get_rootnet_msgs_by_height(
        &self,
        subnet_id: SubnetId,
        block_height: u64,
    ) -> Result<Vec<RootnetMessage>, DbError>;

    fn get_last_rootnet_msg_nonce_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Option<u64>, DbError>;
    fn get_next_rootnet_msg_nonce(&self, subnet_id: SubnetId) -> Result<u64, DbError>;

    fn get_next_rootnet_msg_nonce_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<u64, DbError>;

    fn get_rootnet_msg(
        &self,
        subnet_id: SubnetId,
        nonce: u64,
    ) -> Result<Option<RootnetMessage>, DbError>;

    fn add_rootnet_msg(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        msg: RootnetMessage,
    ) -> Result<(), DbError>;

    // Checkpoints
    fn get_checkpoint(
        &self,
        subnet_id: SubnetId,
        number: u64,
    ) -> Result<Option<SubnetCheckpoint>, DbError>;
    fn get_checkpoint_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        number: u64,
    ) -> Result<Option<SubnetCheckpoint>, DbError>;
    fn save_checkpoint(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        checkpoint: &SubnetCheckpoint,
        number: u64,
    ) -> Result<(), DbError>;

    // Transaction storage
    fn get_transaction(&self, txid: &Txid) -> Result<Option<bitcoin::Transaction>, DbError>;
    fn get_transaction_txn(
        &self,
        txn: &RoTxn,
        txid: &Txid,
    ) -> Result<Option<bitcoin::Transaction>, DbError>;
    /// Every saved transaction.
    fn get_transactions_txn(&self, txn: &RoTxn) -> Result<Vec<bitcoin::Transaction>, DbError>;
    /// Saves `tx` without its witnesses, which leave its txid unchanged.
    fn save_transaction(&self, txn: &mut RwTxn, tx: &bitcoin::Transaction) -> Result<(), DbError>;
    /// Deletes the saved transaction and the spends of its outputs.
    fn delete_transaction(&self, txn: &mut RwTxn, txid: &Txid) -> Result<(), DbError>;
    /// The spend of an output of a saved transaction, if a Bitcoin block spent it.
    fn get_saved_output_spend_txn(
        &self,
        txn: &RoTxn,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<Spend>, DbError>;
    fn put_saved_output_spend(
        &self,
        txn: &mut RwTxn,
        outpoint: &bitcoin::OutPoint,
        spend: &Spend,
    ) -> Result<(), DbError>;

    // Committees
    fn get_committee(
        &self,
        subnet_id: SubnetId,
        committee_number: u64,
    ) -> Result<Option<SubnetCommittee>, DbError>;
    fn get_committee_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        committee_number: u64,
    ) -> Result<Option<SubnetCommittee>, DbError>;

    fn save_committee(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        committee_number: u64,
        committee: &SubnetCommittee,
    ) -> Result<(), DbError>;

    /// `None` until the number of the configuration of `epoch` is computed
    fn get_epoch_committee_number(
        &self,
        subnet_id: SubnetId,
        epoch: u64,
    ) -> Result<Option<u64>, DbError>;
    fn get_epoch_committee_number_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        epoch: u64,
    ) -> Result<Option<u64>, DbError>;

    fn save_epoch_committee_number(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        epoch: u64,
        committee_number: u64,
    ) -> Result<(), DbError>;

    // Stake changes

    fn get_stake_change(
        &self,
        subnet_id: SubnetId,
        configuration_number: u64,
    ) -> Result<Option<StakeChangeRequest>, DbError>;
    fn get_stake_change_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        configuration_number: u64,
    ) -> Result<Option<StakeChangeRequest>, DbError>;

    fn get_all_stake_changes(
        &self,
        subnet_id: SubnetId,
    ) -> Result<Vec<StakeChangeRequest>, DbError>;
    fn get_all_stake_changes_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Vec<StakeChangeRequest>, DbError>;

    fn get_unconfirmed_stake_changes(
        &self,
        subnet_id: SubnetId,
    ) -> Result<Vec<StakeChangeRequest>, DbError>;

    fn get_stake_changes_by_height(
        &self,
        subnet_id: SubnetId,
        block_height: u64,
    ) -> Result<Vec<StakeChangeRequest>, DbError>;

    fn get_last_stake_change_configuration_number(
        &self,
        subnet_id: SubnetId,
    ) -> Result<u64, DbError>;
    fn get_last_stake_change_configuration_number_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<u64, DbError>;

    fn get_next_stake_change_configuration_number(
        &self,
        subnet_id: SubnetId,
    ) -> Result<u64, DbError>;
    fn get_next_stake_change_configuration_number_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<u64, DbError>;

    fn add_stake_change(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        stake_change: StakeChangeRequest,
    ) -> Result<(), DbError>;

    fn confirm_stake_changes(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        max_configuration_number: u64,
        confirmed_block_height: u64,
        confirmed_block_hash: BlockHash,
    ) -> Result<(Option<StakeChangeRequest>, Vec<StakeChangeRequest>), DbError>;

    // Kill Requests
    fn add_kill_request(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        kill_request: KillRequest,
    ) -> Result<(), DbError>;

    fn get_valid_kill_requests(
        &self,
        subnet_id: SubnetId,
        current_block_height: u64,
    ) -> Result<Vec<KillRequest>, DbError>;
    fn get_valid_kill_requests_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        current_block_height: u64,
    ) -> Result<Vec<KillRequest>, DbError>;

    fn add_ue_collateral(&self, txn: &mut RwTxn, collateral: &UeCollateral) -> Result<(), DbError>;

    fn get_ue_collateral(
        &self,
        subnet_id: SubnetId,
        join_txid: Txid,
        pubkey: &XOnlyPublicKey,
    ) -> Result<Option<UeCollateral>, DbError>;
    fn get_ue_collateral_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        join_txid: Txid,
        pubkey: &XOnlyPublicKey,
    ) -> Result<Option<UeCollateral>, DbError>;

    /// All UE collaterals of a subnet, spent or not
    fn get_ue_collaterals(&self, subnet_id: SubnetId) -> Result<Vec<UeCollateral>, DbError>;
    fn get_ue_collaterals_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Vec<UeCollateral>, DbError>;

    /// The UE collaterals of every subnet, spent or not
    fn get_all_ue_collaterals(&self) -> Result<Vec<UeCollateral>, DbError>;
    fn get_all_ue_collaterals_txn(&self, txn: &RoTxn) -> Result<Vec<UeCollateral>, DbError>;

    /// The UE collateral at `outpoint`, of any subnet
    fn get_ue_collateral_by_outpoint(
        &self,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<UeCollateral>, DbError>;
    fn get_ue_collateral_by_outpoint_txn(
        &self,
        txn: &RoTxn,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<UeCollateral>, DbError>;

    fn set_ue_collateral_spent(
        &self,
        txn: &mut RwTxn,
        outpoint: &bitcoin::OutPoint,
        spend: Spend,
    ) -> Result<(), DbError>;

    // Fund UTXOs
    fn get_fund_utxo_txn(
        &self,
        txn: &RoTxn,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<FundUtxo>, DbError>;
    /// Writes the record under its subnet and under its outpoint
    fn put_fund_utxo(&self, txn: &mut RwTxn, record: &FundUtxo) -> Result<(), DbError>;

    fn add_eots_commitment(
        &self,
        txn: &mut RwTxn,
        record: &EotsCommitmentRecord,
    ) -> Result<(), DbError>;

    fn delete_eots_commitment(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        pk_eots: &XOnlyPublicKey,
        start: u64,
    ) -> Result<(), DbError>;

    /// In one read transaction: the last processed Bitcoin height `P`, and, when the subnet has
    /// a state, its EOTS records at `min(max_block_height, P)`: the EOTS keys with the
    /// commitments recorded in a Bitcoin block above `after_block_height` and at or below that
    /// height, and the latest checkpoint recorded at or below it.
    fn get_eots_records(
        &self,
        subnet_id: SubnetId,
        after_block_height: Option<u64>,
        max_block_height: Option<u64>,
    ) -> Result<(u64, Option<EotsRecords>), DbError>;

    /// The commitments of `pk_eots` in `subnet_id`, in ascending `start` order
    fn get_eots_commitments(
        &self,
        subnet_id: SubnetId,
        pk_eots: &XOnlyPublicKey,
    ) -> Result<Vec<EotsCommitmentRecord>, DbError>;
    fn get_eots_commitments_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        pk_eots: &XOnlyPublicKey,
    ) -> Result<Vec<EotsCommitmentRecord>, DbError>;

    /// The commitments of `pk_eots` in every subnet
    fn get_eots_commitments_of_key(
        &self,
        pk_eots: &XOnlyPublicKey,
    ) -> Result<Vec<EotsCommitmentRecord>, DbError>;
    fn get_eots_commitments_of_key_txn(
        &self,
        txn: &RoTxn,
        pk_eots: &XOnlyPublicKey,
    ) -> Result<Vec<EotsCommitmentRecord>, DbError>;

    fn add_slash_presigs(&self, txn: &mut RwTxn, record: &SlashPresigRecord)
        -> Result<(), DbError>;

    /// The pre-signatures that made the output slashable, `None` while it is not
    fn get_slash_presigs(
        &self,
        subnet_id: SubnetId,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<SlashPresigRecord>, DbError>;
    fn get_slash_presigs_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<SlashPresigRecord>, DbError>;

    fn get_all_slash_presigs(&self, subnet_id: SubnetId)
        -> Result<Vec<SlashPresigRecord>, DbError>;
    fn get_all_slash_presigs_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Vec<SlashPresigRecord>, DbError>;

    // Token balances

    /// Get the token balance for a custom ERC20 Token `(homeSubnet, homeToken)`
    /// held by subnet `holder_subnet_id`.
    fn get_token_balance(
        &self,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
        holder_subnet_id: SubnetId,
    ) -> Result<alloy_primitives::U256, DbError>;

    /// Get the token balance within a write transaction (sees uncommitted writes).
    fn get_token_balance_txn(
        &self,
        txn: &RoTxn,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
        holder_subnet_id: SubnetId,
    ) -> Result<alloy_primitives::U256, DbError>;

    /// Set the token balance for a specific (homeSubnet, homeToken, holderSubnet) triple, which a
    /// Bitcoin block at `height` changed.
    fn set_token_balance(
        &self,
        txn: &mut RwTxn,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
        holder_subnet_id: SubnetId,
        balance: alloy_primitives::U256,
        height: u64,
    ) -> Result<(), DbError>;

    /// The sum of the balances of the token `(homeSubnet, homeToken)` over all subnets.
    fn get_token_supply_txn(
        &self,
        txn: &RoTxn,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
    ) -> Result<alloy_primitives::U256, DbError>;

    /// Whether the token `(homeSubnet, homeToken)` has a registration record.
    fn is_token_registered_txn(
        &self,
        txn: &RoTxn,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
    ) -> Result<bool, DbError>;

    /// Records the registration of the token `(homeSubnet, homeToken)` at Bitcoin height `height`.
    fn set_token_registered(
        &self,
        txn: &mut RwTxn,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
        height: u64,
    ) -> Result<(), DbError>;
}

fn token_registration_key(
    home_subnet_id: SubnetId,
    home_token_address: alloy_primitives::Address,
) -> String {
    format!(
        "{}{}:{}",
        TOKEN_REGISTRATION_KEY, home_subnet_id, home_token_address
    )
}

fn token_balance_key(
    home_subnet_id: SubnetId,
    home_token_address: alloy_primitives::Address,
    holder_subnet_id: SubnetId,
) -> String {
    format!(
        "{}{}:{}:{}",
        TOKEN_BALANCE_KEY, home_subnet_id, home_token_address, holder_subnet_id
    )
}

#[async_trait]
impl DatabaseCore for HeedDb {
    fn write_txn(&self) -> Result<RwTxn, DbError> {
        self.env.write_txn().map_err(|e| e.into())
    }

    fn read_txn(&self) -> Result<RoTxn, DbError> {
        self.env.read_txn().map_err(|e| e.into())
    }

    fn nested_write_txn<'p>(&'p self, parent: &'p mut RwTxn) -> Result<RwTxn<'p>, DbError> {
        self.env.nested_write_txn(parent).map_err(|e| e.into())
    }

    // Monitor Info
    fn get_last_processed_block(&self) -> Result<Option<u64>, DbError> {
        let txn = self.env.read_txn()?;
        let last_processed_block = self
            .monitor_info
            .get(&txn, LAST_PROCESSED_BLOCK_KEY)?
            .map(|info| info.last_processed_block);
        debug!("Last processed block = {:?}", last_processed_block);
        Ok(last_processed_block)
    }

    fn set_last_processed_block(&self, txn: &mut RwTxn, block_height: u64) -> Result<(), DbError> {
        trace!("Set last processed block = {}", block_height);
        self.monitor_info.put(
            txn,
            LAST_PROCESSED_BLOCK_KEY,
            &MonitorInfo {
                last_processed_block: block_height,
            },
        )?;
        Ok(())
    }

    // Genesis Info

    fn get_subnet_genesis_info(
        &self,
        subnet_id: SubnetId,
    ) -> Result<Option<SubnetGenesisInfo>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_subnet_genesis_info_txn(&txn, subnet_id)
    }

    fn get_subnet_genesis_info_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Option<SubnetGenesisInfo>, DbError> {
        let key = subnet_genesis_info_key(subnet_id);
        let subnet = self.subnet_genesis_db.get(txn, &key)?;
        Ok(subnet)
    }

    fn save_subnet_genesis_info(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        subnet_genesis_info: &SubnetGenesisInfo,
    ) -> Result<(), DbError> {
        let key = subnet_genesis_info_key(subnet_id);
        self.subnet_genesis_db.put(txn, &key, subnet_genesis_info)?;
        Ok(())
    }

    // Subnet State
    fn get_subnet_state(&self, subnet_id: SubnetId) -> Result<Option<SubnetState>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_subnet_state_txn(&txn, subnet_id)
    }

    fn get_subnet_state_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Option<SubnetState>, DbError> {
        let key = subnet_state_key(subnet_id);
        let subnet = self.subnet_db.get(txn, &key)?;
        Ok(subnet)
    }

    fn get_subnet_state_at_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        height: u64,
    ) -> Result<Option<SubnetState>, DbError> {
        get_at(&self.history_db, txn, &subnet_state_key(subnet_id), height)
    }

    fn save_subnet_state(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        subnet_state: &SubnetState,
        height: u64,
    ) -> Result<(), DbError> {
        let key = subnet_state_key(subnet_id);
        self.subnet_db.put(txn, &key, subnet_state)?;
        put_at(&self.history_db, txn, &key, height, subnet_state)
    }

    fn get_all_subnets(&self) -> Result<Vec<SubnetState>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_all_subnets_txn(&txn)
    }

    fn get_all_subnets_txn(&self, txn: &RoTxn) -> Result<Vec<SubnetState>, DbError> {
        let prefix = all_subnets_prefix();
        let iter = self.subnet_db.prefix_iter(txn, &prefix)?;
        let subnets = iter
            .map(|res| res.map(|(_, subnet_state)| subnet_state))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(subnets)
    }

    /// The subnet whose current or previous configuration has this multisig address
    fn get_subnet_by_multisig_address(
        &self,
        multisig_address: &Address<NetworkUnchecked>,
    ) -> Result<Option<SubnetState>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_subnet_by_multisig_address_txn(&txn, multisig_address)
    }

    fn get_subnet_by_multisig_address_txn(
        &self,
        txn: &RoTxn,
        multisig_address: &Address<NetworkUnchecked>,
    ) -> Result<Option<SubnetState>, DbError> {
        let subnets = self.subnet_db.iter(txn)?;

        for item in subnets {
            let (_, subnet_state) = item?;

            if &subnet_state.committee.multisig_address == multisig_address {
                return Ok(Some(subnet_state));
            }
            let previous = match subnet_state.committee_number.checked_sub(1) {
                Some(number) => self
                    .committee_db
                    .get(txn, &committee_key(subnet_state.id, number))?,
                None => None,
            };
            if previous.is_some_and(|c| &c.multisig_address == multisig_address) {
                return Ok(Some(subnet_state));
            }
        }
        Ok(None)
    }

    // Rootnet Messages

    /// Note: Potentially returns a large number of messages,
    /// see `get_rootnet_msgs_by_height` for a more efficient way to get messages
    fn get_all_rootnet_msgs(&self, subnet_id: SubnetId) -> Result<Vec<RootnetMessage>, DbError> {
        let prefix = rootnet_msgs_prefix(subnet_id);
        let txn = self.env.read_txn()?;

        let msgs_iter = self.rootnet_msgs_db.prefix_iter(&txn, &prefix)?;

        let msgs = msgs_iter
            .map(|res| res.map(|(_, msg)| msg))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(msgs)
    }

    fn get_rootnet_msgs_by_height(
        &self,
        subnet_id: SubnetId,
        block_height: u64,
    ) -> Result<Vec<RootnetMessage>, DbError> {
        let prefix = rootnet_msgs_height_prefix(subnet_id, block_height);
        let txn = self.env.read_txn()?;

        let msgs_iter = self.rootnet_msgs_db.prefix_iter(&txn, &prefix)?;

        let msgs = msgs_iter
            .map(|res| res.map(|(_, msg)| msg))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(msgs)
    }

    fn get_last_rootnet_msg_nonce_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Option<u64>, DbError> {
        last_key(&self.rootnet_msgs_db, txn, &rootnet_msgs_prefix(subnet_id))?
            .map(|key| number_in_key(&key))
            .transpose()
    }

    fn get_next_rootnet_msg_nonce(&self, subnet_id: SubnetId) -> Result<u64, DbError> {
        let txn = self.env.read_txn()?;
        let nonce = self.get_last_rootnet_msg_nonce_txn(&txn, subnet_id)?;
        let nonce = match nonce {
            // If there is a nonce, increment it
            Some(n) => n + 1,
            // Otherwise start from 0
            None => 0,
        };

        Ok(nonce)
    }

    fn get_next_rootnet_msg_nonce_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<u64, DbError> {
        let nonce = self.get_last_rootnet_msg_nonce_txn(txn, subnet_id)?;
        let nonce = match nonce {
            // If there is a nonce, increment it
            Some(n) => n + 1,
            // Otherwise start from 0
            None => 0,
        };

        Ok(nonce)
    }

    fn get_rootnet_msg(
        &self,
        subnet_id: SubnetId,
        nonce: u64,
    ) -> Result<Option<RootnetMessage>, DbError> {
        let txn = self.env.read_txn()?;
        let prefix = rootnet_msgs_prefix(subnet_id);
        match numbered_key(&self.rootnet_msgs_db, &txn, &prefix, nonce)? {
            Some(key) => Ok(self.rootnet_msgs_db.get(&txn, &key)?),
            None => Ok(None),
        }
    }

    fn add_rootnet_msg(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        msg: RootnetMessage,
    ) -> Result<(), DbError> {
        let key = rootnet_msgs_key(subnet_id, msg.block_height(), msg.nonce());
        let prefix = rootnet_msgs_prefix(subnet_id);
        check_next_key(&self.rootnet_msgs_db, txn, &prefix, &key, msg.nonce(), 0)?;
        trace!("Add rootnet msg: {msg:#?}");
        self.rootnet_msgs_db.put(txn, &key, &msg)?;
        Ok(())
    }

    // Checkpoints

    fn get_checkpoint(
        &self,
        subnet_id: SubnetId,
        number: u64,
    ) -> Result<Option<SubnetCheckpoint>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_checkpoint_txn(&txn, subnet_id, number)
    }

    fn get_checkpoint_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        number: u64,
    ) -> Result<Option<SubnetCheckpoint>, DbError> {
        let key = checkpoints_key(subnet_id, number);
        let checkpoint = self.checkpoints_db.get(txn, &key)?;
        Ok(checkpoint)
    }

    fn save_checkpoint(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        checkpoint: &SubnetCheckpoint,
        number: u64,
    ) -> Result<(), DbError> {
        let key = checkpoints_key(subnet_id, number);
        self.checkpoints_db.put(txn, &key, checkpoint)?;
        Ok(())
    }

    // Transaction storage

    fn get_transaction(&self, txid: &Txid) -> Result<Option<bitcoin::Transaction>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_transaction_txn(&txn, txid)
    }

    fn get_transaction_txn(
        &self,
        txn: &RoTxn,
        txid: &Txid,
    ) -> Result<Option<bitcoin::Transaction>, DbError> {
        let key = transaction_key(txid);

        match self.transactions_db.get(txn, &key)? {
            Some(tx_bytes) => Ok(Some(deserialize_transaction(&tx_bytes)?)),
            None => Ok(None),
        }
    }

    fn get_transactions_txn(&self, txn: &RoTxn) -> Result<Vec<bitcoin::Transaction>, DbError> {
        self.transactions_db
            .iter(txn)?
            .map(|entry| deserialize_transaction(&entry?.1))
            .collect()
    }

    fn save_transaction(&self, txn: &mut RwTxn, tx: &bitcoin::Transaction) -> Result<(), DbError> {
        let txid = tx.compute_txid();
        let key = transaction_key(&txid);

        let mut tx = tx.clone();
        tx.input
            .iter_mut()
            .for_each(|input| input.witness = bitcoin::Witness::new());
        let tx_bytes = bitcoin::consensus::serialize(&tx);
        self.transactions_db.put(txn, &key, &tx_bytes)?;

        Ok(())
    }

    fn delete_transaction(&self, txn: &mut RwTxn, txid: &Txid) -> Result<(), DbError> {
        self.transactions_db.delete(txn, &transaction_key(txid))?;
        let (first, end) = (
            format!("{SAVED_OUTPUT_SPEND_KEY}{txid}:"),
            format!("{SAVED_OUTPUT_SPEND_KEY}{txid};"),
        );
        let range = (
            Bound::Included(first.as_str()),
            Bound::Excluded(end.as_str()),
        );
        self.saved_output_spends_db.delete_range(txn, &range)?;
        Ok(())
    }

    fn get_saved_output_spend_txn(
        &self,
        txn: &RoTxn,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<Spend>, DbError> {
        Ok(self
            .saved_output_spends_db
            .get(txn, &saved_output_spend_key(outpoint))?)
    }

    fn put_saved_output_spend(
        &self,
        txn: &mut RwTxn,
        outpoint: &bitcoin::OutPoint,
        spend: &Spend,
    ) -> Result<(), DbError> {
        self.saved_output_spends_db
            .put(txn, &saved_output_spend_key(outpoint), spend)?;
        Ok(())
    }

    // Committees

    fn get_committee(
        &self,
        subnet_id: SubnetId,
        committee_number: u64,
    ) -> Result<Option<SubnetCommittee>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_committee_txn(&txn, subnet_id, committee_number)
    }

    fn get_committee_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        committee_number: u64,
    ) -> Result<Option<SubnetCommittee>, DbError> {
        let key = committee_key(subnet_id, committee_number);
        let committee = self.committee_db.get(txn, &key)?;
        Ok(committee)
    }

    fn save_committee(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        committee_number: u64,
        committee: &SubnetCommittee,
    ) -> Result<(), DbError> {
        let key = committee_key(subnet_id, committee_number);
        self.committee_db.put(txn, &key, committee)?;
        Ok(())
    }

    fn get_epoch_committee_number(
        &self,
        subnet_id: SubnetId,
        epoch: u64,
    ) -> Result<Option<u64>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_epoch_committee_number_txn(&txn, subnet_id, epoch)
    }

    fn get_epoch_committee_number_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        epoch: u64,
    ) -> Result<Option<u64>, DbError> {
        let db = self.epoch_committees_db;
        Ok(db.get(txn, &epoch_committee_key(subnet_id, epoch))?)
    }

    fn save_epoch_committee_number(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        epoch: u64,
        committee_number: u64,
    ) -> Result<(), DbError> {
        let db = self.epoch_committees_db;
        db.put(
            txn,
            &epoch_committee_key(subnet_id, epoch),
            &committee_number,
        )?;
        Ok(())
    }

    // Stake changes

    fn get_stake_change(
        &self,
        subnet_id: SubnetId,
        configuration_number: u64,
    ) -> Result<Option<StakeChangeRequest>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_stake_change_txn(&txn, subnet_id, configuration_number)
    }

    fn get_stake_change_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        configuration_number: u64,
    ) -> Result<Option<StakeChangeRequest>, DbError> {
        let prefix = stake_changes_prefix(subnet_id);
        match numbered_key(&self.stake_changes_db, txn, &prefix, configuration_number)? {
            Some(key) => Ok(self.stake_changes_db.get(txn, &key)?),
            None => Ok(None),
        }
    }

    fn get_all_stake_changes(
        &self,
        subnet_id: SubnetId,
    ) -> Result<Vec<StakeChangeRequest>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_all_stake_changes_txn(&txn, subnet_id)
    }

    fn get_all_stake_changes_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Vec<StakeChangeRequest>, DbError> {
        let prefix = stake_changes_prefix(subnet_id);

        let changes_iter = self.stake_changes_db.prefix_iter(txn, &prefix)?;

        let changes = changes_iter
            .map(|res| res.map(|(_, change)| change))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(changes)
    }

    fn get_unconfirmed_stake_changes(
        &self,
        subnet_id: SubnetId,
    ) -> Result<Vec<StakeChangeRequest>, DbError> {
        let prefix = stake_changes_prefix(subnet_id);
        let txn = self.env.read_txn()?;

        // Confirmation goes in number order: the unconfirmed changes are the last ones.
        let changes_iter = self.stake_changes_db.rev_prefix_iter(&txn, &prefix)?;

        let mut changes = changes_iter
            .map(|res| res.map(|(_, change)| change))
            .take_while(|res| {
                res.as_ref()
                    .map_or(true, |change| change.checkpoint_block_height.is_none())
            })
            .collect::<Result<Vec<_>, _>>()?;
        changes.reverse();

        Ok(changes)
    }

    /// Returns all stake changes for a given subnet
    /// for a given height
    fn get_stake_changes_by_height(
        &self,
        subnet_id: SubnetId,
        block_height: u64,
    ) -> Result<Vec<StakeChangeRequest>, DbError> {
        let prefix = stake_changes_height_prefix(subnet_id, block_height);
        let txn = self.env.read_txn()?;

        let changes_iter = self.stake_changes_db.prefix_iter(&txn, &prefix)?;

        let changes = changes_iter
            .map(|res| res.map(|(_, change)| change))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(changes)
    }

    fn get_last_stake_change_configuration_number(
        &self,
        subnet_id: SubnetId,
    ) -> Result<u64, DbError> {
        let txn = self.env.read_txn()?;
        self.get_last_stake_change_configuration_number_txn(&txn, subnet_id)
    }

    fn get_last_stake_change_configuration_number_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<u64, DbError> {
        let last = last_key(
            &self.stake_changes_db,
            txn,
            &stake_changes_prefix(subnet_id),
        )?;
        match last {
            Some(key) => number_in_key(&key),
            None => Ok(GENESIS_COMMITTEE_CONF_NUM),
        }
    }

    fn get_next_stake_change_configuration_number(
        &self,
        subnet_id: SubnetId,
    ) -> Result<u64, DbError> {
        let txn = self.env.read_txn()?;
        self.get_next_stake_change_configuration_number_txn(&txn, subnet_id)
    }

    fn get_next_stake_change_configuration_number_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<u64, DbError> {
        let last_number = self.get_last_stake_change_configuration_number_txn(txn, subnet_id)?;
        Ok(last_number + 1)
    }

    fn add_stake_change(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        stake_change: StakeChangeRequest,
    ) -> Result<(), DbError> {
        let number = stake_change.configuration_number;
        let key = stake_change_key(subnet_id, stake_change.block_height, number);
        let prefix = stake_changes_prefix(subnet_id);
        let first = GENESIS_COMMITTEE_CONF_NUM + 1;
        check_next_key(&self.stake_changes_db, txn, &prefix, &key, number, first)?;
        trace!("Add stake change: {stake_change:#?}");
        self.stake_changes_db.put(txn, &key, &stake_change)?;
        Ok(())
    }

    fn confirm_stake_changes(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        max_configuration_number: u64,
        confirmed_block_height: u64,
        confirmed_block_hash: BlockHash,
    ) -> Result<(Option<StakeChangeRequest>, Vec<StakeChangeRequest>), DbError> {
        // Confirmation goes in number order: the unconfirmed changes are the last ones.
        let prefix = stake_changes_prefix(subnet_id);
        let mut unconfirmed = Vec::new();
        for entry in self.stake_changes_db.rev_prefix_iter(txn, &prefix)? {
            let (key, change) = entry?;
            if change.checkpoint_block_height.is_some() {
                break;
            }
            if change.configuration_number <= max_configuration_number {
                unconfirmed.push((key.to_owned(), change));
            }
        }

        let mut confirmed_changes = Vec::with_capacity(unconfirmed.len());
        for (key, mut change) in unconfirmed.into_iter().rev() {
            change.checkpoint_block_height = Some(confirmed_block_height);
            change.checkpoint_block_hash = Some(confirmed_block_hash);
            self.stake_changes_db.put(txn, &key, &change)?;
            confirmed_changes.push(change);
        }

        Ok((confirmed_changes.last().cloned(), confirmed_changes))
    }

    fn add_kill_request(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        kill_request: KillRequest,
    ) -> Result<(), DbError> {
        let key = kill_request_key(subnet_id, kill_request.block_height, kill_request.txid);
        self.kill_requests_db
            .put(txn, &key, &kill_request)
            .map_err(|e| e.into())
    }

    fn get_valid_kill_requests(
        &self,
        subnet_id: SubnetId,
        current_block_height: u64,
    ) -> Result<Vec<KillRequest>, DbError> {
        let rtxn = self.env.read_txn().map_err(DbError::HeedError)?;
        let kill_requests =
            self.get_valid_kill_requests_txn(&rtxn, subnet_id, current_block_height)?;
        rtxn.commit().map_err(DbError::HeedError)?;
        Ok(kill_requests)
    }

    fn get_valid_kill_requests_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        current_block_height: u64,
    ) -> Result<Vec<KillRequest>, DbError> {
        let prefix = kill_requests_prefix(subnet_id);
        let mut kill_requests = Vec::new();

        // Calculate the minimum valid block height
        let min_valid_height = current_block_height.saturating_sub(KILL_REQUEST_VALID_BLOCKS);

        for item in self.kill_requests_db.prefix_iter(txn, &prefix)? {
            let (_key, kill_request) = item?;

            // Only include kill requests that are still valid (not too old)
            if kill_request.block_height >= min_valid_height {
                kill_requests.push(kill_request);
            }
        }

        Ok(kill_requests)
    }

    fn add_ue_collateral(&self, txn: &mut RwTxn, collateral: &UeCollateral) -> Result<(), DbError> {
        let db = self.ue_collaterals_db;
        let key = ue_collateral_key(
            collateral.subnet_id,
            collateral.join_txid,
            &collateral.pubkey,
        );
        db.put(txn, &key, collateral)?;
        db.put(txn, &ue_outpoint_key(&collateral.outpoint), collateral)?;
        Ok(())
    }

    fn get_ue_collateral(
        &self,
        subnet_id: SubnetId,
        join_txid: Txid,
        pubkey: &XOnlyPublicKey,
    ) -> Result<Option<UeCollateral>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_ue_collateral_txn(&txn, subnet_id, join_txid, pubkey)
    }

    fn get_ue_collateral_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        join_txid: Txid,
        pubkey: &XOnlyPublicKey,
    ) -> Result<Option<UeCollateral>, DbError> {
        let db = self.ue_collaterals_db;
        let key = ue_collateral_key(subnet_id, join_txid, pubkey);
        Ok(db.get(txn, &key)?)
    }

    fn get_ue_collaterals(&self, subnet_id: SubnetId) -> Result<Vec<UeCollateral>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_ue_collaterals_txn(&txn, subnet_id)
    }

    fn get_ue_collaterals_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Vec<UeCollateral>, DbError> {
        self.ue_collaterals_with_prefix(txn, &ue_collaterals_prefix(subnet_id))
    }

    fn get_all_ue_collaterals(&self) -> Result<Vec<UeCollateral>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_all_ue_collaterals_txn(&txn)
    }

    fn get_all_ue_collaterals_txn(&self, txn: &RoTxn) -> Result<Vec<UeCollateral>, DbError> {
        self.ue_collaterals_with_prefix(txn, UE_COLLATERALS_KEY)
    }

    fn get_ue_collateral_by_outpoint(
        &self,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<UeCollateral>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_ue_collateral_by_outpoint_txn(&txn, outpoint)
    }

    fn get_ue_collateral_by_outpoint_txn(
        &self,
        txn: &RoTxn,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<UeCollateral>, DbError> {
        let db = self.ue_collaterals_db;
        Ok(db.get(txn, &ue_outpoint_key(outpoint))?)
    }

    fn set_ue_collateral_spent(
        &self,
        txn: &mut RwTxn,
        outpoint: &bitcoin::OutPoint,
        spend: Spend,
    ) -> Result<(), DbError> {
        let db = self.ue_collaterals_db;
        let outpoint_key = ue_outpoint_key(outpoint);
        let mut collateral = db
            .get(txn, &outpoint_key)?
            .ok_or_else(|| DbError::KeyValueNotFound(outpoint_key.clone()))?;
        collateral.spent = Some(spend);
        db.put(txn, &outpoint_key, &collateral)?;
        db.put(
            txn,
            &ue_collateral_key(
                collateral.subnet_id,
                collateral.join_txid,
                &collateral.pubkey,
            ),
            &collateral,
        )?;
        Ok(())
    }

    fn get_fund_utxo_txn(
        &self,
        txn: &RoTxn,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<FundUtxo>, DbError> {
        Ok(self.fund_utxos_db.get(txn, &fund_outpoint_key(outpoint))?)
    }

    fn put_fund_utxo(&self, txn: &mut RwTxn, record: &FundUtxo) -> Result<(), DbError> {
        let db = self.fund_utxos_db;
        db.put(txn, &fund_outpoint_key(&record.outpoint), record)?;
        db.put(
            txn,
            &fund_utxo_key(record.subnet_id, &record.outpoint),
            record,
        )?;
        Ok(())
    }

    fn add_eots_commitment(
        &self,
        txn: &mut RwTxn,
        record: &EotsCommitmentRecord,
    ) -> Result<(), DbError> {
        let db = self.eots_commitments_db;
        let key = eots_commitment_key(record.subnet_id, &record.pk_eots, record.commitment.start);
        db.put(txn, &key, record)?;
        Ok(())
    }

    fn delete_eots_commitment(
        &self,
        txn: &mut RwTxn,
        subnet_id: SubnetId,
        pk_eots: &XOnlyPublicKey,
        start: u64,
    ) -> Result<(), DbError> {
        self.eots_commitments_db
            .delete(txn, &eots_commitment_key(subnet_id, pk_eots, start))?;
        Ok(())
    }

    fn get_eots_records(
        &self,
        subnet_id: SubnetId,
        after_block_height: Option<u64>,
        max_block_height: Option<u64>,
    ) -> Result<(u64, Option<EotsRecords>), DbError> {
        let txn = self.env.read_txn()?;
        let processed = self
            .monitor_info
            .get(&txn, LAST_PROCESSED_BLOCK_KEY)?
            .map_or(0, |info| info.last_processed_block);
        let Some(state) = self.subnet_db.get(&txn, &subnet_state_key(subnet_id))? else {
            return Ok((processed, None));
        };
        let block_height = max_block_height.map_or(processed, |max| max.min(processed));

        let mut checkpoint = None;
        if let Some(mut number) = state.last_checkpoint_number {
            loop {
                match self
                    .checkpoints_db
                    .get(&txn, &checkpoints_key(subnet_id, number))?
                {
                    Some(c) if c.block_height <= block_height => {
                        checkpoint = Some(c);
                        break;
                    }
                    _ if number == 0 => break,
                    _ => number -= 1,
                }
            }
        }

        // Every EOTS key is recorded with its first commitment: no new commitment, no new key
        let mut keys = Vec::new();
        if after_block_height.is_none_or(|after| after < block_height) {
            let mut commitments: std::collections::BTreeMap<_, Vec<EotsCommitmentRecord>> =
                std::collections::BTreeMap::new();
            let prefix = eots_commitments_subnet_prefix(subnet_id);
            for item in self.eots_commitments_db.prefix_iter(&txn, &prefix)? {
                let (_key, record): (_, EotsCommitmentRecord) = item?;
                if after_block_height.is_none_or(|after| record.block_height > after)
                    && record.block_height <= block_height
                {
                    commitments.entry(record.pk_eots).or_default().push(record);
                }
            }
            if !commitments.is_empty() {
                let prefix = ue_collaterals_prefix(subnet_id);
                for item in self.ue_collaterals_db.prefix_iter(&txn, &prefix)? {
                    let (_key, collateral): (_, UeCollateral) = item?;
                    if let Some(records) = commitments.remove(&collateral.pk_eots) {
                        keys.push((collateral.pubkey, collateral.pk_eots, records));
                    }
                }
                keys.sort_by_key(|(pubkey, _, _)| *pubkey);
            }
        }
        Ok((
            processed,
            Some(EotsRecords {
                block_height,
                keys,
                checkpoint,
            }),
        ))
    }

    fn get_eots_commitments(
        &self,
        subnet_id: SubnetId,
        pk_eots: &XOnlyPublicKey,
    ) -> Result<Vec<EotsCommitmentRecord>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_eots_commitments_txn(&txn, subnet_id, pk_eots)
    }

    fn get_eots_commitments_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        pk_eots: &XOnlyPublicKey,
    ) -> Result<Vec<EotsCommitmentRecord>, DbError> {
        let db = self.eots_commitments_db;
        let prefix = eots_commitments_prefix(subnet_id, pk_eots);
        let mut records = Vec::new();
        for item in db.prefix_iter(txn, &prefix)? {
            let (_key, record) = item?;
            records.push(record);
        }
        Ok(records)
    }

    fn get_eots_commitments_of_key(
        &self,
        pk_eots: &XOnlyPublicKey,
    ) -> Result<Vec<EotsCommitmentRecord>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_eots_commitments_of_key_txn(&txn, pk_eots)
    }

    fn get_eots_commitments_of_key_txn(
        &self,
        txn: &RoTxn,
        pk_eots: &XOnlyPublicKey,
    ) -> Result<Vec<EotsCommitmentRecord>, DbError> {
        let db = self.eots_commitments_db;
        let mut records = Vec::new();
        for item in db.prefix_iter(txn, EOTS_COMMITMENTS_KEY)? {
            let (_key, record): (_, EotsCommitmentRecord) = item?;
            if record.pk_eots == *pk_eots {
                records.push(record);
            }
        }
        Ok(records)
    }

    fn add_slash_presigs(
        &self,
        txn: &mut RwTxn,
        record: &SlashPresigRecord,
    ) -> Result<(), DbError> {
        let db = self.slash_presigs_db;
        let key = slash_presigs_key(record.subnet_id, &record.outpoint);
        db.put(txn, &key, record)?;
        Ok(())
    }

    fn get_slash_presigs(
        &self,
        subnet_id: SubnetId,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<SlashPresigRecord>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_slash_presigs_txn(&txn, subnet_id, outpoint)
    }

    fn get_slash_presigs_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
        outpoint: &bitcoin::OutPoint,
    ) -> Result<Option<SlashPresigRecord>, DbError> {
        let db = self.slash_presigs_db;
        let key = slash_presigs_key(subnet_id, outpoint);
        Ok(db.get(txn, &key)?)
    }

    fn get_all_slash_presigs(
        &self,
        subnet_id: SubnetId,
    ) -> Result<Vec<SlashPresigRecord>, DbError> {
        let txn = self.env.read_txn()?;
        self.get_all_slash_presigs_txn(&txn, subnet_id)
    }

    fn get_all_slash_presigs_txn(
        &self,
        txn: &RoTxn,
        subnet_id: SubnetId,
    ) -> Result<Vec<SlashPresigRecord>, DbError> {
        let db = self.slash_presigs_db;
        let prefix = slash_presigs_prefix(subnet_id);
        let mut records = Vec::new();
        for item in db.prefix_iter(txn, &prefix)? {
            let (_key, record) = item?;
            records.push(record);
        }
        Ok(records)
    }

    fn get_token_balance(
        &self,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
        holder_subnet_id: SubnetId,
    ) -> Result<alloy_primitives::U256, DbError> {
        let txn = self.env.read_txn()?;
        self.get_token_balance_txn(&txn, home_subnet_id, home_token_address, holder_subnet_id)
    }

    fn get_token_balance_txn(
        &self,
        txn: &RoTxn,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
        holder_subnet_id: SubnetId,
    ) -> Result<alloy_primitives::U256, DbError> {
        let key = token_balance_key(home_subnet_id, home_token_address, holder_subnet_id);
        match self.token_balances_db.get(txn, &key)? {
            Some(balance) => Ok(balance),
            None => Ok(alloy_primitives::U256::ZERO),
        }
    }

    fn set_token_balance(
        &self,
        txn: &mut RwTxn,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
        holder_subnet_id: SubnetId,
        balance: alloy_primitives::U256,
        height: u64,
    ) -> Result<(), DbError> {
        let key = token_balance_key(home_subnet_id, home_token_address, holder_subnet_id);
        self.token_balances_db.put(txn, &key, &balance)?;
        put_at(&self.history_db, txn, &key, height, &balance)
    }

    fn get_token_supply_txn(
        &self,
        txn: &RoTxn,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
    ) -> Result<alloy_primitives::U256, DbError> {
        let prefix = format!(
            "{}{}:{}:",
            TOKEN_BALANCE_KEY, home_subnet_id, home_token_address
        );
        let mut supply = alloy_primitives::U256::ZERO;
        for item in self.token_balances_db.prefix_iter(txn, &prefix)? {
            let (_key, balance) = item?;
            supply += balance;
        }
        Ok(supply)
    }

    fn is_token_registered_txn(
        &self,
        txn: &RoTxn,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
    ) -> Result<bool, DbError> {
        let key = token_registration_key(home_subnet_id, home_token_address);
        Ok(self.token_registrations_db.get(txn, &key)?.is_some())
    }

    fn set_token_registered(
        &self,
        txn: &mut RwTxn,
        home_subnet_id: SubnetId,
        home_token_address: alloy_primitives::Address,
        height: u64,
    ) -> Result<(), DbError> {
        let key = token_registration_key(home_subnet_id, home_token_address);
        self.token_registrations_db.put(txn, &key, &height)?;
        Ok(())
    }
}

#[derive(Error, Debug)]
pub enum DbError {
    /// Database environment not found and cannot be created in read-only mode
    #[error("Database environment {0} not found and cannot be created in read-only mode")]
    DbEnvironmentNotFound(String),

    /// LMDB database not found and cannot be created in read-only mode
    #[error("Database {0} not found and cannot be created in read-only mode")]
    DbNotFound(String),

    #[error("Value not found for key {0}")]
    KeyValueNotFound(String),

    #[error("Key {0} could not be modified: {1}")]
    KeyModificationError(String, String),

    /// Generic error that can be returned by our database
    #[error("{0}")]
    InvalidChange(String),

    #[error(transparent)]
    IoError(#[from] io::Error),

    #[error(transparent)]
    HeedError(#[from] heed::Error),

    #[error("Type conversion error: {0}")]
    TypeConversionError(String),

    #[error("Bitcoin height {requested} is not processed: last processed {processed}")]
    NotProcessed { requested: u64, processed: u64 },
}

#[cfg(test)]
pub mod tests;
