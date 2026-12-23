use super::*;
use crate::collateral::process_join_ue;
use crate::db::{
    SlashPresigRecord, Spend, SubnetCommittee, SubnetValidator, SubnetValidators, UeCollateral,
};
use crate::ipc_lib::{IpcCrossSubnetErcTransfer, IpcCrossSubnetTransfer, IpcMessage};
use crate::test_utils::{
    checked, create, create_rand_blockhash, create_rand_eth_addr, create_rand_txid, create_test_db,
    database, generate_subnet, generate_subnet_id, generate_xonly_pubkeys, pubkey, rotation,
    secret, slash_entry, subnet, txids, EpochZeroFixture, Gate, WalletRpc,
};
use base64::Engine;
use bitcoin::{key::Secp256k1, Address, Amount, BlockHash, OutPoint, Txid};
use bitcoincore_rpc::{json::ListUnspentResultEntry, jsonrpc};
use jsonrpc_v2::{Data, Params};
use std::str::FromStr;
use std::sync::Arc;

#[test]
fn latest_checkpoint_at_a_bitcoin_height_waits_for_the_monitor() {
    let db = create_test_db();
    let mut subnet = generate_subnet(3);
    subnet.last_checkpoint_number = Some(1);
    let subnet_id = subnet.id;
    let checkpoint = |number: u64, block_height: u64| db::SubnetCheckpoint {
        checkpoint_number: number,
        checkpoint_hash: bitcoin::hashes::sha256::Hash::all_zeros(),
        checkpoint_height: 10 * (number + 1),
        block_height,
        txid: create_rand_txid(),
        batch_transfer_txid: None,
        batch_transfer_block_height: None,
        signed_committee_number: 0,
        next_committee_number: 0,
        next_configuration_number: 0,
        is_kill_checkpoint: false,
        epoch: 1,
        is_rotation_checkpoint: false,
    };
    let mut wtxn = db.write_txn().unwrap();
    db.save_subnet_state(&mut wtxn, subnet_id, &subnet, 0)
        .unwrap();
    db.save_checkpoint(&mut wtxn, subnet_id, &checkpoint(0, 100), 0)
        .unwrap();
    db.save_checkpoint(&mut wtxn, subnet_id, &checkpoint(1, 120), 1)
        .unwrap();
    wtxn.commit().unwrap();
    let mut txn = db.write_txn().unwrap();
    db.set_last_processed_block(&mut txn, 125).unwrap();
    txn.commit().unwrap();

    let at = |height: Option<u64>| latest_checkpoint_at(&db, subnet_id, None, height);
    // Processed heights answer by the height alone
    assert_eq!(at(Some(110)).unwrap().unwrap().checkpoint_number, 0);
    assert_eq!(at(Some(120)).unwrap().unwrap().checkpoint_number, 1);
    assert_eq!(at(Some(125)).unwrap().unwrap().checkpoint_number, 1);
    assert!(at(Some(99)).unwrap().is_none());
    assert_eq!(at(None).unwrap().unwrap().checkpoint_number, 1);
    // A Bitcoin height not yet processed is refused, not answered with checkpoint 1
    assert!(matches!(
        at(Some(126)),
        Err(RpcError::MonitorBehind {
            requested: 126,
            processed: 125
        })
    ));
    // Once that height is processed, the same question has an answer
    let mut txn = db.write_txn().unwrap();
    db.set_last_processed_block(&mut txn, 126).unwrap();
    txn.commit().unwrap();
    assert_eq!(at(Some(126)).unwrap().unwrap().checkpoint_number, 1);
    // Without a Bitcoin height the processed height does not matter
    let mut txn = db.write_txn().unwrap();
    db.set_last_processed_block(&mut txn, 0).unwrap();
    txn.commit().unwrap();
    assert_eq!(at(None).unwrap().unwrap().checkpoint_number, 1);
    assert_eq!(
        latest_checkpoint_at(&db, subnet_id, Some(0), None)
            .unwrap()
            .unwrap()
            .checkpoint_number,
        0
    );
}

#[test]
fn eots_records_hold_what_was_recorded_above_a_height_and_at_or_below_the_answer_height() {
    let db = create_test_db();
    let mut subnet = generate_subnet(3);
    subnet.last_checkpoint_number = Some(0);
    let subnet_id = subnet.id;
    let checkpoint = db::SubnetCheckpoint {
        checkpoint_number: 0,
        checkpoint_hash: bitcoin::hashes::sha256::Hash::all_zeros(),
        checkpoint_height: 10,
        block_height: 21,
        txid: create_rand_txid(),
        batch_transfer_txid: None,
        batch_transfer_block_height: None,
        signed_committee_number: 0,
        next_committee_number: 0,
        next_configuration_number: 0,
        is_kill_checkpoint: false,
        epoch: 1,
        is_rotation_checkpoint: false,
    };
    let mut wtxn = db.write_txn().unwrap();
    db.save_subnet_state(&mut wtxn, subnet_id, &subnet, 0)
        .unwrap();
    db.save_checkpoint(&mut wtxn, subnet_id, &checkpoint, 0)
        .unwrap();
    // Validators 1 to 3 join at Bitcoin heights 21 to 23
    for n in 1..=3u8 {
        let join_txid = create_rand_txid();
        db.add_ue_collateral(
            &mut wtxn,
            &UeCollateral {
                subnet_id,
                pubkey: pubkey(n),
                outpoint: bitcoin::OutPoint::new(join_txid, 1),
                value: bitcoin::Amount::from_sat(1_000_000),
                timeout: 1_000,
                pk_eots: pubkey(20 + n),
                committee_number: 0,
                ip: "127.0.0.1:8080".parse().unwrap(),
                backup_address: crate::test_utils::create_rand_addr().into_unchecked(),
                join_txid,
                accepted_height: 20 + u64::from(n),
                spent: None,
            },
        )
        .unwrap();
        db.add_eots_commitment(
            &mut wtxn,
            &db::EotsCommitmentRecord {
                subnet_id,
                pk_eots: pubkey(20 + n),
                commitment: crate::eots::EotsNonceCommitment {
                    start: 1,
                    count: 100,
                    root: [n; 32],
                },
                block_height: 20 + u64::from(n),
                txid: join_txid,
            },
        )
        .unwrap();
    }
    wtxn.commit().unwrap();
    // The join at 23 is written, its Bitcoin block not processed yet
    let mut txn = db.write_txn().unwrap();
    db.set_last_processed_block(&mut txn, 22).unwrap();
    txn.commit().unwrap();

    let at =
        |after: Option<u64>, max: Option<u64>| eots_records_at(&db, subnet_id, after, max).unwrap();
    let validators = |records: &GetEotsRecordsResponse| {
        records
            .eots_keys
            .iter()
            .map(|k| k.pubkey)
            .collect::<Vec<_>>()
    };
    let all = at(None, None);
    assert_eq!(all.block_height, 22);
    let mut expected = vec![pubkey(1), pubkey(2)];
    expected.sort();
    assert_eq!(validators(&all), expected);
    assert_eq!(all.checkpoint.unwrap().checkpoint_number, 0);
    let second = all
        .eots_keys
        .iter()
        .find(|k| k.pubkey == pubkey(2))
        .unwrap();
    assert_eq!(second.pk_eots, pubkey(22));
    assert_eq!(second.commitments.len(), 1);
    assert_eq!(second.commitments[0].block_height, 22);
    assert_eq!(second.commitments[0].root, hex::encode([2u8; 32]));

    assert_eq!(validators(&at(Some(21), None)), [pubkey(2)]);
    assert!(at(Some(22), None).eots_keys.is_empty());
    let earlier = at(None, Some(21));
    assert_eq!(earlier.block_height, 21);
    assert_eq!(validators(&earlier), [pubkey(1)]);
    assert!(earlier.checkpoint.is_some());
    assert!(at(None, Some(20)).checkpoint.is_none());
}

#[test]
fn eots_records_at_a_bitcoin_height_wait_for_the_monitor() {
    let db = create_test_db();
    let subnet = generate_subnet(3);
    let mut txn = db.write_txn().unwrap();
    db.set_last_processed_block(&mut txn, 125).unwrap();
    txn.commit().unwrap();
    // No state of the subnet is recorded yet: the height is not processed, the subnet is not missing
    assert!(matches!(
        eots_records_at(&db, subnet.id, None, Some(126)),
        Err(RpcError::MonitorBehind {
            requested: 126,
            processed: 125
        })
    ));
    assert!(matches!(
        eots_records_at(&db, subnet.id, None, Some(125)),
        Err(RpcError::InvalidParams(_))
    ));
    let mut wtxn = db.write_txn().unwrap();
    db.save_subnet_state(&mut wtxn, subnet.id, &subnet, 0)
        .unwrap();
    wtxn.commit().unwrap();
    assert!(matches!(
        eots_records_at(&db, subnet.id, None, Some(126)),
        Err(RpcError::MonitorBehind {
            requested: 126,
            processed: 125
        })
    ));
    assert_eq!(
        eots_records_at(&db, subnet.id, None, Some(125))
            .unwrap()
            .block_height,
        125
    );
}

#[test]
fn carried_entries_keep_complete_valid_ones_only() {
    use crate::collateral::{self, CollateralScript};
    use crate::slash::{sign_slash, PostedSlashSignatures};
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let db = create_test_db();
    let subnet_id = generate_subnet_id();
    let keys = (1u8..9)
        .map(|seed| bitcoin::secp256k1::SecretKey::from_slice(&[seed; 32]).unwrap())
        .collect::<Vec<_>>();
    let pks = keys
        .iter()
        .map(|k| k.x_only_public_key(&secp).0)
        .collect::<Vec<_>>();
    // A subnet created with a whitelist of three keys, min 2: configuration 0 has threshold 2
    let genesis = db::SubnetGenesisInfo {
        subnet_id,
        create_subnet_msg: IpcCreateSubnetMsg {
            min_validator_stake: bitcoin::Amount::from_sat(10_000),
            power_unit_exponent: 4,
            min_validators: 2,
            bottomup_check_period: 10,
            active_validators_limit: 10,
            min_cross_msg_fee: bitcoin::Amount::from_sat(1),
            whitelist: vec![pks[0], pks[1], pks[2]],
            epoch_length: 10,
            min_timeout: 1,
            max_timeout: 1000,
            min_deposit: bitcoin::Amount::from_sat(330),
            kill_vote_period: 36,
            kill_delay_period: 5,
        },
        create_msg_block_height: 1,
        bootstrapped: false,
        genesis_block_height: None,
        genesis_validators: vec![],
    };
    let record = UeCollateral {
        subnet_id,
        pubkey: pks[3],
        outpoint: bitcoin::OutPoint::new(create_rand_txid(), 1),
        value: bitcoin::Amount::from_sat(1_000_000),
        timeout: 1_000,
        pk_eots: pks[0],
        committee_number: 0,
        ip: "127.0.0.1:8080".parse().unwrap(),
        backup_address: crate::test_utils::create_rand_addr().into_unchecked(),
        join_txid: create_rand_txid(),
        accepted_height: 0,
        spent: None,
    };
    let mut wtxn = db.write_txn().unwrap();
    db.save_subnet_genesis_info(&mut wtxn, subnet_id, &genesis)
        .unwrap();
    db.add_ue_collateral(&mut wtxn, &record).unwrap();
    wtxn.commit().unwrap();
    let script: CollateralScript =
        collateral::collateral_script_of(&db, &db.read_txn().unwrap(), &record).unwrap();
    let sign = |k: &bitcoin::secp256k1::SecretKey| {
        sign_slash(
            &secp,
            &script,
            record.outpoint,
            record.value,
            &k.keypair(&secp),
        )
        .unwrap()
    };
    let (s0, s1) = (sign(&keys[0]), sign(&keys[1]));
    let mut bad = sign(&keys[2]);
    bad.1[1][0] ^= 1;
    // Posted without their signers, in any order: each resolves to the key it verifies for.
    // Two valid of three: carried with the valid ones only, in index order; one valid: left out
    let posted = vec![PostedSlashSignatures::new(
        record.outpoint,
        vec![s1.1, bad.1, s0.1, s1.1],
    )];
    let carried = carried_slash_entries(&db, &db.read_txn().unwrap(), subnet_id, &posted, u64::MAX);
    assert_eq!(carried.len(), 1);
    assert_eq!(carried[0].signatures, vec![s0, s1]);
    assert!(s0.0 < s1.0);
    let posted = vec![PostedSlashSignatures::new(
        record.outpoint,
        vec![s0.1, bad.1],
    )];
    assert!(
        carried_slash_entries(&db, &db.read_txn().unwrap(), subnet_id, &posted, u64::MAX)
            .is_empty()
    );
    // An unknown output is left out; a slashable one is carried again
    let mut unknown = PostedSlashSignatures::new(record.outpoint, vec![s0.1, s1.1]);
    unknown.vout = 3;
    assert!(carried_slash_entries(
        &db,
        &db.read_txn().unwrap(),
        subnet_id,
        &[unknown],
        u64::MAX
    )
    .is_empty());
    let mut wtxn = db.write_txn().unwrap();
    db.add_slash_presigs(
        &mut wtxn,
        &db::SlashPresigRecord {
            subnet_id,
            outpoint: record.outpoint,
            signatures: vec![s0, s1],
            block_height: 5,
            batch_transfer_txid: create_rand_txid(),
        },
    )
    .unwrap();
    wtxn.commit().unwrap();
    let posted = vec![PostedSlashSignatures::new(
        record.outpoint,
        vec![s0.1, s1.1],
    )];
    assert_eq!(
        carried_slash_entries(&db, &db.read_txn().unwrap(), subnet_id, &posted, u64::MAX).len(),
        1
    );

    // A second collateral whose join is in an earlier block comes first, whatever its outpoint
    let older = UeCollateral {
        pubkey: pks[4],
        accepted_height: 10,
        outpoint: bitcoin::OutPoint::new(bitcoin::Txid::from_byte_array([0xff; 32]), 1),
        pk_eots: pks[5],
        join_txid: create_rand_txid(),
        ..record.clone()
    };
    let newer = UeCollateral {
        pubkey: pks[6],
        accepted_height: 20,
        outpoint: bitcoin::OutPoint::new(bitcoin::Txid::from_byte_array([0x00; 32]), 1),
        pk_eots: pks[7],
        join_txid: create_rand_txid(),
        ..record.clone()
    };
    let mut wtxn = db.write_txn().unwrap();
    for (collateral, block_height) in [(&older, 10), (&newer, 20)] {
        db.add_ue_collateral(&mut wtxn, collateral).unwrap();
        db.add_eots_commitment(
            &mut wtxn,
            &db::EotsCommitmentRecord {
                subnet_id,
                pk_eots: collateral.pk_eots,
                commitment: crate::eots::EotsNonceCommitment {
                    start: 1,
                    count: 1,
                    root: [0; 32],
                },
                block_height,
                txid: collateral.join_txid,
            },
        )
        .unwrap();
    }
    wtxn.commit().unwrap();
    let entry_of = |collateral: &UeCollateral| {
        let script =
            collateral::collateral_script_of(&db, &db.read_txn().unwrap(), collateral).unwrap();
        let signatures = keys[..2]
            .iter()
            .map(|k| {
                sign_slash(
                    &secp,
                    &script,
                    collateral.outpoint,
                    collateral.value,
                    &k.keypair(&secp),
                )
                .unwrap()
                .1
            })
            .collect();
        PostedSlashSignatures::new(collateral.outpoint, signatures)
    };
    let posted = vec![entry_of(&newer), entry_of(&older)];
    let carried = carried_slash_entries(&db, &db.read_txn().unwrap(), subnet_id, &posted, u64::MAX);
    assert_eq!(
        carried.iter().map(|e| e.outpoint()).collect::<Vec<_>>(),
        vec![older.outpoint, newer.outpoint]
    );
    // A collateral UTXO accepted above the parent finality is left out
    let carried = carried_slash_entries(&db, &db.read_txn().unwrap(), subnet_id, &posted, 10);
    assert_eq!(carried.len(), 1);
    assert_eq!(carried[0].outpoint(), older.outpoint);
}

/// Synthetic entries of 350 signatures each, about 23 kB: 17 fit a standard reveal
#[test]
fn checkpoint_carries_the_longest_prefix_of_entries_that_fits() {
    let entry = |i: u8| crate::slash::SlashSignatureEntry {
        txid: [i; 32],
        vout: 1,
        signatures: (0..350u16)
            .map(|index| (index, [[index as u8; 32]; 2]))
            .collect(),
    };
    let mut msg = IpcCheckpointSubnetMsg {
        subnet_id: generate_subnet_id(),
        checkpoint_hash: bitcoin::hashes::sha256::Hash::from_byte_array([0; 32]),
        checkpoint_height: 1,
        next_committee_configuration_number: 0,
        withdrawals: vec![],
        transfers: vec![],
        token_registrations: vec![],
        token_supply_adjustments: vec![],
        token_transfers: vec![],
        slash_signatures: (0..20).map(entry).collect(),
        unstakes: vec![],
        change_address: None,
        change_output: None,
        is_kill_checkpoint: false,
        is_rotation_checkpoint: false,
    };
    let max = bitcoin::Weight::from_wu(u64::from(bitcoin::policy::MAX_STANDARD_TX_WEIGHT));
    assert!(msg.batch_transfer_reveal_weight().unwrap() > max);
    fit_slash_entries(&mut msg).unwrap();
    assert_eq!(msg.slash_signatures.len(), 17);
    assert_eq!(msg.slash_signatures, (0..17).map(entry).collect::<Vec<_>>());
    assert!(msg.batch_transfer_reveal_weight().unwrap() <= max);
    msg.slash_signatures.push(entry(17));
    assert!(msg.batch_transfer_reveal_weight().unwrap() > max);
    // Entries that fit are all kept
    msg.slash_signatures = (0..5).map(entry).collect();
    fit_slash_entries(&mut msg).unwrap();
    assert_eq!(msg.slash_signatures.len(), 5);
}

#[test]
fn eots_votes_are_refused_at_checkpointed_heights() {
    let checkpoint = |height: u64| db::SubnetCheckpoint {
        checkpoint_number: 3,
        checkpoint_hash: bitcoin::hashes::sha256::Hash::from_byte_array([0; 32]),
        checkpoint_height: height,
        block_height: 100,
        txid: create_rand_txid(),
        batch_transfer_txid: None,
        batch_transfer_block_height: None,
        signed_committee_number: 1,
        next_committee_number: 1,
        next_configuration_number: 0,
        is_kill_checkpoint: false,
        epoch: 1,
        is_rotation_checkpoint: false,
    };
    assert!(refuse_checkpointed_height(None, 1).is_ok());
    let latest = checkpoint(50);
    assert!(refuse_checkpointed_height(Some(&latest), 50).is_err());
    assert!(refuse_checkpointed_height(Some(&latest), 10).is_err());
    assert!(refuse_checkpointed_height(Some(&latest), 51).is_ok());
}

fn validator(pubkey: bitcoin::XOnlyPublicKey) -> SubnetValidator {
    SubnetValidator {
        pubkey,
        subnet_address: create_rand_eth_addr(),
        power: 10,
        collateral: bitcoin::Amount::from_sat(1_000_000),
        backup_address: bitcoin::Address::from_str("bcrt1qpufku8sca56kmxylyd2233mfmnr9eyc4wdsdmd")
            .unwrap(),
        ip: "127.0.0.1:8000".parse().unwrap(),
        join_txid: create_rand_txid(),
    }
}

/// A rotation pays only ordinary members' withdrawals.
#[test]
fn checkpoint_outputs_skip_ue_members() {
    use crate::db::{StakeChangeRequest, StakingChange};
    let subnet_id = generate_subnet_id();
    let keys = generate_xonly_pubkeys(3);
    let (ue, ordinary, outsider) = (keys[0], keys[1], keys[2]);
    let committee = vec![validator(ue), validator(ordinary)].to_committee(&subnet_id, 0);
    let ue_members = std::collections::HashSet::from([ue]);
    let withdraw = |pubkey: bitcoin::XOnlyPublicKey, sats: u64| StakeChangeRequest {
        change: StakingChange::Withdraw {
            amount: bitcoin::Amount::from_sat(sats),
        },
        validator_xpk: pubkey,
        validator_subnet_address: create_rand_eth_addr(),
        configuration_number: 1,
        committee_after_change: committee.clone(),
        block_height: 100,
        block_hash: create_rand_blockhash(),
        checkpoint_block_height: None,
        checkpoint_block_hash: None,
        txid: create_rand_txid(),
    };
    let changes = vec![
        withdraw(ue, 1_000_000),
        withdraw(ordinary, 300_000),
        withdraw(outsider, 5),
        StakeChangeRequest {
            change: StakingChange::Deposit {
                amount: bitcoin::Amount::from_sat(7),
            },
            ..withdraw(ordinary, 0)
        },
    ];

    let unstakes = rotation_unstakes(&changes, &committee, &ue_members);
    assert_eq!(unstakes.len(), 1);
    assert_eq!(unstakes[0].pubkey, ordinary);
    assert_eq!(unstakes[0].amount.to_sat(), 300_000);
    assert_eq!(unstakes[0].address, committee.validators[1].backup_address);

    // Without UE members a rotation pays everyone
    let none = std::collections::HashSet::new();
    assert_eq!(rotation_unstakes(&changes, &committee, &none).len(), 2);
}

/// `epochs` is optional in the request and absent in the join message.
#[test]
fn join_request_epochs_is_optional() {
    let json = serde_json::json!({
        "subnet_id": generate_subnet_id(),
        "collateral": 100_000,
        "ip": "127.0.0.1:8000",
        "backup_address": "bcrt1qpufku8sca56kmxylyd2233mfmnr9eyc4wdsdmd",
        "pubkey": generate_xonly_pubkeys(1)[0],
    });
    let req: JoinSubnetRequest = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(req.epochs, None);
    let mut with_epochs = json;
    with_epochs["epochs"] = serde_json::json!(20);
    let req: JoinSubnetRequest = serde_json::from_value(with_epochs).unwrap();
    assert_eq!(req.epochs, Some(20));
    let msg: IpcJoinSubnetMsg = req.into();
    assert_eq!(msg.collateral.to_sat(), 100_000);
}

fn fund_utxos(address: &Address, count: u8) -> Vec<ListUnspentResultEntry> {
    (0..count)
        .map(|n| ListUnspentResultEntry {
            txid: Txid::from_byte_array([n; 32]),
            vout: 1,
            address: Some(address.clone().into_unchecked()),
            label: None,
            redeem_script: None,
            witness_script: None,
            script_pub_key: address.script_pubkey(),
            amount: Amount::from_sat(10_000_000),
            confirmations: 10,
            spendable: true,
            solvable: true,
            descriptor: None,
            safe: true,
        })
        .collect()
}

/// Makes `funds` the fund UTXOs of the subnet `id`, each under the configuration whose multisig
/// its address is, accepted at Bitcoin height 0; the fund UTXOs recorded before count as spent
/// at height 0.
fn record_funds(db: &db::HeedDb, id: SubnetId, funds: &[ListUnspentResultEntry]) {
    let processed = db.get_last_processed_block().unwrap().unwrap_or(0);
    crate::test_utils::set_last_processed(db, u64::MAX);
    let txn = db.read_txn().unwrap();
    let retired: Vec<_> = db
        .state_at(&txn, None)
        .unwrap()
        .fund_utxo_records(id)
        .unwrap()
        .into_iter()
        .map(|mut record| {
            record.spent = Some(db::Spend {
                height: 0,
                txid: record.outpoint.txid,
            });
            record
        })
        .collect();
    let records: Vec<_> = funds
        .iter()
        .map(|fund| {
            let script = fund
                .address
                .clone()
                .unwrap()
                .assume_checked()
                .script_pubkey();
            let number = (0..1000)
                .find(|number| {
                    ipc_lib::configuration_multisig(db, &txn, id, *number)
                        .unwrap()
                        .is_some_and(|multisig| multisig.script_pubkey() == script)
                })
                .expect("the address is the multisig of a configuration");
            db::FundUtxo {
                subnet_id: id,
                outpoint: OutPoint::new(fund.txid, fund.vout),
                value: fund.amount,
                committee_number: number,
                accepted_height: 0,
                accepted_txid: fund.txid,
                spent: None,
            }
        })
        .collect();
    drop(txn);
    let mut txn = db.write_txn().unwrap();
    for record in retired.iter().chain(&records) {
        db.put_fund_utxo(&mut txn, record).unwrap();
    }
    txn.commit().unwrap();
    crate::test_utils::set_last_processed(db, processed);
}

/// The Bitcoin height at which the epoch zero fixture saves its subnet state.
const FIXTURE_HEIGHT: u64 = 102;

fn provider(f: EpochZeroFixture, wallet: &WalletRpc) -> (tempfile::TempDir, Arc<ServerData>) {
    let data = ServerData {
        db: Arc::new(f.db),
        btc_rpc: Arc::new(wallet.client()),
        validator_keys: Arc::new(ValidatorKeys::load(f._dir.path()).unwrap()),
        eots_keys: Arc::new(EotsKeys::load(f._dir.path().to_path_buf()).unwrap()),
    };
    hold_validator_key(&data, f.id, 1);
    (f._dir, Arc::new(data))
}

/// Imports `secret(n)` as the validator key of `id`.
fn hold_validator_key(data: &ServerData, id: SubnetId, n: u8) {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), hex::encode(secret(n).secret_bytes())).unwrap();
    data.validator_keys.import(id, file.path()).unwrap();
}

/// The EOTS key and the nonce seed made for `id`: its `txid20` followed by 12 bytes.
fn eots_secrets(id: SubnetId) -> ([u8; 32], [u8; 32]) {
    let with = |fill: u8| {
        let mut bytes = [fill; 32];
        bytes[..20].copy_from_slice(&id.txid20());
        bytes
    };
    (with(0xee), with(0x5e))
}

/// Imports the EOTS key and the nonce seed of `eots_secrets(id)` for `id`, unless the provider
/// holds an EOTS key for it; returns the subnet's `pk_eots`.
fn hold_eots_key(data: &ServerData, id: SubnetId) -> bitcoin::XOnlyPublicKey {
    if let Ok(signer) = data.eots_keys.signer_of(id) {
        return signer.lock().unwrap().pk_eots();
    }
    let (key, seed) = eots_secrets(id);
    let files = [
        tempfile::NamedTempFile::new().unwrap(),
        tempfile::NamedTempFile::new().unwrap(),
    ];
    std::fs::write(files[0].path(), hex::encode(key)).unwrap();
    std::fs::write(files[1].path(), hex::encode(seed)).unwrap();
    data.eots_keys
        .import(id, files[0].path(), files[1].path())
        .unwrap()
}

/// The request of the checkpoint `msg` with parent finality `p_h`, after a checkpoint with parent
/// finality `previous`.
fn checkpoint_request(
    msg: &IpcCheckpointSubnetMsg,
    previous: Option<u64>,
    p_h: u64,
) -> serde_json::Value {
    let mut params = serde_json::to_value(msg).unwrap();
    params["parent_finality_height"] = p_h.into();
    params["previous_parent_finality_height"] = previous.into();
    params["fee_rate"] = crate::TEST_FEE_RATE.to_sat_per_vb_ceil().into();
    params["earlier_checkpoints"] = serde_json::json!([]);
    params
}

async fn provider_checkpoint(
    data: &Arc<ServerData>,
    msg: IpcCheckpointSubnetMsg,
    previous: Option<u64>,
    p_h: u64,
) -> bitcoin::Psbt {
    provider_checkpoint_and_reveal(data, msg, previous, p_h)
        .await
        .0
}

async fn provider_checkpoint_and_reveal(
    data: &Arc<ServerData>,
    msg: IpcCheckpointSubnetMsg,
    previous: Option<u64>,
    p_h: u64,
) -> (bitcoin::Psbt, Option<bitcoin::Transaction>) {
    // The slash pre-signatures go to the handler as posted on the subnet, without their signers
    let posted: Vec<_> = msg
        .slash_signatures
        .iter()
        .map(|e| {
            crate::slash::PostedSlashSignatures::new(
                e.outpoint(),
                e.signatures.iter().map(|(_, s)| *s).collect(),
            )
        })
        .collect();
    let mut params = checkpoint_request(&msg, previous, p_h);
    params["slash_pre_signatures"] = serde_json::to_value(&posted).unwrap();
    checkpoint_of_params(data, params).await
}

async fn checkpoint_of_params(
    data: &Arc<ServerData>,
    params: serde_json::Value,
) -> (bitcoin::Psbt, Option<bitcoin::Transaction>) {
    checkpoint_of_response(gen_checkpoint_psbt(Data::new(data.clone()), Params(params)).await)
}

/// The checkpoint and batch-transfer transaction from the provider's dev route
#[cfg(feature = "dev")]
async fn dev_checkpoint_and_reveal(
    data: &Arc<ServerData>,
    msg: IpcCheckpointSubnetMsg,
    previous: Option<u64>,
    p_h: u64,
) -> (bitcoin::Psbt, Option<bitcoin::Transaction>) {
    let params = checkpoint_request(&msg, previous, p_h);
    checkpoint_of_response(dev_gen_checkpoint_psbt(Data::new(data.clone()), Params(params)).await)
}

fn checkpoint_of_response(
    response: Result<GenCheckpointPsbtResponse, JsonRpcError>,
) -> (bitcoin::Psbt, Option<bitcoin::Transaction>) {
    let response = response.unwrap_or_else(|e| {
        panic!(
            "checkpoint RPC failed: {}",
            serde_json::to_string(&e).unwrap()
        )
    });
    let response = serde_json::to_value(response).unwrap();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(response["unsigned_psbt_base64"].as_str().unwrap())
        .unwrap();
    let reveal = response["batch_transfer_tx_hex"]
        .as_str()
        .map(|raw| bitcoin::consensus::deserialize(&hex::decode(raw).unwrap()).unwrap());
    (bitcoin::Psbt::deserialize(&bytes).unwrap(), reveal)
}

/// An unsigned checkpoint transaction of the epoch zero fixture, with the posted form of the
/// signatures of the keys `signers` (whitelist keys or not).
async fn checkpoint_to_finalize(
    signers: &[u8],
) -> (
    tempfile::TempDir,
    WalletRpc,
    Arc<ServerData>,
    FinalizeCheckpointPsbtParams,
    Vec<Vec<String>>,
) {
    let f = EpochZeroFixture::new([9000; 4]).await;
    let id = f.id;
    let mut request = f.message(&[]);
    request.change_address = None;
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&f.signer().address, 3));
    let (dir, data) = provider(f, &wallet);
    set_processed(&data, FIXTURE_HEIGHT);
    let psbt = provider_checkpoint(&data, request, None, FIXTURE_HEIGHT).await;
    let secp = Secp256k1::new();
    let posted = signers
        .iter()
        .map(|n| {
            let keypair = bitcoin::key::Keypair::from_secret_key(&secp, &secret(*n));
            let (_, sigs) = multisig::sign_spend_psbt(&secp, psbt.clone(), keypair).unwrap();
            sigs.iter().map(|sig| sig.to_string()).collect()
        })
        .collect();
    let params = FinalizeCheckpointPsbtParams {
        subnet_id: id,
        unsigned_psbt_base64: base64::engine::general_purpose::STANDARD.encode(psbt.serialize()),
        signatures: vec![],
        batch_transfer_tx_hex: None,
    };
    (dir, wallet, data, params, posted)
}

/// A checkpoint that spends outputs of the whitelist configuration (keys 1 to 6) finalizes after
/// the current configuration changed to keys 11 to 14: the keys come from the leaf of each input.
/// The signatures of key 11 and a malformed row are dropped, a row of key 5 posted twice counts
/// once.
#[tokio::test]
async fn finalize_checkpoint_psbt_takes_the_keys_from_the_signing_configuration() {
    let signers = [11, 5, 6, 2];
    let (_dir, wallet, data, mut params, posted) = checkpoint_to_finalize(&signers).await;
    let id = params.subnet_id;
    let mut state = data.db.get_subnet_state(id).unwrap().unwrap();
    state.committee = (11..=14)
        .map(|n| validator(pubkey(n)))
        .collect::<Vec<_>>()
        .to_committee(&id, state.committee.configuration_number + 1);
    let mut wtxn = data.db.write_txn().unwrap();
    data.db.save_subnet_state(&mut wtxn, id, &state, 0).unwrap();
    wtxn.commit().unwrap();

    let checkpoint = bitcoin::Psbt::deserialize(
        &base64::engine::general_purpose::STANDARD
            .decode(&params.unsigned_psbt_base64)
            .unwrap(),
    )
    .unwrap();
    let inputs = posted[0].len();
    params.signatures = posted.clone();
    params.signatures.push(vec!["zz".to_string(); inputs]);
    params.signatures.push(posted[1].clone());
    finalize_checkpoint_psbt(Data::new(data), Params(params))
        .await
        .unwrap_or_else(|e| panic!("finalize failed: {}", serde_json::to_string(&e).unwrap()));

    let wallet_state = wallet.0.lock().unwrap();
    assert_eq!(wallet_state.submitted.len(), 1);
    let tx = &wallet_state.submitted[0];
    let mut whitelist: Vec<_> = (1..=6).map(pubkey).collect();
    whitelist.sort();
    for (input_index, input) in tx.input.iter().enumerate() {
        let witness: Vec<&[u8]> = input.witness.iter().collect();
        let (keys, _) = multisig::parse_multisig_script(bitcoin::Script::from_bytes(
            witness[witness.len() - 2],
        ))
        .unwrap();
        assert_eq!(
            keys.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            whitelist
        );
        assert_eq!(witness.len(), keys.len() + 2);
        // signatures in reverse key order
        for (position, (key, _)) in keys.iter().enumerate() {
            let expected = signers
                .iter()
                .position(|n| pubkey(*n) == *key)
                .map(|signer| hex::decode(&posted[signer][input_index]).unwrap())
                .unwrap_or_default();
            assert_eq!(
                witness[keys.len() - 1 - position],
                expected,
                "input {input_index}"
            );
        }
    }
    multisig::tests::verify_transaction(tx, |outpoint| {
        checkpoint
            .unsigned_tx
            .input
            .iter()
            .zip(&checkpoint.inputs)
            .find(|(input, _)| input.previous_output == *outpoint)
            .and_then(|(_, spent)| spent.witness_utxo.clone())
    })
    .unwrap();
}

#[tokio::test]
async fn finalize_checkpoint_psbt_with_a_malformed_signature_below_the_threshold_submits_nothing() {
    let (_dir, wallet, data, mut params, mut posted) = checkpoint_to_finalize(&[1, 2, 3]).await;
    posted[2] = vec!["zz".to_string(); posted[2].len()];
    params.signatures = posted;
    assert!(finalize_checkpoint_psbt(Data::new(data), Params(params))
        .await
        .is_err());
    assert!(wallet.0.lock().unwrap().submitted.is_empty());
}

/// `params` with a batch-transfer transaction that spends the first output of the checkpoint.
/// Also returns the txids of the checkpoint and of the batch-transfer transaction.
fn with_batch_transfer(
    params: &FinalizeCheckpointPsbtParams,
) -> (FinalizeCheckpointPsbtParams, Txid, Txid) {
    let mut params: FinalizeCheckpointPsbtParams =
        serde_json::from_value(serde_json::to_value(params).unwrap()).unwrap();
    let psbt = bitcoin::Psbt::deserialize(
        &base64::engine::general_purpose::STANDARD
            .decode(&params.unsigned_psbt_base64)
            .unwrap(),
    )
    .unwrap();
    let checkpoint = psbt.unsigned_tx.compute_txid();
    let batch_transfer = bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: OutPoint::new(checkpoint, 0),
            ..Default::default()
        }],
        output: vec![bitcoin::TxOut {
            value: Amount::from_sat(1000),
            script_pubkey: bitcoin::ScriptBuf::new(),
        }],
    };
    params.batch_transfer_tx_hex = Some(bitcoin::consensus::encode::serialize_hex(&batch_transfer));
    (params, checkpoint, batch_transfer.compute_txid())
}

/// `finalize_checkpoint_psbt` on a copy of `params`: the response, or the error as JSON text.
async fn finalize(
    data: &Arc<ServerData>,
    params: &FinalizeCheckpointPsbtParams,
) -> Result<serde_json::Value, String> {
    let params = serde_json::from_value(serde_json::to_value(params).unwrap()).unwrap();
    finalize_checkpoint_psbt(Data::new(data.clone()), Params(params))
        .await
        .map(|response| serde_json::to_value(response).unwrap())
        .map_err(|e| serde_json::to_string(&e).unwrap())
}

/// The unsigned checkpoint transaction of `params`.
fn checkpoint_of(params: &FinalizeCheckpointPsbtParams) -> bitcoin::Transaction {
    bitcoin::Psbt::deserialize(
        &base64::engine::general_purpose::STANDARD
            .decode(&params.unsigned_psbt_base64)
            .unwrap(),
    )
    .unwrap()
    .unsigned_tx
}

/// The keys `secret(n)` with their powers, and the threshold, of the configuration `number`.
fn configuration(number: u8) -> (Vec<(u8, multisig::Power)>, multisig::Power) {
    match number {
        0 => (vec![(1, 3), (2, 2), (3, 1), (4, 1)], 5),
        1 => (vec![(11, 4), (12, 2), (13, 2), (14, 1)], 7),
        // Seven whitelist keys, with boot_validators = 4
        2 => ((21..=27).map(|n| (n, 1)).collect(), 3),
        3 => ((1..=4).map(|n| (n, 1)).collect(), 3),
        4 => ((5..=8).map(|n| (n, 1)).collect(), 3),
        _ => unreachable!(),
    }
}

/// A checkpoint with one input per configuration of `configurations`.
fn checkpoint_of_configurations(configurations: &[u8]) -> bitcoin::Psbt {
    let configurations: Vec<_> = configurations
        .iter()
        .map(|n| {
            let (members, threshold) = configuration(*n);
            let keys: Vec<multisig::WeightedKey> =
                members.iter().map(|(k, p)| (pubkey(*k), *p)).collect();
            (keys, threshold)
        })
        .collect();
    let configurations: Vec<_> = configurations
        .iter()
        .map(|(keys, threshold)| (&keys[..], *threshold))
        .collect();
    multisig::tests::spend_of_configurations(&Secp256k1::new(), &configurations).0
}

/// Signs a checkpoint with the keys `secret(n)`, each key once, so that a key gives the same
/// signatures in every posted set.
struct Signer {
    psbt: bitcoin::Psbt,
    signatures: std::collections::HashMap<u8, Vec<String>>,
}

impl Signer {
    fn new(psbt: &bitcoin::Psbt) -> Self {
        Self {
            psbt: psbt.clone(),
            signatures: Default::default(),
        }
    }

    /// Row `r` holds, for each input, the signature of its signer `r` in `signers`, else of
    /// `secret(200)`, a key of no configuration.
    fn posted(&mut self, signers: &[&[u8]]) -> Vec<Vec<String>> {
        let rows = signers.iter().map(|s| s.len()).max().unwrap_or(0);
        (0..rows)
            .map(|row| {
                signers
                    .iter()
                    .enumerate()
                    .map(|(input, s)| {
                        self.signatures_of(s.get(row).copied().unwrap_or(200))[input].clone()
                    })
                    .collect()
            })
            .collect()
    }

    fn signatures_of(&mut self, n: u8) -> &Vec<String> {
        let psbt = &self.psbt;
        self.signatures.entry(n).or_insert_with(|| {
            let secp = Secp256k1::new();
            let keypair = bitcoin::key::Keypair::from_secret_key(&secp, &secret(n));
            let (_, signatures) = multisig::sign_spend_psbt(&secp, psbt.clone(), keypair).unwrap();
            signatures.iter().map(|s| s.to_string()).collect()
        })
    }
}

/// `finalize_checkpoint_psbt` of `psbt` with the signatures `posted`: the wallet after the call
/// and the response or the error.
async fn finalize_with_signatures(
    psbt: &bitcoin::Psbt,
    posted: Vec<Vec<String>>,
) -> (WalletRpc, Result<serde_json::Value, String>) {
    let (_dir, wallet, data, mut params, _) = checkpoint_to_finalize(&[]).await;
    params.unsigned_psbt_base64 =
        base64::engine::general_purpose::STANDARD.encode(psbt.serialize());
    params.signatures = posted;
    let result = finalize(&data, &params).await;
    (wallet, result)
}

/// Below the threshold of any input, also when the other inputs reach theirs or a key of another
/// configuration signs the input, the provider answers a wait for signatures and neither tests
/// nor sends a transaction.
#[tokio::test]
async fn finalize_checkpoint_psbt_below_the_threshold_of_any_input_answers_a_wait_and_sends_nothing(
) {
    let wait = format!(
        "\"code\":{}",
        RpcError::SignaturesMissing(String::new()).code()
    );
    // Configurations, signers per input, and the reason the error names
    type Case = (
        &'static [u8],
        &'static [&'static [u8]],
        Option<&'static str>,
    );
    let cases: &[Case] = &[
        (&[0, 1], &[&[], &[]], None),
        (&[2], &[&[21, 22]], None),
        (&[0, 0], &[&[1, 3], &[1, 2]], None),
        (&[0, 0], &[&[1, 2], &[1, 3]], None),
        (&[0, 1], &[&[1, 3], &[11, 12, 14]], None),
        (&[0, 1], &[&[1, 2], &[11, 12]], None),
        (&[0, 1], &[&[1, 3, 11], &[11, 12, 14]], None),
        (
            &[3, 4],
            &[&[1, 2, 3, 5, 6], &[1, 2, 3, 5, 6]],
            Some("input 1 power 2 of 3"),
        ),
    ];
    for (configurations, signers, reason) in cases {
        let case = format!("configurations {configurations:?}, signers {signers:?}");
        let psbt = checkpoint_of_configurations(configurations);

        let posted = Signer::new(&psbt).posted(signers);
        let (wallet, result) = finalize_with_signatures(&psbt, posted).await;

        let error = result.expect_err(&format!("{case}: finalized below an input threshold"));
        assert!(error.contains(&wait), "{case}: {error}");
        if let Some(reason) = reason {
            assert!(error.contains(reason), "{case}: {error}");
        }
        let state = wallet.0.lock().unwrap();
        assert!(
            !state
                .calls
                .iter()
                .any(|call| call == "testmempoolaccept" || call == "sendrawtransaction"),
            "{case}: {:?}",
            state.calls
        );
        assert!(state.submitted.is_empty(), "{case}");
    }
}

/// Every input exactly at the threshold of its configuration: the checkpoint is sent once, with
/// the witness of every input.
#[tokio::test]
async fn finalize_checkpoint_psbt_at_the_threshold_of_every_input_sends_the_checkpoint() {
    let cases: &[(&[u8], &[&[u8]])] = &[
        (&[2], &[&[21, 22, 23]]),
        (&[0], &[&[1, 2]]),
        (&[1], &[&[11, 12, 14]]),
        (&[0, 0], &[&[1, 2], &[1, 2]]),
        (&[0, 1], &[&[1, 2], &[11, 12, 14]]),
    ];
    for (configurations, signers) in cases {
        let case = format!("configurations {configurations:?}, signers {signers:?}");
        let psbt = checkpoint_of_configurations(configurations);

        let posted = Signer::new(&psbt).posted(signers);
        let (wallet, result) = finalize_with_signatures(&psbt, posted).await;

        let response: FinalizeCheckpointPsbtResponse =
            serde_json::from_value(result.unwrap_or_else(|e| panic!("{case}: {e}"))).unwrap();
        assert!(
            response.tx.input.iter().all(|i| !i.witness.is_empty()),
            "{case}"
        );
        let mut unsigned = response.tx.clone();
        for input in &mut unsigned.input {
            input.witness = bitcoin::Witness::new();
        }
        assert_eq!(unsigned, psbt.unsigned_tx, "{case}");
        assert_eq!(response.txid, response.tx.compute_txid().to_string());
        let state = wallet.0.lock().unwrap();
        let sends = state
            .calls
            .iter()
            .filter(|call| *call == "sendrawtransaction")
            .count();
        assert_eq!(sends, 1, "{case}");
        assert_eq!(state.submitted, vec![response.tx], "{case}");
    }
}

/// Signatures of keys outside the configuration of an input, among them a key of the other
/// input's configuration, are dropped: the checkpoint is the one without them.
#[tokio::test]
async fn finalize_checkpoint_psbt_drops_signatures_of_keys_outside_the_configuration_of_an_input() {
    let psbt = checkpoint_of_configurations(&[0, 1]);
    let mut signer = Signer::new(&psbt);
    let mut finalized = Vec::new();
    for signers in [
        &[&[1, 2][..], &[11, 12, 14]][..],
        &[&[1, 2, 11, 200], &[11, 12, 14, 1]],
    ] {
        let (_, result) = finalize_with_signatures(&psbt, signer.posted(signers)).await;
        let response: FinalizeCheckpointPsbtResponse =
            serde_json::from_value(result.unwrap_or_else(|e| panic!("{signers:?}: {e}"))).unwrap();
        finalized.push(response.tx);
    }

    assert_eq!(finalized[1], finalized[0]);
}

/// The batch-transfer transaction of `params`.
fn batch_transfer_of(params: &FinalizeCheckpointPsbtParams) -> bitcoin::Transaction {
    let raw = params.batch_transfer_tx_hex.as_ref().unwrap();
    bitcoin::consensus::deserialize(&hex::decode(raw).unwrap()).unwrap()
}

/// Where the node holds a transaction before `finalize_checkpoint_psbt`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Status {
    New,
    InMempool,
    InBitcoinBlock,
}

/// Each new transaction is tested and sent on its own, the checkpoint first. A transaction that
/// the node holds, in its mempool or in a Bitcoin block, counts as submitted and is neither
/// tested nor sent.
#[tokio::test]
async fn finalize_checkpoint_psbt_sends_each_new_transaction_on_its_own_and_counts_held_ones_as_submitted(
) {
    use Status::{InBitcoinBlock, InMempool, New};
    for checkpoint_status in [New, InMempool, InBitcoinBlock] {
        for batch_status in [New, InMempool, InBitcoinBlock] {
            let case = format!("checkpoint {checkpoint_status:?}, batch transfer {batch_status:?}");
            let (_dir, wallet, data, mut params, posted) = checkpoint_to_finalize(&[1, 2, 3]).await;
            params.signatures = posted;
            let (params, checkpoint, batch_transfer) = with_batch_transfer(&params);
            let txs = [
                (checkpoint_of(&params), checkpoint_status),
                (batch_transfer_of(&params), batch_status),
            ];
            let with = |status: Status| -> Vec<Txid> {
                txs.iter()
                    .filter(|(_, s)| *s == status)
                    .map(|(tx, _)| tx.compute_txid())
                    .collect()
            };
            let earlier_calls = {
                let mut state = wallet.0.lock().unwrap();
                for (tx, status) in &txs {
                    match status {
                        New => {}
                        InMempool => state.submitted.push(tx.clone()),
                        InBitcoinBlock => state.confirmed.push(tx.clone()),
                    }
                }
                state.calls.len()
            };

            let response = finalize(&data, &params)
                .await
                .unwrap_or_else(|e| panic!("{case}: {e}"));

            assert_eq!(response["txid"], serde_json::json!(checkpoint), "{case}");
            assert_eq!(
                response["batch_transfer_txid"],
                serde_json::json!(batch_transfer),
                "{case}"
            );
            let held: Vec<Txid> = txs
                .iter()
                .filter(|(_, s)| *s != New)
                .map(|(tx, _)| tx.compute_txid())
                .collect();
            assert_eq!(response["already_held"], serde_json::json!(held), "{case}");
            let state = wallet.0.lock().unwrap();
            let calls = &state.calls[earlier_calls..];
            assert!(!calls.iter().any(|c| c == "submitpackage"), "{case}");
            for method in ["testmempoolaccept", "sendrawtransaction"] {
                let count = calls.iter().filter(|c| *c == method).count();
                assert_eq!(count, with(New).len(), "{method}, {case}");
            }
            assert_eq!(
                txids(&state.submitted),
                [with(InMempool), with(New)].concat(),
                "{case}"
            );
        }
    }
}

/// Another relayer's copy of the checkpoint reaches the node after the lookup, before
/// `testmempoolaccept` or before `sendrawtransaction`: the checkpoint counts as submitted and
/// the batch-transfer transaction is sent.
#[tokio::test]
async fn finalize_checkpoint_psbt_counts_a_copy_of_the_checkpoint_sent_meanwhile_as_submitted() {
    for method in ["testmempoolaccept", "sendrawtransaction"] {
        let (_dir, wallet, data, mut params, posted) = checkpoint_to_finalize(&[1, 2, 3]).await;
        params.signatures = posted;
        let (params, checkpoint, batch_transfer) = with_batch_transfer(&params);
        wallet.0.lock().unwrap().copy_before = Some(method);

        let response = finalize(&data, &params)
            .await
            .unwrap_or_else(|e| panic!("copy before {method}: {e}"));

        assert_eq!(
            txids(&wallet.0.lock().unwrap().submitted),
            vec![checkpoint, batch_transfer],
            "copy before {method}"
        );
        assert_eq!(response["already_held"], serde_json::json!([checkpoint]));
    }
}

/// How the node rejects a transaction.
#[derive(Clone, Copy, Debug)]
enum Rejection {
    Invalid,
    RpcFailure,
    InputSpentInMempool,
    InputSpentInBitcoinBlock,
    InputOfAnUnknownTransaction,
}

/// A checkpoint that the node rejects: an error with the node's reason or the transaction that
/// spent an input, and neither the checkpoint nor its batch-transfer transaction is sent.
#[tokio::test]
async fn finalize_checkpoint_psbt_of_a_rejected_checkpoint_sends_nothing() {
    use Rejection::*;
    for rejection in [
        Invalid,
        RpcFailure,
        InputSpentInMempool,
        InputSpentInBitcoinBlock,
        InputOfAnUnknownTransaction,
    ] {
        let (_dir, wallet, data, mut params, posted) = checkpoint_to_finalize(&[1, 2, 3]).await;
        params.signatures = posted;
        let (params, _, _) = with_batch_transfer(&params);
        let checkpoint = checkpoint_of(&params);
        let input = checkpoint.input[0].previous_output;
        let conflict = bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![checkpoint.input[0].clone()],
            output: vec![],
        };
        let (named, not_named, earlier_calls) = {
            let mut state = wallet.0.lock().unwrap();
            let (named, not_named) = match rejection {
                Invalid => {
                    state.invalid.push(checkpoint.compute_txid());
                    (None, None)
                }
                RpcFailure => {
                    state.failing.push(checkpoint.compute_txid());
                    (None, None)
                }
                InputSpentInMempool => {
                    state.submitted.push(conflict.clone());
                    (Some(conflict.compute_txid().to_string()), None)
                }
                InputSpentInBitcoinBlock => {
                    state.spent_in_block.push(input);
                    (None, None)
                }
                InputOfAnUnknownTransaction => {
                    state.missing.push(input);
                    (Some("missing-inputs".to_string()), Some("input spent"))
                }
            };
            (named, not_named, state.calls.len())
        };
        let earlier_submitted = txids(&wallet.0.lock().unwrap().submitted);

        let error = finalize(&data, &params).await.unwrap_err();

        if let Some(text) = named {
            assert!(error.contains(&text), "{rejection:?}: {error}");
        }
        if let Some(text) = not_named {
            assert!(!error.contains(text), "{rejection:?}: {error}");
        }
        let state = wallet.0.lock().unwrap();
        let calls = &state.calls[earlier_calls..];
        assert!(!calls.is_empty(), "{rejection:?}");
        for method in ["submitpackage", "sendrawtransaction"] {
            assert!(
                !calls.iter().any(|c| c == method),
                "{method}, {rejection:?}"
            );
        }
        assert_eq!(txids(&state.submitted), earlier_submitted, "{rejection:?}");
    }
}

/// A batch-transfer transaction that the node rejects after the checkpoint is sent: an error.
#[tokio::test]
async fn finalize_checkpoint_psbt_with_a_rejected_batch_transfer_fails_after_sending_the_checkpoint(
) {
    for rejection in [Rejection::Invalid, Rejection::RpcFailure] {
        let (_dir, wallet, data, mut params, posted) = checkpoint_to_finalize(&[1, 2, 3]).await;
        params.signatures = posted;
        let (params, checkpoint, batch_transfer) = with_batch_transfer(&params);
        {
            let mut state = wallet.0.lock().unwrap();
            match rejection {
                Rejection::Invalid => state.invalid.push(batch_transfer),
                _ => state.failing.push(batch_transfer),
            }
        }

        assert!(finalize(&data, &params).await.is_err(), "{rejection:?}");

        assert!(
            txids(&wallet.0.lock().unwrap().submitted).contains(&checkpoint),
            "{rejection:?}"
        );
    }
}

/// A checkpoint transaction whose sending stalls at the node leaves a read-only method answering
/// on this single-threaded runtime.
#[tokio::test]
async fn a_stalled_checkpoint_transaction_leaves_a_read_only_method_answering() {
    let (_dir, wallet, data, mut params, posted) = checkpoint_to_finalize(&[1, 2, 3]).await;
    params.signatures = posted;
    let gate = Arc::new(Gate::default());
    wallet.0.lock().unwrap().gate = Some(gate.clone());
    let finalizing = tokio::spawn(finalize_checkpoint_psbt(
        Data::new(data.clone()),
        Params(params),
    ));
    while !gate.stalled() {
        tokio::task::yield_now().await;
    }
    assert!(get_confirmed_block_height(Data::new(data.clone()))
        .await
        .is_ok());
    assert!(
        gate.held(),
        "answered while the checkpoint transaction waited"
    );
    gate.open();
    finalizing
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("finalize failed: {}", serde_json::to_string(&e).unwrap()));
    assert_eq!(wallet.0.lock().unwrap().submitted.len(), 1);
}

#[tokio::test]
async fn checkpoint_carrying_slash_pre_signatures_without_them_is_rejected() {
    let f = EpochZeroFixture::new([9000; 4]).await;
    let request = f.message(&[]);
    let wallet = WalletRpc::default();
    let (_dir, data) = provider(f, &wallet);
    let mut params = checkpoint_request(&request, None, 0);
    params["slash_pre_signature_count"] = 2.into();
    let err = gen_checkpoint_psbt(Data::new(data), Params(params))
        .await
        .err()
        .expect("a checkpoint without the slash pre-signatures it carries was accepted");
    assert!(serde_json::to_string(&err)
        .unwrap()
        .contains("slash_pre_signatures missing"));
}

#[tokio::test]
async fn checkpoint_epochs_across_periods_and_epoch_lengths() {
    let cells = [30_u64, 50, 100].into_iter().flat_map(|p| {
        [p, p + 15, 2 * p + 15, 3 * p + 15]
            .into_iter()
            .map(move |k| (p, k))
    });
    for (p, k) in cells.chain([(30, 10)]) {
        let full_invariants = k >= p + 15;
        let h_boot = 102;
        let h_zero = h_boot + p;
        let end = h_zero + 8 * k;
        let f = EpochZeroFixture::new([9000; 4]).await;
        let id = f.id;
        let mut genesis = f.db.get_subnet_genesis_info(id).unwrap().unwrap();
        genesis.create_subnet_msg.bottomup_check_period = p;
        genesis.create_subnet_msg.epoch_length = k;
        let mut txn = f.db.write_txn().unwrap();
        f.db.save_subnet_genesis_info(&mut txn, id, &genesis)
            .unwrap();
        txn.commit().unwrap();
        let mut request = f.message(&[1, 2, 3, 4]);
        request.change_address = None;
        let whitelist = f.signer().address;
        let wallet = WalletRpc::default();
        let mut unspent = fund_utxos(&whitelist, 3);
        record_funds(&f.db, f.id, &unspent);
        let (_dir, data) = provider(f, &wallet);
        let db = &*data.db;
        let mut recorded = Vec::new();
        let mut configurations = std::collections::BTreeMap::<u64, SubnetCommittee>::new();
        let mut saw_entry = false;
        let mut saw_departure = false;
        let mut previous_parent_finality = None;

        for height in h_boot + 1..=end {
            let hash = BlockHash::from_byte_array([height as u8; 32]);
            // A fifth UE collateral becomes slashable in a batch reveal;
            // its timeout removes it at H_5, after several unchanged epochs.
            if full_invariants && height == h_zero + k + 1 {
                let state = db.get_subnet_state(id).unwrap().unwrap();
                let mut join = checked(id, 5, 25, 15);
                join.committee_number = state.committee_number;
                join.msg = IpcJoinUeMsg::new_signed(
                    &Secp256k1::new(),
                    join.msg.join.clone(),
                    (h_zero + 8 * k).try_into().unwrap(),
                    &secret(5),
                    &secret(25),
                    join.msg.nonce_commitment,
                );
                let mut txn = db.write_txn().unwrap();
                process_join_ue(
                    db,
                    &mut txn,
                    &join,
                    Txid::from_byte_array([35; 32]),
                    height,
                    hash,
                )
                .unwrap();
                txn.commit().unwrap();
                let record = db
                    .get_ue_collateral(id, Txid::from_byte_array([35; 32]), &pubkey(5))
                    .unwrap()
                    .unwrap();
                request.slash_signatures = vec![slash_entry(db, &record, &[1, 2, 3])];
            }

            // Transactions precede cutoff processing, including at H_e.
            if (height - h_boot) % p == 0 {
                let before = db.get_subnet_state(id).unwrap().unwrap();
                request.checkpoint_height = height - h_boot;
                request.next_committee_configuration_number =
                    before.latest_committee().configuration_number;
                let funds = unspent.clone();
                // The parent finality is the last Bitcoin block that the monitor processed
                let parent_finality = height - 1;
                set_processed(&data, parent_finality);
                let (psbt, reveal) = provider_checkpoint_and_reveal(
                    &data,
                    request.clone(),
                    previous_parent_finality,
                    parent_finality,
                )
                .await;
                previous_parent_finality = Some(parent_finality);
                let tx = psbt.unsigned_tx;
                let parsed =
                    IpcCheckpointSubnetMsg::from_checkpoint_tx(db, &db.read_txn().unwrap(), &tx)
                        .unwrap();
                let mut txn = db.write_txn().unwrap();
                let cp = parsed
                    .save_to_db(db, &mut txn, height, hash, tx.compute_txid())
                    .unwrap();
                txn.commit().unwrap();
                let expected_epoch = if height <= h_zero {
                    0
                } else {
                    (height - h_zero - 1) / k + 1
                };
                assert_eq!(
                    before.epoch, expected_epoch,
                    "P={p}, K={k}: cutoff-height convention"
                );
                assert_eq!(
                    cp.is_rotation_checkpoint,
                    before.epoch > before.last_rotation_epoch,
                    "P={p}, K={k}, Bitcoin height {height}: provider rotation flag"
                );
                if cp.is_rotation_checkpoint {
                    assert_eq!(
                        cp.epoch, before.epoch,
                        "P={p}, K={k}: late rotation's own epoch"
                    );
                }
                if full_invariants {
                    let destination = if cp.epoch == 0 {
                        whitelist.clone()
                    } else {
                        assert_eq!(
                            cp.next_configuration_number,
                            configurations[&cp.epoch].configuration_number,
                            "P={p}, K={k}: recorded change number (invariant 6)"
                        );
                        configurations[&cp.epoch].address_checked()
                    };
                    assert_eq!(
                        tx.output.last().unwrap().script_pubkey,
                        destination.script_pubkey(),
                        "P={p}, K={k}, epoch {}: change multisig (invariant 3)",
                        cp.epoch
                    );
                    let previous = if before.last_rotation_epoch == 0 {
                        whitelist.clone()
                    } else {
                        before.committee.address_checked()
                    };
                    if cp.is_rotation_checkpoint && previous != destination {
                        let spent: std::collections::BTreeSet<_> =
                            tx.input.iter().map(|vin| vin.previous_output).collect();
                        assert!(
                            funds
                                .iter()
                                .any(|u| u.script_pub_key == previous.script_pubkey()),
                            "P={p}, K={k}: sweep fixture must have previous funds"
                        );
                        assert!(
                            funds
                                .iter()
                                .filter(|u| u.script_pub_key == previous.script_pubkey())
                                .all(|u| spent.contains(&OutPoint::new(u.txid, u.vout))),
                            "P={p}, K={k}, epoch {}: previous funds swept (invariant 4)",
                            cp.epoch
                        );
                    }
                }
                let stored = db
                    .get_checkpoint(id, cp.checkpoint_number)
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    (stored.epoch, stored.is_rotation_checkpoint),
                    (cp.epoch, cp.is_rotation_checkpoint)
                );
                recorded.push(cp);
                let mut txn = db.write_txn().unwrap();
                db.save_transaction(&mut txn, &tx).unwrap();
                txn.commit().unwrap();
                // The fund UTXOs are the unspent outputs, including the change.
                {
                    unspent.retain(|u| {
                        !tx.input
                            .iter()
                            .any(|vin| vin.previous_output == OutPoint::new(u.txid, u.vout))
                    });
                    let mut change = funds[0].clone();
                    change.txid = tx.compute_txid();
                    change.vout = (tx.output.len() - 1).try_into().unwrap();
                    change.script_pub_key = tx.output.last().unwrap().script_pubkey.clone();
                    change.address = parsed.change_address.clone();
                    change.amount = tx.output.last().unwrap().value;
                    unspent.push(change);
                }
                // The pre-signatures reach the database through the batch transfer reveal.
                if let Some(reveal) = reveal {
                    let (_, IpcMessage::BatchTransfer(mut batch)) =
                        IpcMessage::from_reveal_inputs(&reveal)
                            .into_iter()
                            .next()
                            .unwrap()
                    else {
                        panic!("batch reveal")
                    };
                    let mut txn = db.write_txn().unwrap();
                    batch.process(db, &mut txn, height, hash, &reveal).unwrap();
                    txn.commit().unwrap();
                }
                request.slash_signatures.clear();
            }

            // No height is skipped: process_cutoffs observes every H_e.
            let mut txn = db.write_txn().unwrap();
            let outcomes = crate::epochs::process_cutoffs(db, &mut txn, height, hash).unwrap();
            txn.commit().unwrap();
            for outcome in outcomes {
                assert_eq!(outcome.subnet_id, id);
                let current = db
                    .get_subnet_state(id)
                    .unwrap()
                    .unwrap()
                    .latest_committee()
                    .clone();
                if full_invariants {
                    let changes = db.get_all_stake_changes(id).unwrap();
                    let at_cutoff: Vec<_> = changes
                        .iter()
                        .filter(|c| c.block_height == height)
                        .collect();
                    let previous_number = configurations
                        .values()
                        .next_back()
                        .map_or(0, |c: &SubnetCommittee| c.configuration_number);
                    assert_eq!(
                        current.configuration_number,
                        at_cutoff
                            .last()
                            .map_or(previous_number, |c| c.configuration_number),
                        "P={p}, K={k}, epoch {}: change number (invariant 6)",
                        outcome.epoch
                    );
                    if !at_cutoff.is_empty() {
                        assert!(current.configuration_number > previous_number);
                    }
                    let has_five = current.is_validator(&pubkey(5));
                    let had_five = configurations
                        .values()
                        .next_back()
                        .is_some_and(|c| c.is_validator(&pubkey(5)));
                    if has_five != had_five {
                        assert!(
                            current.configuration_number > previous_number,
                            "P={p}, K={k}: entry/departure increases change number (invariant 6)"
                        );
                    }
                    saw_departure |= saw_entry && !has_five;
                    saw_entry |= has_five;
                }
                configurations.insert(outcome.epoch, current);
            }
            let last_recorded_rotation = recorded
                .iter()
                .rev()
                .find(|cp| cp.is_rotation_checkpoint)
                .map_or(0, |cp| cp.epoch);
            assert_eq!(
                db.get_subnet_state(id)
                    .unwrap()
                    .unwrap()
                    .last_rotation_epoch,
                last_recorded_rotation,
                "P={p}, K={k}, height {height}: a cutoff cannot invent a rotation"
            );
        }
        let state = db.get_subnet_state(id).unwrap().unwrap();
        assert_eq!(state.h_0, Some(h_zero), "P={p}, K={k}: activation fixture");
        let mut empty_epochs = 0;
        for epoch in 1..state.epoch {
            let checkpoints: Vec<_> = recorded
                .iter()
                .filter(|cp| {
                    h_zero + (epoch - 1) * k < cp.block_height
                        && cp.block_height <= h_zero + epoch * k
                })
                .collect();
            let rotations = checkpoints
                .iter()
                .filter(|cp| cp.is_rotation_checkpoint)
                .count();
            assert!(
                rotations <= 1,
                "P={p}, K={k}, epoch {epoch}: never two rotations"
            );
            if checkpoints.is_empty() {
                empty_epochs += 1;
                assert_eq!(rotations, 0);
            } else {
                assert!(
                    checkpoints[0].is_rotation_checkpoint,
                    "P={p}, K={k}, epoch {epoch}: next checkpoint rotates its own epoch"
                );
                assert!(checkpoints[1..].iter().all(|cp| !cp.is_rotation_checkpoint));
            }
            if full_invariants {
                assert_eq!(rotations, 1, "P={p}, K={k}, epoch {epoch}: invariant 1");
            }
        }
        if full_invariants {
            assert!(
                saw_entry && saw_departure,
                "P={p}, K={k}: exercise entry and departure"
            );
        } else if k < p {
            assert!(
                empty_epochs > 0,
                "K<P fixture must exercise an epoch with no checkpoint"
            );
        }
    }
}

#[tokio::test]
async fn epoch_one_sweeps_whitelist_funds_and_routes_deposits_to_c_1() {
    let f = EpochZeroFixture::new([200; 4]).await;
    let first = f.message(&[1, 2, 3, 4]);
    let (tx, reveal) = f.transactions(&first);
    f.accept(&first, &tx, 110);
    f.reveal(&reveal, 111).unwrap();
    f.cutoff(111);

    let id = f.id;
    let state = f.state();
    assert_eq!(state.h_0, Some(111));
    assert_eq!(state.epoch, 1);
    assert_eq!(state.last_rotation_epoch, 0);
    let c_one = state.latest_committee().clone();
    assert_eq!(c_one.validators.len(), 4);
    let whitelist = f.signer().address;
    let destination = c_one.address_checked();
    assert_ne!(whitelist, destination);
    let funds = fund_utxos(&whitelist, 3);
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &funds);
    let mut request = f.message(&[]);
    request.checkpoint_height = 60;
    request.change_address = None;
    request.next_committee_configuration_number = c_one.configuration_number;
    let (_dir, data) = provider(f, &wallet);

    fund_subnet(
        Data::new(data.clone()),
        Params(FeeRequest::from(IpcFundSubnetMsg {
            subnet_id: id,
            amount: Amount::from_sat(555_000),
            address: alloy_primitives::Address::from([7; 20]),
        })),
    )
    .await
    .unwrap_or_else(|e| panic!("deposit RPC failed: {}", serde_json::to_string(&e).unwrap()));
    {
        let state = wallet.0.lock().unwrap();
        assert_eq!(state.submitted.len(), 1);
        assert_eq!(
            state.submitted[0].output[1].value,
            Amount::from_sat(555_000)
        );
        assert_eq!(
            state.submitted[0].output[1].script_pubkey,
            destination.script_pubkey()
        );
    }

    // The first checkpoint with `P_h ≥ H_0 = 111`, after the checkpoint accepted at 110
    set_processed(&data, 111);
    let psbt = provider_checkpoint(&data, request, Some(110), 111).await;
    let tx = &psbt.unsigned_tx;
    assert_eq!(
        tx.output[0].script_pubkey.as_bytes().last().copied(),
        Some(0x04)
    );
    let actual: std::collections::BTreeSet<_> =
        tx.input.iter().map(|i| i.previous_output).collect();
    let expected: std::collections::BTreeSet<_> = funds
        .iter()
        .map(|u| OutPoint::new(u.txid, u.vout))
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(tx.input.len(), funds.len());
    assert!(psbt
        .inputs
        .iter()
        .all(|i| { i.witness_utxo.as_ref().unwrap().script_pubkey == whitelist.script_pubkey() }));
    assert_eq!(
        tx.output.last().unwrap().script_pubkey,
        destination.script_pubkey()
    );
    let msg =
        IpcCheckpointSubnetMsg::from_checkpoint_tx(&*data.db, &data.db.read_txn().unwrap(), tx)
            .unwrap();
    assert!(msg.is_rotation_checkpoint);
    assert_eq!(
        msg.next_committee_configuration_number,
        c_one.configuration_number
    );
    let mut txn = data.db.write_txn().unwrap();
    let cp = msg
        .save_to_db(
            &*data.db,
            &mut txn,
            113,
            BlockHash::from_byte_array([113; 32]),
            tx.compute_txid(),
        )
        .unwrap();
    txn.commit().unwrap();
    assert!(cp.is_rotation_checkpoint);
    assert_eq!(cp.epoch, 1);
    assert_eq!(
        data.db
            .get_subnet_state(id)
            .unwrap()
            .unwrap()
            .last_rotation_epoch,
        1
    );
}

#[tokio::test]
async fn unchanged_epoch_has_a_flagged_rotation_without_updates_or_a_fund_sweep() {
    let f = EpochZeroFixture::new([1000; 4]).await;
    let first = f.message(&[1, 2, 3, 4]);
    let (tx, reveal) = f.transactions(&first);
    f.accept(&first, &tx, 110);
    f.reveal(&reveal, 111).unwrap();
    f.cutoff(111);
    let mut txn = f.db.write_txn().unwrap();
    rotation(&f, 4)
        .save_to_db(
            &f.db,
            &mut txn,
            112,
            BlockHash::from_byte_array([112; 32]),
            Txid::from_byte_array([0x97; 32]),
        )
        .unwrap();
    txn.commit().unwrap();
    let changes = serde_json::to_value(f.db.get_all_stake_changes(f.id).unwrap()).unwrap();
    let previous = f.state().committee;
    f.cutoff(121);
    let state = f.state();
    assert_eq!(state.epoch, 2);
    assert_eq!(state.last_rotation_epoch, 1);
    assert_eq!(
        state.latest_committee().multisig_address,
        previous.multisig_address
    );
    assert_eq!(state.latest_committee().configuration_number, 4);
    assert!(state.waiting_committee.is_none());
    assert_eq!(
        serde_json::to_value(f.db.get_all_stake_changes(f.id).unwrap()).unwrap(),
        changes
    );

    let id = f.id;
    let address = previous.address_checked();
    let funds = fund_utxos(&address, 128);
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &funds);
    let mut request = f.message(&[]);
    request.checkpoint_height = 90;
    request.next_committee_configuration_number = 4;
    request.change_address = None;
    let (_dir, data) = provider(f, &wallet);
    // The first checkpoint with `P_h ≥ H_1 = 121`, after the rotation checkpoint of epoch 1
    set_processed(&data, 121);
    let psbt = provider_checkpoint(&data, request, Some(111), 121).await;
    let tx = &psbt.unsigned_tx;
    assert_eq!(
        tx.output[0].script_pubkey.as_bytes().last().copied(),
        Some(0x04)
    );
    assert!(!tx.input.is_empty());
    // The fees fit in one fund UTXO: the unchanged multisig does not force all of them.
    assert!(
        tx.input.len() < funds.len(),
        "an unchanged multisig must not force a sweep"
    );
    assert!(tx.input.iter().all(|i| funds
        .iter()
        .any(|u| { i.previous_output == OutPoint::new(u.txid, u.vout) })));
    assert_eq!(
        tx.output.last().unwrap().script_pubkey,
        address.script_pubkey()
    );
    let msg =
        IpcCheckpointSubnetMsg::from_checkpoint_tx(&*data.db, &data.db.read_txn().unwrap(), tx)
            .unwrap();
    assert!(msg.is_rotation_checkpoint);
    assert_eq!(msg.next_committee_configuration_number, 4);
    let mut txn = data.db.write_txn().unwrap();
    let cp = msg
        .save_to_db(
            &*data.db,
            &mut txn,
            122,
            BlockHash::from_byte_array([122; 32]),
            tx.compute_txid(),
        )
        .unwrap();
    txn.commit().unwrap();
    assert!(cp.is_rotation_checkpoint);
    assert_eq!(cp.epoch, 2);
    let state = data.db.get_subnet_state(id).unwrap().unwrap();
    assert_eq!(state.last_rotation_epoch, 2);
    assert_eq!(state.committee.configuration_number, 4);
    assert_eq!(
        serde_json::to_value(data.db.get_all_stake_changes(id).unwrap()).unwrap(),
        changes
    );
    assert!(data
        .db
        .get_unconfirmed_stake_changes(id)
        .unwrap()
        .is_empty());
}

/// Sets `K = 90` and activates the epoch zero fixture at `H_0 = 1000`: epoch 1 is `(1000, 1090]`.
fn activate_at_1000(f: &EpochZeroFixture) {
    let mut genesis = f.db.get_subnet_genesis_info(f.id).unwrap().unwrap();
    genesis.create_subnet_msg.epoch_length = 90;
    let mut txn = f.db.write_txn().unwrap();
    f.db.save_subnet_genesis_info(&mut txn, f.id, &genesis)
        .unwrap();
    txn.commit().unwrap();
    let first = f.message(&[1, 2, 3, 4]);
    let (tx, reveal) = f.transactions(&first);
    f.accept(&first, &tx, 999);
    f.reveal(&reveal, 1000).unwrap();
    f.cutoff(1000);
    assert_eq!(f.state().h_0, Some(1000));
}

/// Records the rotation checkpoint of the monitor's current epoch in the Bitcoin block at `height`.
fn record_rotation(f: &EpochZeroFixture, height: u64) {
    let msg = rotation(f, f.state().latest_committee().configuration_number);
    let mut txn = f.db.write_txn().unwrap();
    msg.save_to_db(
        &f.db,
        &mut txn,
        height,
        BlockHash::from_byte_array([height as u8; 32]),
        Txid::from_byte_array([height as u8; 32]),
    )
    .unwrap();
    txn.commit().unwrap();
}

/// `activate_at_1000`, the rotation checkpoint of epoch 1 recorded at 1001 and the cutoff
/// `H_1 = 1090` processed: the monitor is in epoch 2 and has not recorded its rotation checkpoint.
fn in_epoch_2(f: &EpochZeroFixture) {
    activate_at_1000(f);
    record_rotation(f, 1001);
    f.cutoff(1090);
    let state = f.state();
    assert_eq!((state.epoch, state.last_rotation_epoch), (2, 1));
}

/// The multisig of the configuration of epoch `epoch` (1 or later).
fn multisig_of_epoch(f: &EpochZeroFixture, epoch: u64) -> Address {
    let txn = f.db.read_txn().unwrap();
    let number = crate::epochs::epoch_committee_number(&f.db, &txn, f.id, epoch)
        .unwrap()
        .unwrap();
    f.db.get_committee_txn(&txn, f.id, number)
        .unwrap()
        .unwrap()
        .address_checked()
}

/// `count` fund UTXOs at each of `addresses`, each at its own outpoint.
fn funds_at(addresses: &[&Address], count: u8) -> Vec<ListUnspentResultEntry> {
    addresses
        .iter()
        .zip(1..)
        .flat_map(|(address, vout)| {
            fund_utxos(address, count).into_iter().map(move |mut fund| {
                fund.vout = vout;
                fund
            })
        })
        .collect()
}

/// Asserts the rotation flag of `psbt`, that every input is locked under `inputs`, and that the
/// change pays `change`.
fn assert_checkpoint(psbt: &bitcoin::Psbt, rotation: bool, inputs: &Address, change: &Address) {
    let tx = &psbt.unsigned_tx;
    let flags = tx.output[0].script_pubkey.as_bytes().last().unwrap();
    assert_eq!(flags & 0x04 != 0, rotation, "rotation flag");
    assert!(!psbt.inputs.is_empty());
    assert!(
        psbt.inputs
            .iter()
            .all(|i| i.witness_utxo.as_ref().unwrap().script_pubkey == inputs.script_pubkey()),
        "inputs locked under {inputs}"
    );
    assert_eq!(
        tx.output.last().unwrap().script_pubkey,
        change.script_pubkey(),
        "change to {change}"
    );
}

/// A checkpoint request of the fixture `f`, without a change address.
fn request_of(f: &EpochZeroFixture) -> IpcCheckpointSubnetMsg {
    let mut request = f.message(&[]);
    request.change_address = None;
    request
}

/// The monitor at 1096 in epoch 2 has not recorded the rotation checkpoint of epoch 2, and
/// `C_2 = C_1`. The checkpoint after it (`P_{h'} = 1090`, `P_h = 1091`) is a regular checkpoint
/// that pays its change to `MS(C_2)`.
#[tokio::test]
async fn the_checkpoint_after_the_rotation_checkpoint_of_an_unchanged_multisig_is_regular() {
    let f = EpochZeroFixture::new([9000; 4]).await;
    in_epoch_2(&f);
    let c_2 = multisig_of_epoch(&f, 2);
    assert_eq!(c_2, multisig_of_epoch(&f, 1));
    let request = request_of(&f);
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&c_2, 3));
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, 1096);
    let psbt = provider_checkpoint(&data, request, Some(1090), 1091).await;
    assert_checkpoint(&psbt, false, &c_2, &c_2);
}

/// The monitor at 1096 in epoch 2 has not recorded the rotation checkpoint of epoch 2, and
/// `MS(C_2) ≠ MS(C_1)`. The checkpoint after it (`P_{h'} = 1090`, `P_h = 1091`) spends the change
/// of the rotation checkpoint under `C_2` and pays its change to `MS(C_2)`, without the flag.
#[tokio::test]
async fn the_checkpoint_after_the_rotation_checkpoint_spends_its_change_under_the_new_configuration(
) {
    // Validator 4 times out before `H_4`: it is in `C_1` but not in `C_2`
    let f = EpochZeroFixture::new([9000, 9000, 9000, 1300]).await;
    in_epoch_2(&f);
    let c_2 = multisig_of_epoch(&f, 2);
    assert_ne!(c_2, multisig_of_epoch(&f, 1));
    let request = request_of(&f);
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&c_2, 1));
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, 1096);
    let psbt = provider_checkpoint(&data, request, Some(1090), 1091).await;
    assert_checkpoint(&psbt, false, &c_2, &c_2);
}

/// Two providers build the same checkpoints from `P_{h'}` and `P_h`: one whose monitor has not
/// recorded the rotation checkpoint of epoch 2 (processed 1095), one whose monitor recorded it at
/// 1093 (processed 1105).
#[tokio::test]
async fn providers_with_and_without_the_recorded_rotation_checkpoint_build_the_same_checkpoints() {
    let wallet = WalletRpc::default();
    let mut providers = Vec::new();
    let mut multisigs = None;
    let mut request = None;
    for (recorded, processed) in [(false, 1095), (true, 1105)] {
        let f = EpochZeroFixture::new([9000, 9000, 9000, 1300]).await;
        in_epoch_2(&f);
        if recorded {
            record_rotation(&f, 1093);
        }
        let (c_1, c_2) = (multisig_of_epoch(&f, 1), multisig_of_epoch(&f, 2));
        assert_ne!(c_1, c_2);
        record_funds(&f.db, f.id, &funds_at(&[&c_1, &c_2], 3));
        multisigs = Some((c_1, c_2));
        request = Some(request_of(&f));
        let (dir, data) = provider(f, &wallet);
        set_processed(&data, processed);
        providers.push((dir, data));
    }
    let (c_1, c_2) = multisigs.unwrap();
    let request = request.unwrap();
    for (previous, p_h, rotation, inputs, change) in [
        (1089, 1090, true, &c_1, &c_2),
        (1088, 1089, false, &c_1, &c_1),
        (1090, 1095, false, &c_2, &c_2),
    ] {
        let mut built = Vec::new();
        for (_, data) in &providers {
            let psbt = provider_checkpoint(data, request.clone(), Some(previous), p_h).await;
            assert_checkpoint(&psbt, rotation, inputs, change);
            if rotation {
                assert_eq!(psbt.unsigned_tx.input.len(), 3, "every fund UTXO of C_1");
            }
            built.push(psbt.unsigned_tx);
        }
        assert_eq!(built[0], built[1], "(P_h', P_h) = ({previous}, {p_h})");
    }
}

/// Output 0 of the batch-transfer transaction pays `MS` of the checkpoint's configuration: `MS(C_2)`
/// for the rotation checkpoint of epoch 2 (`P_h = 1090`), `MS(C_1)` for the checkpoint before it,
/// from the provider's checkpoint route and from its dev route.
#[tokio::test]
async fn the_batch_transfer_transaction_pays_output_0_to_the_multisig_of_the_checkpoint_configuration(
) {
    use crate::db::SubnetKillState::NotKilled;
    let f = EpochZeroFixture::new([9000, 9000, 9000, 1300]).await;
    in_epoch_2(&f);
    let (c_1, c_2) = (multisig_of_epoch(&f, 1), multisig_of_epoch(&f, 2));
    assert_ne!(c_1, c_2);
    let destination = save_destination(&f, 61, Some(50), NotKilled);
    let mut request = request_of(&f);
    request.transfers = vec![transfer(destination, 1_000)];
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&c_1, 3));
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, 1095);
    for (previous, p_h, rotation, multisig) in [(1089, 1090, true, &c_2), (1088, 1089, false, &c_1)]
    {
        let built = vec![
            (
                "checkpoint route",
                provider_checkpoint_and_reveal(&data, request.clone(), Some(previous), p_h).await,
            ),
            #[cfg(feature = "dev")]
            (
                "dev route",
                dev_checkpoint_and_reveal(&data, request.clone(), Some(previous), p_h).await,
            ),
        ];
        for (route, (psbt, reveal)) in built {
            assert_checkpoint(&psbt, rotation, &c_1, multisig);
            assert_eq!(
                reveal.unwrap().output[0].script_pubkey,
                multisig.script_pubkey(),
                "{route}, P_h = {p_h}"
            );
        }
    }
}

/// The monitor at 1005 in epoch 1 has not recorded the rotation checkpoint of epoch 1. The first
/// checkpoint (`P_h = 999`) is a regular checkpoint of `C_wlist`. The next (`P_h = 1000`) is the
/// rotation checkpoint of epoch 1: it spends every fund UTXO of `C_wlist` and pays its change to
/// `MS(C_1)`.
#[tokio::test]
async fn the_rotation_checkpoint_of_epoch_1_is_the_first_with_a_parent_finality_of_h_0() {
    let f = EpochZeroFixture::new([9000; 4]).await;
    activate_at_1000(&f);
    let wlist = f.signer().address;
    let c_1 = multisig_of_epoch(&f, 1);
    assert_ne!(wlist, c_1);
    let request = request_of(&f);
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&wlist, 3));
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, 1005);
    let regular = provider_checkpoint(&data, request.clone(), None, 999).await;
    assert_checkpoint(&regular, false, &wlist, &wlist);
    let psbt = provider_checkpoint(&data, request, Some(999), 1000).await;
    assert_checkpoint(&psbt, true, &wlist, &c_1);
    assert_eq!(
        psbt.unsigned_tx.input.len(),
        3,
        "every fund UTXO of C_wlist"
    );
}

/// With `MS(C_1) = MS(C_wlist)`, the rotation checkpoint of epoch 1 spends every fund UTXO of
/// `C_wlist` and pays its change to `MS(C_1)`.
#[tokio::test]
async fn the_rotation_checkpoint_of_epoch_1_spends_every_fund_utxo_when_ms_c_1_equals_ms_c_wlist() {
    let f = EpochZeroFixture::new([9000; 4]).await;
    activate_at_1000(&f);
    let wlist = f.signer().address;
    // `C_1` gets the multisig of `C_wlist`
    let mut state = f.state();
    let mut txn = f.db.write_txn().unwrap();
    let number = crate::epochs::epoch_committee_number(&f.db, &txn, f.id, 1)
        .unwrap()
        .unwrap();
    let mut c_1 = f.db.get_committee_txn(&txn, f.id, number).unwrap().unwrap();
    c_1.multisig_address = wlist.as_unchecked().clone();
    f.db.save_committee(&mut txn, f.id, number, &c_1).unwrap();
    for committee in std::iter::once(&mut state.committee).chain(state.waiting_committee.as_mut()) {
        if committee.configuration_number == number {
            *committee = c_1.clone();
        }
    }
    f.db.save_subnet_state(&mut txn, f.id, &state, 0).unwrap();
    txn.commit().unwrap();
    assert_eq!(multisig_of_epoch(&f, 1), wlist);

    let request = request_of(&f);
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&wlist, 3));
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, 1005);
    let psbt = provider_checkpoint(&data, request, Some(999), 1000).await;
    assert_checkpoint(&psbt, true, &wlist, &wlist);
    assert_eq!(
        psbt.unsigned_tx.input.len(),
        3,
        "every fund UTXO of C_wlist"
    );
}

/// The parent finality passes `H_1` and `H_2` between two checkpoints (`P_{h'} = 1089`,
/// `P_h = 1180`): the checkpoint is the rotation checkpoint of epoch 3. It spends every fund UTXO
/// of `C_1` and pays its change to `MS(C_3)`, also once the monitor has recorded the rotation
/// checkpoint of epoch 3.
#[tokio::test]
async fn a_parent_finality_past_two_cutoffs_gives_one_rotation_checkpoint_of_the_later_epoch() {
    for recorded in [false, true] {
        let f = EpochZeroFixture::new([9000, 9000, 9000, 1300]).await;
        in_epoch_2(&f);
        f.cutoff(1180);
        assert_eq!(f.state().epoch, 3);
        let (c_1, c_3) = (multisig_of_epoch(&f, 1), multisig_of_epoch(&f, 3));
        assert_ne!(c_1, c_3);
        let request = request_of(&f);
        if recorded {
            record_rotation(&f, 1181);
            assert_eq!(f.state().last_rotation_epoch, 3);
        }
        let wallet = WalletRpc::default();
        record_funds(&f.db, f.id, &funds_at(&[&c_1, &c_3], 3));
        let (_dir, data) = provider(f, &wallet);
        set_processed(&data, 1181);
        let psbt = provider_checkpoint(&data, request, Some(1089), 1180).await;
        assert_checkpoint(&psbt, true, &c_1, &c_3);
        assert_eq!(psbt.unsigned_tx.input.len(), 3, "every fund UTXO of C_1");
    }
}

/// The monitor at 1095: a checkpoint with `P_h = 1096` is refused as the monitor has not
/// processed it, one without `P_h` or with `P_{h'} > P_h` as invalid.
#[tokio::test]
async fn a_checkpoint_is_refused_until_the_monitor_has_processed_its_parent_finality() {
    let f = EpochZeroFixture::new([9000; 4]).await;
    in_epoch_2(&f);
    let c_1 = multisig_of_epoch(&f, 1);
    let request = request_of(&f);
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&c_1, 3));
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, 1095);
    let checkpoint = |params| gen_checkpoint_psbt(Data::new(data.clone()), Params(params));
    assert_monitor_behind(checkpoint(checkpoint_request(&request, Some(1090), 1096)).await);
    assert!(wallet.0.lock().unwrap().calls.is_empty(), "no Bitcoin RPC");

    let mut without = checkpoint_request(&request, Some(1090), 1091);
    without
        .as_object_mut()
        .unwrap()
        .remove("parent_finality_height");
    let after = checkpoint_request(&request, Some(1092), 1091);
    for params in [without, after] {
        let error = refusal(checkpoint(params).await.err().expect("refused"));
        assert!(error.contains("-32602"), "{error}");
    }
}

const MAINNET_ADDRESS: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";
const REGTEST_ADDRESS: &str = "bcrt1qpufku8sca56kmxylyd2233mfmnr9eyc4wdsdmd";

/// Adds the withdrawals `(amount, address)` to the request, as posted on the subnet.
fn push_withdrawals(params: &mut serde_json::Value, withdrawals: &[(u64, &str)]) {
    let list = params["withdrawals"].as_array_mut().unwrap();
    list.extend(
        withdrawals
            .iter()
            .map(|(amount, address)| serde_json::json!({ "amount": amount, "address": address })),
    );
}

fn transfer(destination: SubnetId, sats: u64) -> IpcCrossSubnetTransfer {
    IpcCrossSubnetTransfer {
        amount: Amount::from_sat(sats),
        destination_subnet_id: destination,
        subnet_multisig_address: None,
        subnet_user_address: alloy_primitives::Address::repeat_byte(9),
    }
}

fn destination_multisig(n: u8) -> Address {
    Address::p2tr(&Secp256k1::new(), pubkey(n), None, network())
}

/// Stores the destination subnet `subnet(n)`, a copy of the state of the fixture with `h_0`, the
/// kill state and the multisig `destination_multisig(n)`.
fn save_destination(
    f: &EpochZeroFixture,
    n: u8,
    h_0: Option<u64>,
    killed: crate::db::SubnetKillState,
) -> SubnetId {
    let mut state = f.state();
    state.id = subnet(n);
    state.h_0 = h_0;
    state.killed = killed;
    state.committee.multisig_address = destination_multisig(n).into_unchecked();
    let mut txn = f.db.write_txn().unwrap();
    f.db.save_subnet_state(&mut txn, state.id, &state, 0)
        .unwrap();
    txn.commit().unwrap();
    state.id
}

/// The values of the outputs of `tx` that pay `address`.
fn paid_to(tx: &bitcoin::Transaction, address: &Address) -> Vec<u64> {
    tx.output
        .iter()
        .filter(|out| out.script_pubkey == address.script_pubkey())
        .map(|out| out.value.to_sat())
        .collect()
}

/// A request with a withdrawal to a mainnet address and one to an address that does not parse
/// leaves both out: two providers build the same checkpoint with the valid withdrawal only.
#[tokio::test]
async fn a_checkpoint_leaves_out_the_withdrawals_to_a_mainnet_address_and_to_an_unparsable_one() {
    let wallet = WalletRpc::default();
    let valid = Address::from_str(REGTEST_ADDRESS).unwrap().assume_checked();
    let mut built = Vec::new();
    for _ in 0..2 {
        let f = EpochZeroFixture::new([9000; 4]).await;
        let mut params = checkpoint_request(&request_of(&f), None, FIXTURE_HEIGHT);
        push_withdrawals(
            &mut params,
            &[
                (300_000, "not a bitcoin address"),
                (200_000, MAINNET_ADDRESS),
                (100_000, REGTEST_ADDRESS),
            ],
        );
        record_funds(&f.db, f.id, &fund_utxos(&f.signer().address, 3));
        let (_dir, data) = provider(f, &wallet);
        set_processed(&data, FIXTURE_HEIGHT);
        let (psbt, _) = checkpoint_of_params(&data, params).await;
        let outputs = &psbt.unsigned_tx.output;
        // The metadata output, the valid withdrawal and the change
        assert_eq!(outputs.len(), 3);
        assert_eq!(outputs[1].script_pubkey, valid.script_pubkey());
        assert_eq!(outputs[1].value.to_sat(), 100_000);
        built.push(psbt.unsigned_tx);
    }
    assert_eq!(built[0], built[1]);
}

#[test]
fn leaving_out_an_invalid_withdrawal_keeps_the_other_withdrawals_and_fields() {
    use serde_json::{json, Value};
    let first = json!({ "address": REGTEST_ADDRESS, "amount": 546 });
    let last = json!({ "address": "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080", "amount": 777 });
    for invalid in [
        json!("not a bitcoin address"),
        json!("0x1111111111111111111111111111111111111111"),
        json!(MAINNET_ADDRESS),
        Value::Null,
        json!(12),
    ] {
        let mut params = json!({
            "withdrawals": [first.clone(), { "address": invalid, "amount": 600 }, last.clone()],
            "transfers": [{ "amount": 330 }],
            "token_registrations": [{ "name": "Token" }],
            "parent_finality_height": 100,
        });
        drop_invalid_withdrawals(&mut params);
        assert_eq!(
            params["withdrawals"],
            json!([first.clone(), last.clone()]),
            "{invalid}"
        );
        assert_eq!(params["transfers"], json!([{ "amount": 330 }]), "{invalid}");
        assert_eq!(
            params["token_registrations"],
            json!([{ "name": "Token" }]),
            "{invalid}"
        );
        assert_eq!(params["parent_finality_height"], 100, "{invalid}");
    }
}

/// At `P_h = 102`, a transfer pays its destination only if the destination is active or to be
/// killed, and the transfers to a destination sum to its dust limit. Every other transfer is left
/// out.
#[tokio::test]
async fn a_checkpoint_pays_the_transfers_to_the_destinations_active_or_to_be_killed_at_p_h_above_the_dust_limit(
) {
    use crate::db::SubnetKillState::{Killed, NotKilled, ToBeKilled};
    let f = EpochZeroFixture::new([9000; 4]).await;
    let active = save_destination(&f, 61, Some(102), NotKilled);
    let to_be_killed = save_destination(&f, 62, Some(50), ToBeKilled);
    let activated_above = save_destination(&f, 63, Some(103), NotKilled);
    let killed = save_destination(&f, 64, Some(50), Killed { parent_height: 102 });
    let below_dust = save_destination(&f, 66, Some(50), NotKilled);
    let unknown = subnet(77);
    let mut request = request_of(&f);
    request.transfers = vec![
        transfer(active, 200),
        transfer(activated_above, 1_000),
        transfer(active, 0),
        transfer(to_be_killed, 1_000),
        transfer(killed, 1_000),
        transfer(unknown, 1_000),
        transfer(below_dust, 100),
        transfer(active, 300),
        transfer(below_dust, 100),
    ];
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&f.signer().address, 3));
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, FIXTURE_HEIGHT);
    let tx = provider_checkpoint(&data, request, None, FIXTURE_HEIGHT)
        .await
        .unsigned_tx;
    assert_eq!(paid_to(&tx, &destination_multisig(61)), [500]);
    assert_eq!(paid_to(&tx, &destination_multisig(62)), [1_000]);
    for n in [63, 64, 66] {
        assert!(paid_to(&tx, &destination_multisig(n)).is_empty(), "{n}");
    }
    // The metadata output, the commitment output, the two transfer outputs and the change
    assert_eq!(tx.output.len(), 5);
}

/// Between `P_h = 102` and 120, a destination was activated (at 110) and another was killed (at
/// 110): a provider that has processed 102 and one that has processed 120 leave out the first,
/// pay the second and build the same checkpoint and batch-transfer transaction.
#[tokio::test]
async fn providers_at_p_h_and_past_it_build_the_same_checkpoint_for_destinations_that_changed_after_p_h(
) {
    use crate::db::SubnetKillState::{Killed, NotKilled, ToBeKilled};
    for before_kill in [NotKilled, ToBeKilled] {
        let wallet = WalletRpc::default();
        let mut built = Vec::new();
        for processed in [FIXTURE_HEIGHT, 120] {
            let f = EpochZeroFixture::new([9000; 4]).await;
            let (h_0, killed) = match processed {
                FIXTURE_HEIGHT => (None, before_kill.clone()),
                _ => (Some(110), Killed { parent_height: 110 }),
            };
            let activated = save_destination(&f, 61, h_0, NotKilled);
            let killed_later = save_destination(&f, 62, Some(50), killed);
            let mut request = request_of(&f);
            request.transfers = vec![transfer(activated, 1_000), transfer(killed_later, 2_000)];
            record_funds(&f.db, f.id, &fund_utxos(&f.signer().address, 3));
            let (_dir, data) = provider(f, &wallet);
            set_processed(&data, processed);
            let (psbt, reveal) =
                provider_checkpoint_and_reveal(&data, request, None, FIXTURE_HEIGHT).await;
            let tx = psbt.unsigned_tx;
            assert!(paid_to(&tx, &destination_multisig(61)).is_empty());
            assert_eq!(paid_to(&tx, &destination_multisig(62)), [2_000]);
            built.push((tx, reveal));
        }
        assert!(built[0].1.is_some());
        assert_eq!(built[0], built[1], "{before_kill:?}");
    }
}

/// A destination whose multisig changes above `P_h` is paid at the multisig that it has at `P_h`.
#[tokio::test]
async fn a_checkpoint_pays_the_multisig_that_the_destination_has_at_p_h() {
    use crate::db::SubnetKillState::NotKilled;
    let f = EpochZeroFixture::new([9000; 4]).await;
    let destination = save_destination(&f, 61, Some(50), NotKilled);
    let mut later = f.db.get_subnet_state(destination).unwrap().unwrap();
    later.committee.multisig_address = destination_multisig(62).into_unchecked();
    let mut txn = f.db.write_txn().unwrap();
    f.db.save_subnet_state(&mut txn, destination, &later, 110)
        .unwrap();
    txn.commit().unwrap();
    let mut request = request_of(&f);
    request.transfers = vec![transfer(destination, 1_000)];
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&f.signer().address, 3));
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, 120);
    let (psbt, _) = provider_checkpoint_and_reveal(&data, request, None, FIXTURE_HEIGHT).await;
    let tx = psbt.unsigned_tx;
    assert_eq!(paid_to(&tx, &destination_multisig(61)), [1_000]);
    assert!(paid_to(&tx, &destination_multisig(62)).is_empty());
}

/// An ERC20 transfer above the balance of the source subnet is carried by the checkpoint.
#[tokio::test]
async fn a_checkpoint_carries_an_erc20_transfer_above_the_balance_of_the_source_subnet() {
    use crate::db::SubnetKillState::NotKilled;
    let f = EpochZeroFixture::new([9000; 4]).await;
    let destination = save_destination(&f, 61, Some(50), NotKilled);
    let mut request = request_of(&f);
    request.token_transfers = vec![IpcCrossSubnetErcTransfer {
        home_subnet_id: f.id,
        home_token_address: alloy_primitives::Address::repeat_byte(7),
        amount: alloy_primitives::U256::from(1_000_000u64),
        destination_subnet_id: destination,
        recipient: alloy_primitives::Address::repeat_byte(8),
    }];
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&f.signer().address, 3));
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, FIXTURE_HEIGHT);
    let (_, reveal) = provider_checkpoint_and_reveal(&data, request, None, FIXTURE_HEIGHT).await;
    assert!(reveal.is_some(), "the batch-transfer transaction");
}

#[tokio::test]
async fn unslashable_outputs_leave_out_spent_and_slashable_collaterals_oldest_first() {
    let f = EpochZeroFixture::new([1000; 4]).await;
    let id = f.id;
    let record = |n: u8| {
        f.db.get_ue_collaterals(id)
            .unwrap()
            .into_iter()
            .find(|r| r.pubkey == pubkey(n))
            .unwrap()
    };
    // Validator 1 joins at a later Bitcoin block; validator 5's output is in the transaction of
    // validator 4's.
    let mut later = record(1);
    later.accepted_height = 105;
    let mut shared = record(4);
    shared.pubkey = pubkey(5);
    shared.outpoint.vout = 0;
    let slashable = SlashPresigRecord {
        subnet_id: id,
        outpoint: record(2).outpoint,
        signatures: slash_entry(&f.db, &record(2), &[1, 2, 3]).signatures,
        block_height: 103,
        batch_transfer_txid: Txid::from_byte_array([0x71; 32]),
    };
    let mut txn = f.db.write_txn().unwrap();
    f.db.add_ue_collateral(&mut txn, &later).unwrap();
    f.db.add_ue_collateral(&mut txn, &shared).unwrap();
    f.db.add_slash_presigs(&mut txn, &slashable).unwrap();
    f.db.set_ue_collateral_spent(
        &mut txn,
        &record(3).outpoint,
        Spend {
            height: 106,
            txid: Txid::from_byte_array([0x72; 32]),
        },
    )
    .unwrap();
    txn.commit().unwrap();
    let (first, fourth) = (record(1), record(4));

    let (_dir, data) = provider(f, &WalletRpc::default());
    let outputs =
        get_unslashable_outputs(Data::new(data), Params(GetSubnetParams { subnet_id: id }))
            .await
            .unwrap_or_else(|e| panic!("{}", serde_json::to_string(&e).unwrap()));

    assert_eq!(
        outputs
            .iter()
            .map(|o| (o.pubkey, OutPoint::new(o.txid, o.vout), o.block_height))
            .collect::<Vec<_>>(),
        vec![
            (pubkey(5), shared.outpoint, 102),
            (pubkey(4), fourth.outpoint, 102),
            (pubkey(1), first.outpoint, 105),
        ]
    );
    let mut whitelist: Vec<_> = (1..=6).map(pubkey).collect();
    whitelist.sort();
    for output in &outputs {
        assert_eq!(output.committee_number, 0);
        assert_eq!(
            output.keys.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            whitelist
        );
        assert!(output.signer);
    }
}

#[tokio::test]
async fn fundsubnet_refuses_a_deposit_below_the_subnet_minimum_before_broadcasting() {
    let f = EpochZeroFixture::new([1000; 4]).await;
    let mut genesis = f.db.get_subnet_genesis_info(f.id).unwrap().unwrap();
    genesis.create_subnet_msg.min_deposit = Amount::from_sat(777);
    let mut txn = f.db.write_txn().unwrap();
    f.db.save_subnet_genesis_info(&mut txn, f.id, &genesis)
        .unwrap();
    txn.commit().unwrap();
    let id = f.id;
    let wallet = WalletRpc::default();
    let (_dir, data) = provider(f, &wallet);

    let Err(error) = fund_subnet(
        Data::new(data),
        Params(FeeRequest::from(IpcFundSubnetMsg {
            subnet_id: id,
            amount: Amount::from_sat(776),
            address: alloy_primitives::Address::from([7; 20]),
        })),
    )
    .await
    else {
        panic!("a deposit below the minimum is accepted");
    };

    assert!(serde_json::to_string(&error)
        .unwrap()
        .contains("Deposit must be at least"));
    assert!(wallet.0.lock().unwrap().submitted.is_empty());
}

/// The answer is the error for a Bitcoin height that the monitor has not processed.
fn assert_monitor_behind<T>(result: Result<T, JsonRpcError>) {
    let error = refusal(result.err().expect("refused while the monitor is behind"));
    assert!(error.contains("-32004"), "{error}");
}

#[tokio::test]
async fn fundsubnet_is_refused_while_the_monitor_has_not_processed_tip_minus_confirmations_minus_one(
) {
    let f = EpochZeroFixture::new([1000; 4]).await;
    let id = f.id;
    let wallet = WalletRpc::default();
    wallet.0.lock().unwrap().tip = 200 + crate::confirmations() + 1;
    let (_dir, data) = provider(f, &wallet);
    let deposit = || {
        fund_subnet(
            Data::new(data.clone()),
            Params(FeeRequest::from(IpcFundSubnetMsg {
                subnet_id: id,
                amount: Amount::from_sat(555_000),
                address: alloy_primitives::Address::from([7; 20]),
            })),
        )
    };

    set_processed(&data, 199);
    assert_monitor_behind(deposit().await);
    assert_eq!(submitted(&wallet), 0);
    set_processed(&data, 200);
    succeeded(deposit().await);
    assert_eq!(submitted(&wallet), 1);
}

#[tokio::test]
async fn unstakeue_is_refused_while_the_monitor_has_not_processed_tip_minus_confirmations_minus_one(
) {
    let f = EpochZeroFixture::new([1000; 4]).await;
    let id = f.id;
    let wallet = WalletRpc::default();
    wallet.0.lock().unwrap().tip = 1000 + crate::confirmations() + 1;
    let (_dir, data) = provider(f, &wallet);
    let exit = || unstake_ue_blocking(&data, GetSubnetParams { subnet_id: id }.into());

    set_processed(&data, 999);
    assert_monitor_behind(exit());
    assert_eq!(submitted(&wallet), 0);
    set_processed(&data, 1000);
    succeeded(exit());
    assert_eq!(submitted(&wallet), 1);
}

#[tokio::test]
async fn join_ue_is_refused_while_the_monitor_has_not_processed_tip_minus_confirmations_minus_one()
{
    let (dir, db) = database().await;
    let id = subnet(67);
    create(&db, id);
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    wallet.0.lock().unwrap().tip = 100 + crate::confirmations() + 1;
    hold_validator_key(&data, id, 1);
    hold_eots_key(&data, id);
    let join = || {
        join_subnet_ue(
            &data,
            checked(id, 1, 22, 1).msg.join,
            2,
            (7, 50),
            None,
            false,
        )
    };

    set_processed(&data, 99);
    assert_monitor_behind(join());
    assert_eq!(submitted(&wallet), 0);
    set_processed(&data, 100);
    join().map_err(refusal).unwrap();
    assert_eq!(submitted(&wallet), 2);
}

/// The deposit transaction has nLockTime `tip` and nSequence `0xfffffffd` on every input.
#[tokio::test]
async fn the_deposit_transaction_signals_replacement_and_has_nlocktime_tip() {
    let f = EpochZeroFixture::new([1000; 4]).await;
    let id = f.id;
    let wallet = WalletRpc::default();
    let tip = 200 + crate::confirmations();
    wallet.0.lock().unwrap().tip = tip;
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, 200);
    succeeded(
        fund_subnet(
            Data::new(data.clone()),
            Params(FeeRequest::from(IpcFundSubnetMsg {
                subnet_id: id,
                amount: Amount::from_sat(555_000),
                address: alloy_primitives::Address::from([7; 20]),
            })),
        )
        .await,
    );
    let deposit = wallet.0.lock().unwrap().submitted[0].clone();
    assert_eq!(
        deposit.lock_time,
        bitcoin::absolute::LockTime::from_height(tip as u32).unwrap()
    );
    assert!(!deposit.input.is_empty());
    assert!(deposit
        .input
        .iter()
        .all(|input| input.sequence == bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME));
}

/// While the monitor has not processed `tip − CONFIRMATIONS − 1`, every request that sends a Bitcoin
/// transaction other than the checkpoint is refused with `MonitorBehind`, also for a subnet the
/// monitor does not know yet.
#[tokio::test]
async fn every_transaction_but_the_checkpoint_is_refused_first_while_the_monitor_is_behind() {
    let (dir, db) = database().await;
    let wallet = WalletRpc::default();
    let server = Arc::new(provider_with_keys(db, dir.path(), &wallet));
    wallet.0.lock().unwrap().tip = 101 + crate::confirmations() + 1;
    let id = subnet(70);
    hold_validator_key(&server, id, 1);
    let data = || Data::new(server.clone());
    let join = |epochs| JoinSubnetRequest {
        subnet_id: id,
        collateral: Amount::from_sat(100_000),
        ip: "192.0.2.1:8080".parse().unwrap(),
        backup_address: Address::p2tr(
            &bitcoin::secp256k1::Secp256k1::new(),
            pubkey(1),
            None,
            network(),
        )
        .into_unchecked(),
        pubkey: pubkey(1),
        epochs,
        eots_nonce_start: None,
        eots_nonce_count: None,
        fee_rate: None,
        confirm: false,
    };
    let create = IpcCreateSubnetMsg {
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
    };
    let amount = Amount::from_sat(1000);

    assert_monitor_behind(create_subnet(data(), Params(create.into())).await);
    assert_monitor_behind(join_subnet(data(), Params(join(None))).await);
    assert_monitor_behind(join_subnet(data(), Params(join(Some(2)))).await);
    let deposit = IpcFundSubnetMsg {
        subnet_id: id,
        amount,
        address: alloy_primitives::Address::from([7; 20]),
    };
    assert_monitor_behind(fund_subnet(data(), Params(deposit.into())).await);
    let stake = IpcStakeCollateralMsg {
        subnet_id: id,
        amount,
        pubkey: pubkey(1),
    };
    assert_monitor_behind(stake_collateral(data(), Params(stake.into())).await);
    let unstake = IpcUnstakeCollateralMsg {
        subnet_id: id,
        amount,
        pubkey: None,
    };
    assert_monitor_behind(unstake_collateral(data(), Params(unstake)).await);
    assert_monitor_behind(
        unstake_ue(data(), Params(GetSubnetParams { subnet_id: id }.into())).await,
    );
    let kill = IpcKillSubnetMsg {
        subnet_id: id,
        pubkey: None,
    };
    assert_monitor_behind(kill_subnet(data(), Params(kill)).await);
    #[cfg(feature = "dev")]
    {
        let kill = DevKillSubnetParams {
            subnet_id: id,
            secret_keys: vec![],
        };
        assert_monitor_behind(dev_kill_subnet(data(), Params(kill)).await);
    }
    assert_eq!(submitted(&wallet), 0);
}

/// A join-ue and an exit take every height from one read of the node's tip.
#[tokio::test]
async fn a_join_ue_and_an_exit_read_the_tip_once() {
    let tip_reads = |wallet: &WalletRpc| {
        let state = wallet.0.lock().unwrap();
        state.calls.iter().filter(|m| *m == "getblockcount").count()
    };

    let (dir, db) = database().await;
    let id = subnet(67);
    create(&db, id);
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    hold_validator_key(&data, id, 1);
    hold_eots_key(&data, id);
    let before = tip_reads(&wallet);
    join_subnet_ue(
        &data,
        checked(id, 1, 22, 1).msg.join,
        2,
        (7, 50),
        None,
        false,
    )
    .map_err(refusal)
    .unwrap();
    assert_eq!(tip_reads(&wallet) - before, 1);

    let f = EpochZeroFixture::new([1000; 4]).await;
    let id = f.id;
    let wallet = WalletRpc::default();
    wallet.0.lock().unwrap().tip = 1000 + crate::confirmations();
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, 1000);
    let before = tip_reads(&wallet);
    succeeded(unstake_ue_blocking(
        &data,
        GetSubnetParams { subnet_id: id }.into(),
    ));
    assert_eq!(tip_reads(&wallet) - before, 1);
}

#[tokio::test]
async fn unstakeue_skips_spent_collateral() {
    let f = EpochZeroFixture::new([1000; 4]).await;
    let spent =
        f.db.get_ue_collaterals(f.id)
            .unwrap()
            .into_iter()
            .find(|r| r.pubkey == pubkey(1))
            .unwrap();
    let mut txn = f.db.write_txn().unwrap();
    f.db.set_ue_collateral_spent(
        &mut txn,
        &spent.outpoint,
        Spend {
            height: 111,
            txid: Txid::from_byte_array([0x73; 32]),
        },
    )
    .unwrap();
    txn.commit().unwrap();
    let id = f.id;
    let wallet = WalletRpc::default();
    let (_dir, data) = provider(f, &wallet);

    let Err(error) = unstake_ue(
        Data::new(data),
        Params(GetSubnetParams { subnet_id: id }.into()),
    )
    .await
    else {
        panic!("an exit of spent collateral is accepted");
    };

    assert!(serde_json::to_string(&error)
        .unwrap()
        .contains("has no unspent join-ue collateral"));
    assert!(wallet.0.lock().unwrap().submitted.is_empty());
}

async fn rpc(server: &RpcServer, method: &str, params: serde_json::Value) -> serde_json::Value {
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
    })
    .to_string();
    let request: jsonrpc_v2::RequestObject = serde_json::from_str(&request).unwrap();
    serde_json::to_value(server.handle(request).await).unwrap()
}

fn succeeded<T>(result: Result<T, JsonRpcError>) -> T {
    result.unwrap_or_else(|e| panic!("provider refused: {}", serde_json::to_string(&e).unwrap()))
}

fn assert_keyless<T>(result: Result<T, JsonRpcError>, id: SubnetId) {
    let error = result
        .err()
        .expect("a subnet without a validator key must be refused");
    let text = serde_json::to_string(&error).unwrap();
    assert!(text.contains(&id.to_string()), "{text}");
    assert!(text.contains("validator key"), "{text}");
}

/// `signature` signs `digest` with `secret(expected)`, not with `secret(other)`.
fn assert_signature(
    signature: &bitcoin::secp256k1::schnorr::Signature,
    digest: [u8; 32],
    expected: u8,
    other: u8,
) {
    let secp = Secp256k1::new();
    let message = bitcoin::secp256k1::Message::from_digest(digest);
    assert!(secp
        .verify_schnorr(signature, &message, &pubkey(expected))
        .is_ok());
    assert!(secp
        .verify_schnorr(signature, &message, &pubkey(other))
        .is_err());
}

fn collateral_of(
    data: &ServerData,
    id: SubnetId,
    owner: u8,
) -> (UeCollateral, collateral::CollateralScript) {
    let record = data
        .db
        .get_ue_collaterals(id)
        .unwrap()
        .into_iter()
        .find(|r| r.pubkey == pubkey(owner))
        .unwrap();
    let txn = data.db.read_txn().unwrap();
    let script = collateral::collateral_script_of(&*data.db, &txn, &record).unwrap();
    (record, script)
}

#[tokio::test]
async fn importvalidatorkey_lets_the_provider_sign_for_the_subnet_without_a_restart() {
    let EpochZeroFixture { _dir: dir, db, id } = EpochZeroFixture::new([1000; 4]).await;
    let data = Arc::new(provider_with_keys(db, dir.path(), &WalletRpc::default()));
    let (record, _) = collateral_of(&data, id, 3);
    let server = make_rpc_server(data.clone());
    let slash = serde_json::json!({
        "subnet_id": id, "txid": record.outpoint.txid, "vout": record.outpoint.vout,
    });

    let refused = rpc(&server, "signslash", slash.clone()).await;
    assert!(refused.get("error").is_some(), "{refused}");
    assert!(
        refused
            .to_string()
            .contains(&format!("no validator key for subnet {id}")),
        "{refused}"
    );

    let path = dir.path().join("validator.sk");
    std::fs::write(&path, hex::encode(secret(1).secret_bytes())).unwrap();
    let imported = rpc(
        &server,
        "importvalidatorkey",
        serde_json::json!({"subnet_id": id, "path": path}),
    )
    .await;
    assert_eq!(
        imported["result"]["pubkey"],
        serde_json::json!(pubkey(1)),
        "{imported}"
    );
    let signed = rpc(&server, "signslash", slash).await;
    assert!(signed["result"]["signature"].as_str().is_some(), "{signed}");
}

#[tokio::test]
async fn join_ue_uses_the_validator_key_of_the_subnet() {
    let (dir, db) = database().await;
    for n in [1, 2, 3] {
        create(&db, subnet(n));
    }
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    let join_to = |n: u8, owner: u8| {
        join_subnet_ue(
            &data,
            checked(subnet(n), owner, 22, 1).msg.join,
            2,
            (1, 4),
            None,
            false,
        )
    };
    for n in [1, 2] {
        hold_validator_key(&data, subnet(n), n);
        hold_eots_key(&data, subnet(n));
        let message = join_ue_of(&wallet, succeeded(join_to(n, n)));
        assert_eq!(message.join.subnet_id, subnet(n));
        assert_eq!(message.join.pubkey, pubkey(n));
        message.validate().unwrap();
        let mut wrong_key = message;
        wrong_key.join.pubkey = pubkey(3 - n);
        assert!(IpcJoinUeMsg::from_bytes(&wrong_key.to_bytes().unwrap()).is_err());
    }
    assert_keyless(join_to(3, 1), subnet(3));
    assert!(join_to(1, 1).is_ok());
}

#[tokio::test]
async fn unstakeue_signs_with_the_validator_key_of_the_subnet() {
    for n in [1, 2] {
        let f = EpochZeroFixture::new([1000; 4]).await;
        let id = f.id;
        let wallet = WalletRpc::default();
        wallet.0.lock().unwrap().tip = 1000;
        let (_dir, data) = provider(f, &wallet);
        set_processed(&data, 1000 - crate::confirmations());
        hold_validator_key(&data, id, n);
        hold_validator_key(&data, subnet(92), 3 - n);
        let (record, script) = collateral_of(&data, id, n);
        let exit = || unstake_ue_blocking(&data, GetSubnetParams { subnet_id: id }.into());

        succeeded(exit());

        let tx = wallet.0.lock().unwrap().submitted.pop().unwrap();
        assert_eq!(tx.input.len(), 1);
        assert_eq!(tx.input[0].previous_output, record.outpoint);
        let previous_outputs = [bitcoin::TxOut {
            value: record.value,
            script_pubkey: script.script_pubkey(&Secp256k1::new()).unwrap(),
        }];
        let digest = bitcoin::sighash::SighashCache::new(&tx)
            .taproot_script_spend_signature_hash(
                0,
                &bitcoin::sighash::Prevouts::All(&previous_outputs),
                bitcoin::taproot::TapLeafHash::from_script(
                    &script.exit_leaf(),
                    bitcoin::taproot::LeafVersion::TapScript,
                ),
                bitcoin::TapSighashType::Default,
            )
            .unwrap()
            .to_byte_array();
        let signature = bitcoin::secp256k1::schnorr::Signature::from_slice(
            tx.input[0].witness.iter().next().unwrap(),
        )
        .unwrap();
        assert_signature(&signature, digest, n, 3 - n);
        assert_keyless(
            unstake_ue_blocking(
                &data,
                GetSubnetParams {
                    subnet_id: subnet(93),
                }
                .into(),
            ),
            subnet(93),
        );
        assert!(exit().is_ok());
    }
}

#[tokio::test]
async fn checkpoint_signatures_use_the_validator_key_of_the_subnet() {
    for n in [1, 2] {
        let f = EpochZeroFixture::new([9000; 4]).await;
        let id = f.id;
        let mut request = f.message(&[]);
        request.change_address = None;
        let wallet = WalletRpc::default();
        record_funds(&f.db, f.id, &fund_utxos(&f.signer().address, 3));
        let (_dir, data) = provider(f, &wallet);
        set_processed(&data, FIXTURE_HEIGHT);
        hold_validator_key(&data, id, n);
        hold_validator_key(&data, subnet(92), 3 - n);
        let checkpoint = |msg: &IpcCheckpointSubnetMsg| {
            gen_checkpoint_psbt_blocking(&data, checkpoint_request(msg, None, FIXTURE_HEIGHT))
        };

        let response = succeeded(checkpoint(&request));

        let psbt = response.unsigned_psbt;
        assert!(!psbt.inputs.is_empty());
        assert_eq!(response.psbt_inputs_signatures.len(), psbt.inputs.len());
        let previous_outputs: Vec<_> = psbt
            .inputs
            .iter()
            .map(|input| input.witness_utxo.clone().unwrap())
            .collect();
        for (index, signature) in response.psbt_inputs_signatures.iter().enumerate() {
            let (script, version) = psbt.inputs[index].tap_scripts.values().next().unwrap();
            let digest = bitcoin::sighash::SighashCache::new(&psbt.unsigned_tx)
                .taproot_script_spend_signature_hash(
                    index,
                    &bitcoin::sighash::Prevouts::All(&previous_outputs),
                    bitcoin::taproot::TapLeafHash::from_script(script, *version),
                    bitcoin::TapSighashType::Default,
                )
                .unwrap()
                .to_byte_array();
            assert_signature(signature, digest, n, 3 - n);
        }
        let mut keyless = request.clone();
        keyless.subnet_id = subnet(93);
        assert_keyless(checkpoint(&keyless), subnet(93));
        assert!(checkpoint(&request).is_ok());
    }
}

#[tokio::test]
async fn slash_pre_signatures_use_the_validator_key_of_the_subnet() {
    for n in [1, 2] {
        let f = EpochZeroFixture::new([1000; 4]).await;
        let id = f.id;
        let (_dir, data) = provider(f, &WalletRpc::default());
        hold_validator_key(&data, id, n);
        hold_validator_key(&data, subnet(92), 3 - n);
        let (record, script) = collateral_of(&data, id, 3);
        let slash = |subnet_id| {
            sign_slash(
                Data::new(data.clone()),
                Params(SignSlashParams {
                    subnet_id,
                    txid: record.outpoint.txid,
                    vout: record.outpoint.vout,
                }),
            )
        };

        let response = succeeded(slash(id).await);

        assert_eq!(
            script.configuration.sorted_keys()[response.index as usize].0,
            pubkey(n)
        );
        let signature = bitcoin::secp256k1::schnorr::Signature::from_slice(
            &hex::decode(response.signature).unwrap(),
        )
        .unwrap();
        let digest =
            crate::slash::slash_sighash(&Secp256k1::new(), &script, record.outpoint, record.value)
                .unwrap();
        assert_signature(&signature, digest, n, 3 - n);
        assert_keyless(slash(subnet(93)).await, subnet(93));
        assert!(slash(id).await.is_ok());
    }
}

#[tokio::test]
async fn importvalidatorkey_of_a_missing_file_fails_and_leaves_the_keys_unchanged() {
    let f = EpochZeroFixture::new([1000; 4]).await;
    let id = f.id;
    let (dir, data) = provider(f, &WalletRpc::default());
    for subnet_id in [id, subnet(92)] {
        let params = ImportValidatorKeyParams {
            subnet_id,
            path: dir.path().join("missing.sk"),
        };
        let Err(e) = import_validator_key(Data::new(data.clone()), Params(params)).await else {
            panic!("imported a missing key file");
        };
        assert!(serde_json::to_string(&e).unwrap().contains("missing.sk"));
    }
    assert_eq!(
        data.validator_keys.of_subnet(id).unwrap(),
        (pubkey(1), secret(1))
    );
    assert!(data.validator_keys.of_subnet(subnet(92)).is_err());
}

/// A provider whose EOTS keys live in `dir`, with the monitor at Bitcoin height 100.
fn provider_with_keys(
    db: crate::db::HeedDb,
    dir: &std::path::Path,
    wallet: &WalletRpc,
) -> ServerData {
    let mut txn = db.write_txn().unwrap();
    db.set_last_processed_block(&mut txn, 100).unwrap();
    txn.commit().unwrap();
    wallet.0.lock().unwrap().tip = 100;
    let client = Arc::new(bitcoincore_rpc::Client::from_jsonrpc(
        jsonrpc::Client::with_transport(wallet.clone()),
    ));
    ServerData {
        db: Arc::new(db),
        btc_rpc: client,
        validator_keys: Arc::new(ValidatorKeys::load(dir).unwrap()),
        eots_keys: Arc::new(EotsKeys::load(dir.to_path_buf()).unwrap()),
    }
}

/// The join-ue message in the submitted reveal `txid`.
fn join_ue_of(wallet: &WalletRpc, txid: bitcoin::Txid) -> IpcJoinUeMsg {
    let reveal = wallet
        .0
        .lock()
        .unwrap()
        .submitted
        .iter()
        .find(|tx| tx.compute_txid() == txid)
        .unwrap()
        .clone();
    let [(_, IpcMessage::JoinUe { msg, .. })] = &IpcMessage::from_reveal_inputs(&reveal)[..] else {
        panic!("the reveal carries one join-ue message");
    };
    msg.clone()
}

/// The EOTS key and nonce commitment of the join-ue message in the submitted reveal `txid`.
fn pk_eots_of(
    wallet: &WalletRpc,
    txid: bitcoin::Txid,
) -> (bitcoin::XOnlyPublicKey, crate::eots::EotsNonceCommitment) {
    let msg = join_ue_of(wallet, txid);
    (msg.pk_eots, msg.nonce_commitment)
}

fn join(data: &ServerData, id: SubnetId, nonces: (u64, u32)) -> Result<bitcoin::Txid, String> {
    hold_validator_key(data, id, 1);
    hold_eots_key(data, id);
    join_subnet_ue(data, checked(id, 1, 22, 1).msg.join, 2, nonces, None, false)
        .map_err(|e| serde_json::to_string(&e).unwrap())
}

fn submitted(wallet: &WalletRpc) -> usize {
    wallet.0.lock().unwrap().submitted.len()
}

fn key_files_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("eots.") && (n.ends_with(".sk") || n.ends_with(".seed")))
        .collect();
    names.sort();
    names
}

/// A join carries the EOTS key imported for its subnet and the EOTS nonce commitment of the
/// imported nonce seed; a provider started again on the same files signs with the same key.
#[tokio::test]
async fn join_ue_carries_the_imported_eots_key_and_the_commitment_of_its_seed() {
    let (dir, db) = database().await;
    let (first, second) = (subnet(93), subnet(94));
    create(&db, first);
    create(&db, second);
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    let imported = [first, second].map(|id| hold_eots_key(&data, id));
    assert_ne!(imported[0], imported[1]);

    let first_txid = join(&data, first, (7, 50)).unwrap();
    let second_txid = join(&data, second, (3, 40)).unwrap();
    let (pk_first, commitment_first) = pk_eots_of(&wallet, first_txid);
    let (pk_second, commitment_second) = pk_eots_of(&wallet, second_txid);
    assert_eq!([pk_first, pk_second], imported);
    for txid in [first_txid, second_txid] {
        let msg = join_ue_of(&wallet, txid);
        assert_ne!(msg.pk_eots, msg.join.pubkey);
    }
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let seed_of = |id| crate::eots::EotsSeed::from_bytes(eots_secrets(id).1);
    for (id, pk) in [(first, pk_first), (second, pk_second)] {
        let key = bitcoin::secp256k1::SecretKey::from_slice(&eots_secrets(id).0).unwrap();
        assert_eq!(key.x_only_public_key(&secp).0, pk);
    }
    assert_eq!(
        commitment_first,
        crate::eots::commit_nonces(&seed_of(first), &first, 7, 50)
            .unwrap()
            .0
    );
    assert_eq!(
        commitment_second,
        crate::eots::commit_nonces(&seed_of(second), &second, 3, 40)
            .unwrap()
            .0
    );
    let hex20 = |n: u8| hex::encode([n; 20]);
    assert_eq!(
        key_files_in(dir.path()),
        [
            format!("eots.{}.seed", hex20(93)),
            format!("eots.{}.sk", hex20(93)),
            format!("eots.{}.seed", hex20(94)),
            format!("eots.{}.sk", hex20(94)),
        ]
    );

    // The vote databases stay open in `data`: the restart loads a copy of the files
    let again = tempfile::tempdir().unwrap();
    for name in key_files_in(dir.path()) {
        std::fs::copy(dir.path().join(&name), again.path().join(&name)).unwrap();
    }
    let restarted = crate::provider::eots_keys::EotsKeys::load(again.path().to_path_buf()).unwrap();
    assert_eq!(restarted.signers().len(), 2);
    for (id, pk, commitment) in [
        (first, pk_first, commitment_first),
        (second, pk_second, commitment_second),
    ] {
        let signer = restarted.signer_of(id).unwrap();
        let mut signer = signer.lock().unwrap();
        assert_eq!(signer.pk_eots(), pk);
        assert_eq!(signer.seed(), seed_of(id));
        // The vote at a committed height is signed by the subnet's key
        let vote = signer
            .sign(id, &[commitment], commitment.start, &[0x1b; 32])
            .unwrap();
        assert_eq!(vote.pk_eots, pk.serialize());
    }
}

#[tokio::test]
async fn join_ue_without_an_eots_key_for_the_subnet_is_refused_and_sends_nothing() {
    let (dir, db) = database().await;
    let id = subnet(95);
    create(&db, id);
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    hold_validator_key(&data, id, 1);
    let neighbor = subnet(97);
    let pk_neighbor = hold_eots_key(&data, neighbor);
    let neighbor_files = key_files_in(dir.path());
    let join_msg = || checked(id, 1, 22, 1).msg.join;

    let refused = refusal(join_subnet_ue(&data, join_msg(), 2, (7, 50), None, false).unwrap_err());
    assert!(
        refused.contains(&format!("no EOTS key for subnet {id}")),
        "{refused}"
    );
    assert!(refused.contains("--wallet-type eots"), "{refused}");
    assert_eq!(submitted(&wallet), 0);
    let calls = wallet.0.lock().unwrap().calls.clone();
    assert!(calls.iter().all(|m| m == "getblockcount"), "{calls:?}");
    assert_eq!(key_files_in(dir.path()), neighbor_files, "no EOTS key made");
    assert!(data.eots_keys.signer_of(id).is_err());
    assert_eq!(
        data.eots_keys
            .signer_of(neighbor)
            .unwrap()
            .lock()
            .unwrap()
            .pk_eots(),
        pk_neighbor
    );

    // With the EOTS key imported, the join is sent
    hold_eots_key(&data, id);
    assert!(join_subnet_ue(&data, join_msg(), 2, (7, 50), None, false).is_ok());
    assert_eq!(submitted(&wallet), 2);
}

#[tokio::test]
async fn importeotskey_stores_the_key_once_and_refuses_bad_files() {
    let (dir, db) = database().await;
    let id = subnet(96);
    let wallet = WalletRpc::default();
    let data = Arc::new(provider_with_keys(db, dir.path(), &wallet));
    let server = make_rpc_server(data.clone());
    let (key, seed) = (dir.path().join("made.sk"), dir.path().join("made.seed"));
    std::fs::write(&key, hex::encode(secret(24).secret_bytes())).unwrap();
    std::fs::write(&seed, hex::encode([0x5e; 32])).unwrap();
    let import = |path: &std::path::Path, nonce_seed_path: &std::path::Path| {
        rpc(
            &server,
            "importeotskey",
            serde_json::json!({"subnet_id": id, "path": path, "nonce_seed_path": nonce_seed_path}),
        )
    };

    let missing = dir.path().join("missing.seed");
    let refused = import(&key, &missing).await;
    assert!(refused.to_string().contains("missing.seed"), "{refused}");
    assert!(data.eots_keys.signer_of(id).is_err());

    let imported = import(&key, &seed).await;
    assert_eq!(
        imported["result"]["pk_eots"],
        serde_json::json!(pubkey(24)),
        "{imported}"
    );
    let signer = data.eots_keys.signer_of(id).unwrap();
    assert_eq!(*signer.lock().unwrap().seed().as_bytes(), [0x5e; 32]);

    // A second import for the subnet is refused and changes nothing
    std::fs::write(&key, hex::encode(secret(25).secret_bytes())).unwrap();
    let refused = import(&key, &seed).await;
    assert!(
        refused["error"].to_string().contains("holds an EOTS key"),
        "{refused}"
    );
    assert_eq!(
        data.eots_keys
            .signer_of(id)
            .unwrap()
            .lock()
            .unwrap()
            .pk_eots(),
        pubkey(24)
    );
    assert_eq!(
        *data
            .eots_keys
            .signer_of(id)
            .unwrap()
            .lock()
            .unwrap()
            .seed()
            .as_bytes(),
        [0x5e; 32]
    );
    assert!(wallet.0.lock().unwrap().calls.is_empty());
}

#[tokio::test]
async fn join_ue_is_refused_after_an_accepted_join_of_the_subnet() {
    let (dir, db) = database().await;
    let id = subnet(91);
    create(&db, id);
    let accepted = checked(id, 1, 22, 1);
    let mut txn = db.write_txn().unwrap();
    process_join_ue(
        &db,
        &mut txn,
        &accepted,
        Txid::from_byte_array([35; 32]),
        99,
        BlockHash::from_byte_array([99; 32]),
    )
    .unwrap();
    txn.commit().unwrap();
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);

    let refused = join(&data, id, (7, 50)).unwrap_err();
    assert!(refused.contains("a key joins a subnet once"), "{refused}");
    assert_eq!(submitted(&wallet), 0, "no transaction");
    // Another subnet is open to the validator
    create(&data.db, subnet(90));
    assert!(join(&data, subnet(90), (7, 50)).is_ok());
}

fn set_processed(data: &ServerData, height: u64) {
    let mut txn = data.db.write_txn().unwrap();
    data.db.set_last_processed_block(&mut txn, height).unwrap();
    txn.commit().unwrap();
}

/// Joins `id` from a wallet that has sent nothing before and processes the join as accepted
/// after three other joins: the subnet starts and the new EOTS key signs its votes.
fn accepted_join(
    data: &ServerData,
    wallet: &WalletRpc,
    id: SubnetId,
) -> crate::collateral::CheckedJoinUe {
    let txid = join(data, id, (7, 50)).unwrap();
    let reveal = wallet.0.lock().unwrap().submitted[1].clone();
    let [(_, IpcMessage::JoinUe { msg, .. })] = &IpcMessage::from_reveal_inputs(&reveal)[..] else {
        panic!("the reveal carries one join-ue message");
    };
    let mut accepted = crate::collateral::CheckedJoinUe {
        msg: msg.clone(),
        outpoint: OutPoint::new(reveal.input[0].previous_output.txid, 1),
        committee_number: 0,
    };
    // The collateral is read from the commit transaction, not from the message
    accepted.msg.join.collateral = Amount::from_sat(100_000);
    let mut txn = data.db.write_txn().unwrap();
    // Three other joins first: the fourth bootstraps the subnet
    for owner in 2..=4 {
        process_join_ue(
            &*data.db,
            &mut txn,
            &checked(id, owner, 30 + owner, owner),
            Txid::from_byte_array([owner; 32]),
            98,
            BlockHash::from_byte_array([98; 32]),
        )
        .unwrap();
    }
    process_join_ue(
        &*data.db,
        &mut txn,
        &accepted,
        txid,
        99,
        BlockHash::from_byte_array([99; 32]),
    )
    .unwrap();
    txn.commit().unwrap();
    accepted
}

#[tokio::test]
async fn a_stalled_join_leaves_signeotsvote_and_a_read_only_method_answering() {
    let (dir, db) = database().await;
    let (joined, joining) = (subnet(74), subnet(73));
    create(&db, joined);
    create(&db, joining);
    let wallet = WalletRpc::default();
    let data = Arc::new(provider_with_keys(db, dir.path(), &wallet));
    let accepted = accepted_join(&data, &wallet, joined);

    // A join to `joining` stalls at the node while sending, on this single-threaded runtime
    let gate = Arc::new(Gate::default());
    wallet.0.lock().unwrap().gate = Some(gate.clone());
    hold_validator_key(&data, joining, 1);
    hold_eots_key(&data, joining);
    let stalled = tokio::spawn(spawn_join_subnet_ue(
        data.clone(),
        checked(joining, 1, 22, 1).msg.join,
        2,
        (7, 50),
        None,
        false,
    ));
    while !gate.stalled() {
        tokio::task::yield_now().await;
    }
    assert!(gate.held(), "the join waits at the node");

    // Meanwhile a vote is signed and a read-only method answers
    let vote = sign_eots_vote(
        Data::new(data.clone()),
        Params(SignEotsVoteParams {
            subnet_id: joined,
            height: 10,
            block_hash: hex::encode([0x1a; 32]),
        }),
    )
    .await
    .unwrap_or_else(|e| panic!("{}", serde_json::to_string(&e).unwrap()));
    assert_eq!(vote.height, 10);
    assert_eq!(vote.pk_eots, accepted.msg.pk_eots.to_string());
    assert_eq!(
        get_confirmed_block_height(Data::new(data.clone()))
            .await
            .ok(),
        Some(100)
    );
    assert!(gate.held(), "answered while the join waited");
    assert!(!stalled.is_finished(), "the join still waits");
    gate.open();
    assert!(stalled.await.unwrap().is_ok());
    assert_eq!(submitted(&wallet), 4);
}

/// `signeotsvote` waiting for the EOTS key, which another signing holds, leaves a read-only
/// method answering on this single-threaded runtime; the EOTS vote is stored when it is returned.
#[tokio::test]
async fn signeotsvote_waiting_for_the_eots_key_leaves_a_read_only_method_answering() {
    let (dir, db) = database().await;
    let id = subnet(74);
    create(&db, id);
    let wallet = WalletRpc::default();
    let data = Arc::new(provider_with_keys(db, dir.path(), &wallet));
    accepted_join(&data, &wallet, id);
    let signer = data
        .eots_keys
        .signer_of(id)
        .expect("the EOTS key of the subnet");

    let gate = Arc::new(Gate::default());
    let holder = std::thread::spawn({
        let (signer, gate) = (signer.clone(), gate.clone());
        move || {
            let _held = signer.lock().unwrap();
            gate.wait();
        }
    });
    while !gate.stalled() {
        tokio::task::yield_now().await;
    }
    let signing = tokio::spawn(sign_eots_vote(
        Data::new(data.clone()),
        Params(SignEotsVoteParams {
            subnet_id: id,
            height: 10,
            block_hash: hex::encode([0x1a; 32]),
        }),
    ));
    tokio::task::yield_now().await;
    assert_eq!(
        get_confirmed_block_height(Data::new(data.clone()))
            .await
            .ok(),
        Some(100)
    );
    assert!(gate.held(), "answered while the EOTS key was held");
    assert!(
        !signing.is_finished(),
        "the EOTS vote waits for the EOTS key"
    );
    gate.open();
    holder.join().unwrap();
    let vote = signing
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{}", serde_json::to_string(&e).unwrap()));
    let stored = signer.lock().unwrap().signed(id, 10).unwrap();
    assert_eq!(
        stored.map(|stored| EotsVoteJson::from(&stored).signature),
        Some(vote.signature)
    );
}

fn refusal(e: JsonRpcError) -> String {
    serde_json::to_string(&e).unwrap()
}

#[tokio::test]
async fn join_ue_checks_the_validator_key_the_epochs_and_the_nonce_range() {
    let (dir, db) = database().await;
    let id = subnet(60);
    create(&db, id);
    // With epochs of one Bitcoin block, the timeout of --epochs 3 is allowed at the next height
    let mut genesis = db.get_subnet_genesis_info(id).unwrap().unwrap();
    genesis.create_subnet_msg.epoch_length = 1;
    genesis.create_subnet_msg.max_timeout = 2;
    let mut txn = db.write_txn().unwrap();
    db.save_subnet_genesis_info(&mut txn, id, &genesis).unwrap();
    txn.commit().unwrap();
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    hold_validator_key(&data, id, 1);
    hold_eots_key(&data, id);
    let request = |join: IpcJoinSubnetMsg, epochs, nonces| {
        refusal(join_subnet_ue(&data, join, epochs, nonces, None, false).unwrap_err())
    };
    let join = || checked(id, 1, 22, 1).msg.join;

    let mut other_key = join();
    other_key.pubkey = pubkey(2);
    let refused = request(other_key, 2, (7, 50));
    assert!(refused.contains(&pubkey(2).to_string()), "{refused}");

    // min_timeout 1, max_timeout 2
    for epochs in [0, 3] {
        let refused = request(join(), epochs, (7, 50));
        assert!(refused.contains("max_timeout 2"), "{refused}");
    }

    for nonces in [(0, 1), (1, 0)] {
        let refused = request(join(), 2, nonces);
        assert!(
            refused.contains("eots_nonce_count") || refused.contains("start >= 1"),
            "{refused}"
        );
    }
    assert_eq!(submitted(&wallet), 0);

    // The smallest range is accepted and carried as requested
    let txid = succeeded(join_subnet_ue(&data, join(), 2, (1, 1), None, false));
    let (_, commitment) = pk_eots_of(&wallet, txid);
    assert_eq!((commitment.start, commitment.count), (1, 1));
}

/// The root of a one-height commitment is the leaf hash of the public nonce whose secret nonce is
/// HMAC-SHA256 of the nonce seed over the subnet's `txid20`, the height and the first 1-byte
/// counter that gives a valid secret key.
#[test]
fn join_nonce_commitment_is_the_hmac_of_the_seed_over_the_subnet_and_height() {
    use hmac::{Hmac, Mac};
    use sha2::{Digest, Sha256};
    crate::eth_utils::set_fvm_network();
    for (n, seed, height) in [
        (1, [3; 32], 0x0100_0000_0000_0001_u64),
        (2, [3; 32], 0x0100_0000_0000_0001_u64),
        (1, [4; 32], 0x0100_0000_0000_0001_u64),
        (1, [3; 32], 0x0200_0000_0000_0002_u64),
    ] {
        let id = subnet(n);
        let dir = tempfile::tempdir().unwrap();
        let (key_path, seed_path) = (dir.path().join("made.sk"), dir.path().join("made.seed"));
        std::fs::write(&key_path, hex::encode([2; 32])).unwrap();
        std::fs::write(&seed_path, hex::encode(seed)).unwrap();
        let keys = EotsKeys::load(dir.path().join("keys")).unwrap();
        keys.import(id, &key_path, &seed_path).unwrap();
        // These subnet heights have identical little-endian and big-endian encodings
        assert_eq!(height.to_le_bytes(), height.to_be_bytes());
        // k = HMAC-SHA256(s, txid20 ‖ h ‖ c) for the first counter c with 0 < k < n; k and n − k
        // give the same x-only public nonce
        let nonce = (0..=u8::MAX)
            .find_map(|counter| {
                let mut hmac = Hmac::<Sha256>::new_from_slice(&seed).unwrap();
                hmac.update(&[n; 20]);
                hmac.update(&height.to_le_bytes());
                hmac.update(&[counter]);
                let k: [u8; 32] = hmac.finalize().into_bytes().into();
                bitcoin::secp256k1::SecretKey::from_slice(&k).ok()
            })
            .unwrap();
        let nonce_x = nonce.x_only_public_key(&Secp256k1::new()).0.serialize();
        let mut leaf = Sha256::new();
        leaf.update([0]);
        leaf.update(nonce_x);
        let expected_root: [u8; 32] = leaf.finalize().into();

        let msg = signed_join(
            &keys.signer_of(id).unwrap(),
            checked(id, 1, 22, 1).msg.join,
            151,
            (height, 1),
            &secret(1),
        )
        .unwrap_or_else(|e| panic!("{}", refusal(e)));

        assert_eq!(msg.nonce_commitment.start, height);
        assert_eq!(msg.nonce_commitment.count, 1);
        assert_eq!(msg.nonce_commitment.root, expected_root);
    }
}

#[tokio::test]
async fn a_lagging_monitor_does_not_refuse_a_join() {
    let (dir, db) = database().await;
    let id = subnet(61);
    create(&db, id);
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    // The monitor lags the tip of 100 by CONFIRMATIONS Bitcoin blocks
    set_processed(&data, 100 - crate::confirmations());

    let txid = join(&data, id, (7, 50)).unwrap();
    assert_eq!(submitted(&wallet), 2, "commit and reveal");
    // Before activation the timeout counts from the next Bitcoin block
    let reveal = wallet.0.lock().unwrap().submitted[1].clone();
    assert_eq!(reveal.compute_txid(), txid);
    let [(_, IpcMessage::JoinUe { msg, .. })] = &IpcMessage::from_reveal_inputs(&reveal)[..] else {
        panic!("the reveal carries one join-ue message");
    };
    assert_eq!(u64::from(msg.timeout), 100 + 1 + (2 + 3) * 10);
}

#[tokio::test]
async fn before_activation_the_join_timeout_counts_from_the_next_bitcoin_block() {
    let (dir, db) = database().await;
    let id = subnet(66);
    create(&db, id);
    // CONFIRMATIONS + 1 >= K with epochs of one Bitcoin block
    let mut genesis = db.get_subnet_genesis_info(id).unwrap().unwrap();
    genesis.create_subnet_msg.epoch_length = 1;
    let mut txn = db.write_txn().unwrap();
    db.save_subnet_genesis_info(&mut txn, id, &genesis).unwrap();
    txn.commit().unwrap();
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    hold_validator_key(&data, id, 1);
    hold_eots_key(&data, id);
    let n = genesis.create_subnet_msg.min_timeout;

    let txid = join_subnet_ue(
        &data,
        checked(id, 1, 22, 1).msg.join,
        n,
        (7, 50),
        None,
        false,
    )
    .map_err(refusal)
    .unwrap();

    let timeout = join_ue_of(&wallet, txid).timeout;
    assert_eq!(u64::from(timeout), 100 + 1 + (u64::from(n) + 3));
    let context = join_context(&data, id, 100 + 1).map_err(refusal).unwrap();
    assert!(context.check_timeout(timeout, 100 + 1).is_ok());
}

/// A provider for the subnet of `f`, active with `H_0 = 1000` and `K = 90`, that holds the keys of
/// validator 5: the node's tip at 1093 and the monitor's state at 1087, in epoch 1, as with
/// `CONFIRMATIONS = 6`.
fn active_at_1087(
    f: EpochZeroFixture,
    wallet: &WalletRpc,
) -> (tempfile::TempDir, ServerData, crate::db::SubnetGenesisInfo) {
    let first = f.message(&[1, 2, 3, 4]);
    let (tx, reveal) = f.transactions(&first);
    f.accept(&first, &tx, 110);
    f.reveal(&reveal, 111).unwrap();
    f.cutoff(111);
    let EpochZeroFixture { _dir: dir, db, id } = f;
    let mut genesis = db.get_subnet_genesis_info(id).unwrap().unwrap();
    genesis.create_subnet_msg.epoch_length = 90;
    let mut state = db.get_subnet_state(id).unwrap().unwrap();
    assert_eq!(state.epoch, 1);
    state.h_0 = Some(1000);
    let mut txn = db.write_txn().unwrap();
    db.save_subnet_genesis_info(&mut txn, id, &genesis).unwrap();
    db.save_subnet_state(&mut txn, id, &state, 0).unwrap();
    txn.commit().unwrap();
    let data = provider_with_keys(db, dir.path(), wallet);
    set_processed(&data, 1093 - crate::confirmations());
    wallet.0.lock().unwrap().tip = 1093;
    hold_validator_key(&data, id, 5);
    hold_eots_key(&data, id);
    (dir, data, genesis)
}

#[tokio::test]
async fn after_activation_the_join_timeout_counts_from_the_epoch_at_the_next_bitcoin_block() {
    let wallet = WalletRpc::default();
    let (_dir, data, genesis) = active_at_1087(EpochZeroFixture::new([9000; 4]).await, &wallet);
    let id = genesis.subnet_id;

    let txid = join_subnet_ue(
        &data,
        checked(id, 5, 25, 5).msg.join,
        1,
        (7, 50),
        None,
        false,
    )
    .map_err(refusal)
    .unwrap();

    let timeout = join_ue_of(&wallet, txid).timeout;
    // The monitor's join check at Bitcoin block 1094, in epoch 2
    let monitor = crate::collateral::JoinContext {
        named: vec![],
        epoch: 2,
        h_0: Some(1000),
        epoch_length: 90,
        min_timeout: 1,
        max_timeout: 1000,
    };
    assert!(
        monitor.check_timeout(timeout, 1094).is_ok(),
        "timeout {timeout}"
    );
}

#[tokio::test]
async fn after_activation_a_join_for_two_epochs_times_out_at_the_end_of_epoch_seven() {
    let wallet = WalletRpc::default();
    let (_dir, data, genesis) = active_at_1087(EpochZeroFixture::new([9000; 4]).await, &wallet);
    let id = genesis.subnet_id;

    let txid = join_subnet_ue(
        &data,
        checked(id, 5, 25, 5).msg.join,
        2,
        (7, 50),
        None,
        false,
    )
    .map_err(refusal)
    .unwrap();

    assert_eq!(join_ue_of(&wallet, txid).timeout, 1630);
}

#[tokio::test]
async fn after_activation_a_join_in_the_last_5_bitcoin_blocks_of_an_epoch_needs_the_confirmation() {
    let wallet = WalletRpc::default();
    let (_dir, data, genesis) = active_at_1087(EpochZeroFixture::new([9000; 4]).await, &wallet);
    let id = genesis.subnet_id;
    let join_at = |next_height: u64, fee_rate: Option<u64>, confirm: bool| {
        wallet.0.lock().unwrap().tip = next_height - 1;
        set_processed(&data, next_height - 1 - crate::confirmations());
        let sent = submitted(&wallet);
        let answer = join_subnet_ue(
            &data,
            checked(id, 5, 25, 5).msg.join,
            1,
            (7, 50),
            fee_rate,
            confirm,
        )
        .map(|txid| join_ue_of(&wallet, txid).timeout)
        .map_err(|e| serde_json::to_value(&e).unwrap());
        assert_eq!(
            submitted(&wallet) - sent,
            if answer.is_ok() { 2 } else { 0 }
        );
        answer
    };

    // Epoch 2 ends at its cutoff H_2 = 1000 + 2 · 90: T = H_0 + (2 + 1 + 3) · K with and without
    // the confirmation
    for (next_height, refused) in [(1175, false), (1176, true), (1180, true)] {
        if refused {
            let e = join_at(next_height, None, false).unwrap_err();
            assert_eq!(e["code"], -32006, "{e}");
            assert_eq!(e["data"]["conditions"].as_array().unwrap().len(), 1, "{e}");
            assert!(
                e.to_string().contains("may be included after the cutoff"),
                "{e}"
            );
        } else {
            assert_eq!(join_at(next_height, None, false), Ok(1540));
        }
        assert_eq!(join_at(next_height, None, true), Ok(1540), "{next_height}");
    }
    // A high fee near the cutoff: the error gives both conditions, one confirmation covers both
    let e = join_at(1176, Some(150), false).unwrap_err();
    let conditions = e["data"]["conditions"].as_array().unwrap();
    assert_eq!(conditions.len(), 2, "{e}");
    assert_eq!(conditions[0], "fee rate above 100 sat/vB");
    assert_eq!(join_at(1176, Some(150), true), Ok(1540));
}

#[tokio::test]
async fn before_activation_a_join_needs_no_confirmation_at_any_bitcoin_block() {
    let (dir, db) = database().await;
    let id = subnet(67);
    create(&db, id);
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    // Every Bitcoin block of a span of K = 10
    for tip in 100..110 {
        wallet.0.lock().unwrap().tip = tip;
        set_processed(&data, tip);
        join(&data, id, (7, 50)).unwrap();
    }
}

#[tokio::test]
async fn the_total_power_at_a_join_counts_the_collaterals_from_the_epoch_at_the_next_bitcoin_block()
{
    // Four collaterals of power 10 that time out at 1400: after H_4 = 1360, not after H_5 = 1450.
    // A collateral of the maximum total power fits only without them.
    let wallet = WalletRpc::default();
    let (_dir, data, genesis) = active_at_1087(EpochZeroFixture::new([1400; 4]).await, &wallet);
    let id = genesis.subnet_id;
    let mut join = checked(id, 5, 25, 5).msg.join;
    let unit = genesis.create_subnet_msg.power_unit().to_sat();
    join.collateral = Amount::from_sat(u64::from(crate::multisig::MAX_TOTAL_POWER) * unit);

    join_subnet_ue(&data, join, 1, (7, 50), None, false)
        .map_err(refusal)
        .unwrap();

    assert_eq!(submitted(&wallet), 2);
}

#[tokio::test]
async fn join_ue_is_refused_when_the_key_is_not_in_the_whitelist() {
    let (dir, db) = database().await;
    let id = subnet(62);
    create(&db, id);
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    hold_validator_key(&data, id, 1);
    hold_eots_key(&data, id);
    let mut genesis = data.db.get_subnet_genesis_info(id).unwrap().unwrap();
    let join_msg = checked(id, 1, 22, 1).msg.join;
    genesis
        .create_subnet_msg
        .whitelist
        .retain(|key| *key != join_msg.pubkey);
    let mut txn = data.db.write_txn().unwrap();
    data.db
        .save_subnet_genesis_info(&mut txn, id, &genesis)
        .unwrap();
    txn.commit().unwrap();

    let refused = refusal(join_subnet_ue(&data, join_msg, 2, (7, 50), None, false).unwrap_err());
    assert!(refused.contains("not whitelisted"), "{refused}");
    assert_eq!(submitted(&wallet), 0);
}

#[tokio::test]
async fn join_ue_is_refused_when_the_timeout_is_not_a_bitcoin_block_height() {
    let (dir, db) = database().await;
    let id = subnet(63);
    create(&db, id);
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    let tip = u64::from(collateral::LOCKTIME_THRESHOLD) - 10;
    wallet.0.lock().unwrap().tip = tip;
    set_processed(&data, tip - crate::confirmations());

    let refused = join(&data, id, (7, 50)).unwrap_err();
    assert!(refused.contains("choose fewer --epochs"), "{refused}");
    assert_eq!(submitted(&wallet), 0);
}

#[tokio::test]
async fn join_ue_is_refused_with_a_collateral_above_the_maximum_power() {
    let (dir, db) = database().await;
    let id = subnet(64);
    create(&db, id);
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    hold_validator_key(&data, id, 1);
    hold_eots_key(&data, id);
    let genesis = data.db.get_subnet_genesis_info(id).unwrap().unwrap();
    let mut join_msg = checked(id, 1, 22, 1).msg.join;
    let unit = genesis.create_subnet_msg.power_unit().to_sat();
    let above = u64::from(crate::multisig::MAX_TOTAL_POWER) + 1;
    join_msg.collateral = Amount::from_sat(above * unit);

    let refused = refusal(join_subnet_ue(&data, join_msg, 2, (7, 50), None, false).unwrap_err());
    assert!(refused.contains("collateral too high"), "{refused}");
    assert!(refused.contains("smaller --collateral"), "{refused}");
    assert_eq!(submitted(&wallet), 0);
}

#[tokio::test]
async fn join_ue_is_refused_when_an_accepted_join_carries_its_eots_key() {
    let (dir, db) = database().await;
    let id = subnet(65);
    create(&db, id);
    // Validator 2 joined the subnet with the EOTS key imported for validator 1
    let mut txn = db.write_txn().unwrap();
    process_join_ue(
        &db,
        &mut txn,
        &checked(id, 2, 23, 5),
        Txid::from_byte_array([36; 32]),
        99,
        BlockHash::from_byte_array([99; 32]),
    )
    .unwrap();
    txn.commit().unwrap();
    let (key, seed) = (dir.path().join("made.sk"), dir.path().join("made.seed"));
    std::fs::write(&key, hex::encode(secret(23).secret_bytes())).unwrap();
    std::fs::write(&seed, hex::encode([0x5e; 32])).unwrap();
    let wallet = WalletRpc::default();
    let data = provider_with_keys(db, dir.path(), &wallet);
    data.eots_keys.import(id, &key, &seed).unwrap();

    let refused = join(&data, id, (7, 50)).unwrap_err();
    assert!(
        refused.contains(&format!("EOTS key {} was registered", pubkey(23))),
        "{refused}"
    );
    assert_eq!(submitted(&wallet), 0);
}

/// `H_0` and `K` of `SubnetFixture`
const H_0: u64 = 1_000;
const K: u64 = 100;

/// The configuration of validators 1, 2, 3 and `last`, each of power 1, with threshold 3.
fn configuration_with(id: SubnetId, last: u8) -> SubnetCommittee {
    let validators: Vec<_> = [1, 2, 3, last]
        .into_iter()
        .map(|n| SubnetValidator {
            pubkey: pubkey(n),
            subnet_address: alloy_primitives::Address::repeat_byte(n),
            power: 1,
            collateral: Amount::from_sat(1_000),
            backup_address: backup_address().into_unchecked(),
            ip: "127.0.0.1:26656".parse().unwrap(),
            join_txid: Txid::from_byte_array([n; 32]),
        })
        .collect();
    let keys: Vec<_> = validators.iter().map(|v| (v.pubkey, v.power)).collect();
    let address =
        multisig::create_subnet_multisig_address(&Secp256k1::new(), &id, &keys, 3, network())
            .unwrap();
    SubnetCommittee {
        configuration_number: 0,
        threshold: 3,
        validators,
        multisig_address: address.into_unchecked(),
    }
}

fn backup_address() -> Address {
    Address::p2tr(&Secp256k1::new(), pubkey(50), None, network())
}

/// A provider for a subnet with `K = 100`, `min_timeout = 1` and `max_timeout = 4`, the node's tip
/// at `tip` and the monitor at `processed`. Without `h_0`, the subnet has not bootstrapped. With
/// `h_0`, the subnet is active and the database holds a configuration for each of epochs 1 to 5
/// (and up to the monitor's epoch), each with its own multisig unless `equal_multisigs`.
struct SubnetFixture {
    data: Arc<ServerData>,
    wallet: WalletRpc,
    id: SubnetId,
    _dir: tempfile::TempDir,
}

impl SubnetFixture {
    async fn new(tip: u64, processed: u64, h_0: Option<u64>, equal_multisigs: bool) -> Self {
        let (dir, db) = database().await;
        let id = subnet(90);
        let genesis = crate::db::SubnetGenesisInfo {
            subnet_id: id,
            create_subnet_msg: IpcCreateSubnetMsg {
                min_validator_stake: Amount::from_sat(1_000),
                power_unit_exponent: 3,
                min_validators: 4,
                bottomup_check_period: 10,
                active_validators_limit: 100,
                min_cross_msg_fee: Amount::from_sat(546),
                whitelist: (1..=4).map(pubkey).collect(),
                epoch_length: K,
                min_timeout: 1,
                max_timeout: 4,
                min_deposit: Amount::from_sat(546),
                kill_vote_period: 10,
                kill_delay_period: 2,
            },
            create_msg_block_height: 900,
            bootstrapped: h_0.is_some(),
            genesis_block_height: h_0.map(|_| 950),
            genesis_validators: configuration_with(id, 4).validators,
        };
        let epoch = h_0.map_or(0, |h| processed.saturating_sub(h) / K + 1);
        let last_key = |e: u64| if equal_multisigs { 4 } else { 4 + e as u8 };
        let state = crate::db::SubnetState {
            id,
            committee_number: if epoch == 0 { 0 } else { 10 + epoch },
            committee: configuration_with(id, if epoch == 0 { 4 } else { last_key(epoch) }),
            waiting_committee: None,
            last_checkpoint_number: None,
            killed: crate::db::SubnetKillState::NotKilled,
            marked_for_kill_checkpoint_number: None,
            epoch,
            h_0,
            last_rotation_epoch: 0,
            pending_multisig_changes: vec![],
        };
        let mut txn = db.write_txn().unwrap();
        db.save_subnet_genesis_info(&mut txn, id, &genesis).unwrap();
        if h_0.is_some() {
            db.save_subnet_state(&mut txn, id, &state, 0).unwrap();
        }
        db.save_committee(&mut txn, id, 0, &configuration_with(id, 4))
            .unwrap();
        db.save_epoch_committee_number(&mut txn, id, 0, 0).unwrap();
        for e in 1..=epoch.max(5) {
            db.save_committee(&mut txn, id, 10 + e, &configuration_with(id, last_key(e)))
                .unwrap();
            db.save_epoch_committee_number(&mut txn, id, e, 10 + e)
                .unwrap();
        }
        txn.commit().unwrap();
        let wallet = WalletRpc::default();
        let data = Arc::new(provider_with_keys(db, dir.path(), &wallet));
        hold_validator_key(&data, id, 1);
        set_processed(&data, processed);
        wallet.0.lock().unwrap().tip = tip;
        Self {
            data,
            wallet,
            id,
            _dir: dir,
        }
    }

    fn genesis(&self) -> crate::db::SubnetGenesisInfo {
        self.data
            .db
            .get_subnet_genesis_info(self.id)
            .unwrap()
            .unwrap()
    }

    fn state(&self) -> crate::db::SubnetState {
        self.data.db.get_subnet_state(self.id).unwrap().unwrap()
    }

    fn join(&self, collateral: u64) -> IpcJoinSubnetMsg {
        IpcJoinSubnetMsg {
            subnet_id: self.id,
            collateral: Amount::from_sat(collateral),
            ip: "127.0.0.1:26656".parse().unwrap(),
            backup_address: backup_address().into_unchecked(),
            pubkey: pubkey(20),
        }
    }

    fn plan(&self, previous: Option<u64>, p_h: u64) -> CheckpointPlan {
        let finalities = ParentFinalities {
            parent_finality_height: p_h,
            previous_parent_finality_height: previous,
        };
        CheckpointPlan::of_finalities(&self.data.db, &self.genesis(), &self.state(), finalities)
            .unwrap_or_else(|e| panic!("{}", refusal(e)))
    }

    /// The multisig of the configuration of `epoch`, `MS(C_wlist)` for epoch 0.
    fn epoch_address(&self, epoch: u64) -> Address {
        if epoch == 0 {
            self.genesis()
                .create_subnet_msg
                .multisig_address_from_whitelist(&self.id)
                .unwrap()
        } else {
            self.data
                .db
                .get_committee(self.id, 10 + epoch)
                .unwrap()
                .unwrap()
                .address_checked()
        }
    }

    /// Records an unspent collateral UTXO of validator `owner`.
    fn add_collateral(&self, owner: u8, value: u64, timeout: u32) -> OutPoint {
        let outpoint = OutPoint::new(Txid::from_byte_array([owner + 100; 32]), 1);
        let record = UeCollateral {
            subnet_id: self.id,
            pubkey: pubkey(owner),
            outpoint,
            value: Amount::from_sat(value),
            timeout,
            pk_eots: pubkey(owner + 60),
            committee_number: self
                .data
                .db
                .get_subnet_state(self.id)
                .unwrap()
                .map_or(0, |s| s.committee_number),
            ip: "127.0.0.1:26656".parse().unwrap(),
            backup_address: backup_address().into_unchecked(),
            join_txid: Txid::from_byte_array([owner; 32]),
            accepted_height: 0,
            spent: None,
        };
        let mut txn = self.data.db.write_txn().unwrap();
        self.data.db.add_ue_collateral(&mut txn, &record).unwrap();
        txn.commit().unwrap();
        outpoint
    }

    fn submitted(&self) -> Vec<bitcoin::Transaction> {
        self.wallet.0.lock().unwrap().submitted.clone()
    }
}

/// `error` is the refusal for Bitcoin height `requested`, with the monitor at `processed`.
fn assert_monitor_behind_at(error: JsonRpcError, requested: u64, processed: u64) {
    let actual = serde_json::to_value(error).unwrap();
    let expected = RpcError::MonitorBehind {
        requested,
        processed,
    };
    assert_eq!(actual["code"], expected.code());
    assert_eq!(actual["message"], expected.message());
}

/// The next Bitcoin block is `tip + 1` once the monitor has processed `tip − CONFIRMATIONS − 1`.
/// One Bitcoin block below, the provider refuses after reading the tip only.
#[tokio::test]
async fn next_block_height_waits_for_the_monitor_at_tip_minus_confirmations_minus_one() {
    let tip = 1_000 + crate::confirmations() + 1;
    for (processed, next) in [(999, None), (1_000, Some(tip + 1)), (tip, Some(tip + 1))] {
        let f = SubnetFixture::new(tip, processed, None, true).await;
        let calls_before = f.wallet.0.lock().unwrap().calls.len();
        match (next_block_height(&f.data), next) {
            (Ok(height), Some(next)) => assert_eq!(height, next),
            (Err(error), None) => {
                assert_monitor_behind_at(error, 1_000, 999);
                let calls = f.wallet.0.lock().unwrap().calls.clone();
                assert!(calls[calls_before..].iter().all(|m| m == "getblockcount"));
            }
            (result, _) => panic!("monitor at {processed}: {:?}", result.map_err(refusal)),
        }
    }
}

/// A deposit pays the configuration of the last processed Bitcoin block, also when the next
/// Bitcoin block is in the next epoch.
#[tokio::test]
async fn fundsubnet_pays_the_configuration_of_the_last_processed_bitcoin_block() {
    let processed = 1_100 - crate::confirmations().min(1);
    let f = SubnetFixture::new(1_100, processed, Some(H_0), false).await;
    let expected = f.state().committee.address_checked();
    let deposit = IpcFundSubnetMsg {
        subnet_id: f.id,
        amount: Amount::from_sat(10_000),
        address: alloy_primitives::Address::repeat_byte(70),
    };
    // The wallet's fee is 10% of this deposit
    let request = FeeRequest {
        msg: deposit,
        fee_rate: None,
        confirm: true,
    };
    succeeded(fund_subnet(Data::new(f.data.clone()), Params(request)).await);
    let sent = f.submitted();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].output.iter().any(
        |o| o.script_pubkey == expected.script_pubkey() && o.value == Amount::from_sat(10_000)
    ));
}

/// The join context has the epoch of the next Bitcoin block, from which the timeout counts.
#[tokio::test]
async fn join_context_and_timeout_take_the_epoch_of_the_next_bitcoin_block() {
    let f = SubnetFixture::new(1_100, 1_099, Some(H_0), false).await;
    for (next_height, epoch, timeout) in [(1_100, 1, 1_500), (1_101, 2, 1_600)] {
        let context = join_context(&f.data, f.id, next_height)
            .map_err(refusal)
            .unwrap();
        assert_eq!(context.epoch, epoch, "next Bitcoin height {next_height}");
        assert_eq!(
            join_timeout(&f.genesis(), &context, 1, next_height).ok(),
            Some(timeout),
            "next Bitcoin height {next_height}"
        );
    }
}

#[tokio::test]
async fn join_context_names_the_configurations_of_the_last_processed_bitcoin_block() {
    let f = SubnetFixture::new(1_100, 1_099, Some(H_0), false).await;
    let context = join_context(&f.data, f.id, 1_101).map_err(refusal).unwrap();
    let named: Vec<_> = context.named.iter().map(|(_, c)| c.keys.clone()).collect();
    assert!(named.contains(&f.state().committee.configuration().keys));
    let epoch_2 = f.data.db.get_committee(f.id, 12).unwrap().unwrap();
    assert!(!named.contains(&epoch_2.configuration().keys));
}

#[tokio::test]
async fn join_timeout_accepts_epochs_from_min_timeout_to_max_timeout() {
    for h_0 in [None, Some(H_0)] {
        let f = SubnetFixture::new(1_100, 1_099, h_0, true).await;
        let context = join_context(&f.data, f.id, 1_101).map_err(refusal).unwrap();
        for (epochs, accepted) in [(0, false), (1, true), (4, true), (5, false)] {
            assert_eq!(
                join_timeout(&f.genesis(), &context, epochs, 1_101).is_ok(),
                accepted,
                "H_0={h_0:?}, epochs={epochs}"
            );
        }
    }
}

/// The total power at a join, with the collaterals of the epoch of the next Bitcoin block, is at
/// most `MAX_TOTAL_POWER`. A collateral that times out by `H_{e+3}` does not count.
#[tokio::test]
async fn join_total_power_at_the_next_bitcoin_block_is_at_most_the_maximum() {
    let max = u64::from(crate::multisig::MAX_TOTAL_POWER);
    // (H_0, timeout of the collaterals, power of validator 1, next Bitcoin height, collateral
    // of the join, accepted)
    for (h_0, timeout, power, next_height, collateral, accepted) in [
        (None, 10_000, max - 4, 1_101, 1_000, true),
        (None, 10_000, max - 4, 1_101, 2_000, false),
        (Some(H_0), 10_000, max - 4, 1_101, 1_000, true),
        (Some(H_0), 10_000, max - 4, 1_101, 2_000, false),
        (Some(H_0), 1_500, max - 3, 1_100, 1_000, false),
        (Some(H_0), 1_500, max - 3, 1_101, 1_000, true),
    ] {
        let f = SubnetFixture::new(1_100, 1_099, h_0, true).await;
        for owner in 1..=4 {
            let power = if owner == 1 { power } else { 1 };
            f.add_collateral(owner, power * 1_000, timeout);
        }
        let join = f.join(collateral);
        assert_eq!(
            check_total_power(&f.data, &f.genesis(), &join, next_height).is_ok(),
            accepted,
            "H_0={h_0:?}, timeout {timeout}, next Bitcoin height {next_height}, collateral={collateral}"
        );
    }
}

/// An exit spends the collateral whose timeout is at most the node's tip, to its backup address.
#[tokio::test]
async fn unstakeue_spends_the_collateral_whose_timeout_is_at_most_the_tip() {
    let tip = 2_000 + crate::confirmations();
    for (timeout, accepted) in [(tip - 1, true), (tip, true), (tip + 1, false)] {
        let f = SubnetFixture::new(tip, 2_000, Some(H_0), true).await;
        let outpoint = f.add_collateral(1, 100_000, timeout as u32);
        let result = unstake_ue_blocking(&f.data, GetSubnetParams { subnet_id: f.id }.into());
        assert_eq!(result.is_ok(), accepted, "timeout {timeout}");
        let sent = f.submitted();
        if accepted {
            assert_eq!(sent.len(), 1);
            let inputs: Vec<_> = sent[0].input.iter().map(|i| i.previous_output).collect();
            assert_eq!(inputs, vec![outpoint]);
            assert_eq!(
                sent[0].output[0].script_pubkey,
                backup_address().script_pubkey()
            );
        } else {
            assert!(sent.is_empty());
        }
    }
}

#[tokio::test]
async fn a_parent_finality_is_accepted_up_to_the_last_processed_bitcoin_height() {
    let f = SubnetFixture::new(2_000, 1_200, Some(H_0), false).await;
    for (p_h, accepted) in [(1_199, true), (1_200, true), (1_201, false)] {
        let result = ParentFinalities {
            parent_finality_height: p_h,
            previous_parent_finality_height: Some(1_099),
        }
        .check_processed(&f.data.db);
        assert_eq!(result.is_ok(), accepted, "parent finality {p_h}");
        if let Err(error) = result {
            assert!(matches!(
                error,
                RpcError::MonitorBehind {
                    requested: 1_201,
                    processed: 1_200
                }
            ));
        }
    }
}

#[test]
fn a_checkpoint_request_carries_the_parent_finality_and_the_previous_one() {
    for previous in [None, Some(1_099), Some(1_100)] {
        let params = serde_json::json!({
            "parent_finality_height": 1_150,
            "previous_parent_finality_height": previous
        });
        let finalities = ParentFinalities::of_request(&params).unwrap();
        assert_eq!(finalities.parent_finality_height, 1_150);
        assert_eq!(finalities.previous_parent_finality_height, previous);
    }
}

/// The epoch of a checkpoint is that of `P_h + 1`: `H_{e−1} ≤ P_h < H_e`. It is a rotation
/// checkpoint when this epoch is after that of `P_{h'}`. Its inputs are locked under the
/// configuration of the epoch of `P_{h'}`, and it spends every fund UTXO when its change goes to
/// another multisig.
#[tokio::test]
async fn checkpoint_plan_of_the_parent_finalities_at_the_cutoffs() {
    let f = SubnetFixture::new(1_400, 1_400, Some(H_0), false).await;
    // (P_{h'}, P_h, epoch, rotation, epoch of the inputs, epoch of the change, sweep)
    for (previous, p_h, epoch, rotation, inputs, change, sweep) in [
        (None, 999, 0, false, 0, 0, false),
        (Some(1_000), 1_099, 1, false, 1, 1, false),
        (Some(1_000), 1_100, 2, true, 1, 2, true),
        (Some(1_000), 1_199, 2, true, 1, 2, true),
        (Some(1_000), 1_200, 3, true, 1, 3, true),
        (Some(1_099), 1_150, 2, true, 1, 2, true),
        (Some(1_100), 1_150, 2, false, 2, 2, false),
        (Some(1_149), 1_150, 2, false, 2, 2, false),
    ] {
        let plan = f.plan(previous, p_h);
        let case = format!("P_h' = {previous:?}, P_h = {p_h}");
        assert_eq!(
            (plan.epoch, plan.rotation, plan.sweep),
            (epoch, rotation, sweep),
            "{case}"
        );
        assert_eq!(plan.signer.address, f.epoch_address(inputs), "{case}");
        assert_eq!(plan.change_address, f.epoch_address(change), "{case}");
    }
}

/// A checkpoint transaction of `source` at subnet height `height`, of the kind `rotation` and
/// `kill`, with batch-transfer data (a transfer to `source`) or without.
fn checkpoint_tx(
    source: &db::SubnetState,
    height: u64,
    batch_transfer: bool,
    rotation: bool,
    kill: bool,
) -> bitcoin::Transaction {
    let msg = IpcCheckpointSubnetMsg {
        subnet_id: source.id,
        checkpoint_hash: <bitcoin::hashes::sha256::Hash as bitcoin::hashes::Hash>::from_byte_array(
            [height as u8; 32],
        ),
        checkpoint_height: height,
        next_committee_configuration_number: 0,
        withdrawals: vec![],
        transfers: if batch_transfer {
            vec![crate::ipc_lib::IpcCrossSubnetTransfer {
                amount: Amount::from_sat(30_000),
                destination_subnet_id: source.id,
                subnet_multisig_address: Some(source.committee.multisig_address.clone()),
                subnet_user_address: create_rand_eth_addr(),
            }]
        } else {
            vec![]
        },
        token_registrations: vec![],
        token_supply_adjustments: vec![],
        token_transfers: vec![],
        slash_signatures: vec![],
        unstakes: vec![],
        change_address: Some(source.committee.multisig_address.clone()),
        change_output: None,
        is_kill_checkpoint: kill,
        is_rotation_checkpoint: rotation,
    };
    let mut utxo = crate::test_utils::create_rand_utxo_entry(Some(Amount::from_sat(200_000)));
    utxo.script_pub_key = source.committee.address_checked().script_pubkey();
    msg.to_checkpoint_psbt(
        &source.committee,
        &source.committee,
        crate::TEST_FEE_RATE,
        &[utxo],
    )
    .unwrap()
    .unsigned_tx
}

/// Records the checkpoint `tx` as the monitor does: its transaction is kept only with a
/// commitment output, for the batch-transfer transaction.
fn record_checkpoint(db: &db::HeedDb, tx: &bitcoin::Transaction) {
    if IpcCheckpointSubnetMsg::has_commitment_output(tx).unwrap() {
        let mut txn = db.write_txn().unwrap();
        db.save_transaction(&mut txn, tx).unwrap();
        txn.commit().unwrap();
    }
}

/// Records the batch-transfer transaction of the checkpoint `tx` as the monitor does: the
/// checkpoint transaction is no longer kept.
fn record_batch_transfer(db: &db::HeedDb, tx: &bitcoin::Transaction) {
    let mut txn = db.write_txn().unwrap();
    db.delete_transaction(&mut txn, &tx.compute_txid()).unwrap();
    txn.commit().unwrap();
}

/// A database with the subnet states of `subnets`.
fn monitor_db(subnets: &[&db::SubnetState]) -> db::HeedDb {
    let db = create_test_db();
    let mut txn = db.write_txn().unwrap();
    for subnet in subnets {
        db.save_subnet_state(&mut txn, subnet.id, subnet, 0)
            .unwrap();
    }
    txn.commit().unwrap();
    db
}

/// Only the saved checkpoint transactions of the subnet are listed, by subnet height.
#[test]
fn checkpoints_missing_batch_transfer_lists_the_saved_checkpoint_transactions_of_the_subnet() {
    let a = generate_subnet(3);
    let b = generate_subnet(3);
    let db = monitor_db(&[&a, &b]);
    for (subnet, height) in [(&a, 30), (&b, 20), (&a, 10)] {
        record_checkpoint(&db, &checkpoint_tx(subnet, height, true, false, false));
    }

    assert_eq!(
        checkpoints_missing_batch_transfer(&db, a.id).unwrap(),
        vec![10, 30]
    );
    assert_eq!(
        checkpoints_missing_batch_transfer(&db, b.id).unwrap(),
        vec![20]
    );
    assert!(
        checkpoints_missing_batch_transfer(&db, generate_subnet_id())
            .unwrap()
            .is_empty()
    );
}

/// A regular, rotation or kill checkpoint is listed with batch-transfer data, and not without.
#[test]
fn checkpoints_missing_batch_transfer_lists_a_checkpoint_of_any_kind_with_batch_transfer_data() {
    for batch_transfer in [true, false] {
        for (rotation, kill) in [(false, false), (true, false), (true, true)] {
            let subnet = generate_subnet(3);
            let db = monitor_db(&[&subnet]);
            record_checkpoint(
                &db,
                &checkpoint_tx(&subnet, 10, batch_transfer, rotation, kill),
            );

            let expected = if batch_transfer { vec![10] } else { vec![] };
            assert_eq!(
                checkpoints_missing_batch_transfer(&db, subnet.id).unwrap(),
                expected,
                "batch transfer {batch_transfer}, rotation {rotation}, kill {kill}"
            );
        }
    }
}

/// A checkpoint below the latest recorded checkpoint, which has no batch-transfer data, is listed.
#[test]
fn checkpoints_missing_batch_transfer_lists_a_checkpoint_below_the_latest_recorded_one() {
    let subnet = generate_subnet(3);
    let db = monitor_db(&[&subnet]);
    record_checkpoint(&db, &checkpoint_tx(&subnet, 10, true, false, false));
    record_checkpoint(&db, &checkpoint_tx(&subnet, 30, false, false, false));

    assert_eq!(
        checkpoints_missing_batch_transfer(&db, subnet.id).unwrap(),
        vec![10]
    );
}

/// A checkpoint is no longer listed once the monitor records its batch-transfer transaction.
#[test]
fn checkpoints_missing_batch_transfer_drops_a_checkpoint_once_its_batch_transfer_is_recorded() {
    let subnet = generate_subnet(3);
    let db = monitor_db(&[&subnet]);
    let first = checkpoint_tx(&subnet, 10, true, false, false);
    record_checkpoint(&db, &first);
    record_checkpoint(&db, &checkpoint_tx(&subnet, 30, true, false, false));
    assert_eq!(
        checkpoints_missing_batch_transfer(&db, subnet.id).unwrap(),
        vec![10, 30]
    );

    record_batch_transfer(&db, &first);

    assert_eq!(
        checkpoints_missing_batch_transfer(&db, subnet.id).unwrap(),
        vec![30]
    );
}

#[tokio::test]
async fn getsubnetbalance_answers_with_the_fund_utxos_at_a_processed_bitcoin_height() {
    let f = EpochZeroFixture::new([1000; 4]).await;
    let id = f.id;
    let multisig = f.signer().address.script_pubkey();
    let deposit = crate::test_utils::deposit_tx(id, 50_000, &multisig);
    crate::test_utils::process_tx(&f.db, &deposit, 110);
    // A payment to the multisig without a message and a deposit paying another script
    let payment = bitcoin::TxOut {
        value: Amount::from_sat(40_000),
        script_pubkey: multisig,
    };
    let random = OutPoint::new(crate::test_utils::create_rand_txid(), 0);
    let payment = crate::test_utils::transaction(&[random], vec![payment]);
    crate::test_utils::process_tx(&f.db, &payment, 110);
    let other = crate::test_utils::create_rand_addr().script_pubkey();
    crate::test_utils::process_tx(
        &f.db,
        &crate::test_utils::deposit_tx(id, 30_000, &other),
        110,
    );
    crate::test_utils::set_last_processed(&f.db, 120);
    let wallet = WalletRpc::default();
    let (_dir, data) = provider(f, &wallet);
    let balance = |height| {
        get_subnet_balance_blocking(
            &data,
            GetSubnetBalanceParams {
                subnet_id: id,
                height,
            },
        )
    };

    let latest = balance(None).ok().unwrap();
    assert_eq!(
        (latest.height, latest.balance_sats, latest.utxo_count),
        (120, 50_000, 1)
    );
    let before = balance(Some(109)).ok().unwrap();
    assert_eq!((before.balance_sats, before.utxo_count), (0, 0));
    assert_monitor_behind(balance(Some(121)));
}

/// The answer of `fundsubnet` for a deposit of `amount` sat with the fields `extra`, the wallet
/// funding it with fee `fund_fee` BTC.
async fn deposit_answer(
    amount: u64,
    fund_fee: f64,
    extra: serde_json::Value,
) -> (WalletRpc, serde_json::Value) {
    let f = EpochZeroFixture::new([1000; 4]).await;
    let id = f.id;
    let wallet = WalletRpc::default();
    {
        let mut state = wallet.0.lock().unwrap();
        state.tip = 200 + crate::confirmations();
        state.fund_fee = Some(fund_fee);
    }
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, 200);
    let mut params = json!({
        "subnet_id": id,
        "amount": amount,
        "address": alloy_primitives::Address::from([7; 20]),
    });
    let params_object = params.as_object_mut().unwrap();
    params_object.extend(extra.as_object().unwrap().clone());
    let answer = rpc(&make_rpc_server(data), "fundsubnet", params).await;
    (wallet, answer)
}

#[tokio::test]
async fn the_wallet_funds_a_deposit_at_the_given_fee_rate() {
    let (wallet, answer) = deposit_answer(555_000, 0.00001, json!({ "fee_rate": 7 })).await;
    assert!(answer["result"]["fund_txid"].is_string(), "{answer}");
    let state = wallet.0.lock().unwrap();
    let fee_rate = state.fund_options[0]["feeRate"].as_f64().unwrap();
    assert_eq!((fee_rate * 100_000_000.0).round(), 7_000.0);
    assert!(state.fund_options[0].get("estimate_mode").is_none());
}

#[tokio::test]
async fn a_deposit_with_a_high_fee_is_refused_without_the_confirmation_and_sent_with_it() {
    // A given fee rate, the wallet's fee in BTC, the deposit in sat, the condition met
    for (fee_rate, fund_fee, amount, condition) in [
        (101, 0.00001, 555_000, "fee rate above 100 sat/vB"),
        (10, 0.11, 1_000_000_000, "fee above 0.1 BTC"),
        (10, 0.0003, 555_000, "fee above 5% of the value moved"),
    ] {
        let (wallet, answer) =
            deposit_answer(amount, fund_fee, json!({ "fee_rate": fee_rate })).await;
        assert_eq!(answer["error"]["code"], -32006, "{condition}: {answer}");
        let fee = (fund_fee * 100_000_000.0).round() as u64;
        assert_eq!(
            answer["error"]["data"],
            json!({ "fee": fee, "fee_rate": fee_rate, "conditions": [condition] })
        );
        assert_eq!(submitted(&wallet), 0, "{condition}");

        let (wallet, answer) = deposit_answer(
            amount,
            fund_fee,
            json!({ "fee_rate": fee_rate, "confirm": true }),
        )
        .await;
        assert!(
            answer["result"]["fund_txid"].is_string(),
            "{condition}: {answer}"
        );
        assert_eq!(submitted(&wallet), 1, "{condition}");
    }
    // Below every limit nothing is asked
    let (wallet, answer) = deposit_answer(555_000, 0.0002, json!({ "fee_rate": 100 })).await;
    assert!(answer["result"]["fund_txid"].is_string(), "{answer}");
    assert_eq!(submitted(&wallet), 1);
}

#[tokio::test]
async fn an_exit_pays_the_given_fee_rate_and_a_high_fee_needs_the_confirmation() {
    let tip = 2_000 + crate::confirmations();
    for (fee_rate, confirm, sent, condition) in [
        (5, false, true, ""),
        (100, false, false, "fee above 5% of the value moved"),
        (100, true, true, ""),
        (101, false, false, "fee rate above 100 sat/vB"),
        (101, true, true, ""),
    ] {
        let f = SubnetFixture::new(tip, 2_000, Some(H_0), true).await;
        f.add_collateral(1, 100_000, (tip - 1) as u32);
        let params = json!({ "subnet_id": f.id, "fee_rate": fee_rate, "confirm": confirm });
        let answer = rpc(&make_rpc_server(f.data.clone()), "unstakeue", params).await;
        let txs = f.submitted();
        assert_eq!(
            txs.len(),
            usize::from(sent),
            "{fee_rate} {confirm}: {answer}"
        );
        if sent {
            let fee = 100_000 - txs[0].output[0].value.to_sat();
            assert_eq!(fee, (fee_rate * txs[0].weight().to_wu()).div_ceil(4));
        } else {
            assert_eq!(answer["error"]["code"], -32006, "{answer}");
            assert_eq!(answer["error"]["data"]["conditions"][0], condition);
        }
        // The inputs pay the fee, no wallet funds it
        let calls = &f.wallet.0.lock().unwrap().calls;
        assert!(!calls.iter().any(|m| m == "fundrawtransaction"));
    }
}

#[tokio::test]
async fn an_exit_fee_above_5_percent_of_the_value_of_its_inputs_needs_the_confirmation() {
    let tip = 2_000 + crate::confirmations();
    let exit = |value: u64, confirm: bool| async move {
        let f = SubnetFixture::new(tip, 2_000, Some(H_0), true).await;
        f.add_collateral(1, value, (tip - 1) as u32);
        let params = json!({ "subnet_id": f.id, "fee_rate": 10, "confirm": confirm });
        let answer = rpc(&make_rpc_server(f.data.clone()), "unstakeue", params).await;
        (answer, f.submitted())
    };
    let (_, txs) = exit(100_000, true).await;
    let fee = (10 * txs[0].weight().to_wu()).div_ceil(4);
    for (value, sent) in [
        (20 * fee - 1, false),
        (20 * fee, true),
        (20 * fee + 1, true),
    ] {
        let (answer, txs) = exit(value, false).await;
        assert_eq!(txs.len(), usize::from(sent), "{value}: {answer}");
        if sent {
            assert_eq!(value - txs[0].output[0].value.to_sat(), fee);
        } else {
            assert_eq!(answer["error"]["code"], -32006, "{answer}");
        }
    }
}

/// The answer of `gencheckpointpsbt` for the epoch zero fixture, with node fee estimate
/// `estimate` sat/vB and request field `fee_rate` (none: left out).
async fn checkpoint_answer(
    estimate: Option<f64>,
    fee_rate: Option<u64>,
) -> Result<GenCheckpointPsbtResponse, JsonRpcError> {
    let f = EpochZeroFixture::new([9000; 4]).await;
    let mut request = f.message(&[]);
    request.change_address = None;
    let wallet = WalletRpc::default();
    record_funds(&f.db, f.id, &fund_utxos(&f.signer().address, 3));
    {
        let mut state = wallet.0.lock().unwrap();
        state.estimate = estimate.map(|rate| rate / 100_000.0);
        state.no_estimate = estimate.is_none();
    }
    let (_dir, data) = provider(f, &wallet);
    set_processed(&data, FIXTURE_HEIGHT);
    let mut params = checkpoint_request(&request, None, FIXTURE_HEIGHT);
    match fee_rate {
        Some(rate) => params["fee_rate"] = rate.into(),
        None => drop(params.as_object_mut().unwrap().remove("fee_rate")),
    }
    gen_checkpoint_psbt(Data::new(data), Params(params)).await
}

#[tokio::test]
async fn every_provider_builds_the_checkpoint_at_the_rate_of_the_request() {
    let tx = |estimate, rate| async move {
        succeeded(checkpoint_answer(estimate, Some(rate)).await)
            .unsigned_psbt
            .unsigned_tx
    };
    let at_7 = tx(Some(10.0), 7).await;
    assert_eq!(tx(Some(50.0), 7).await, at_7);
    assert_eq!(tx(None, 7).await, at_7);
    assert_ne!(tx(Some(10.0), 8).await, at_7);
}

#[tokio::test]
async fn a_checkpoint_request_without_fee_rate_is_refused() {
    for fee_rate in [None, Some(0)] {
        let error = checkpoint_answer(Some(10.0), fee_rate).await.err().unwrap();
        let error = serde_json::to_string(&error).unwrap();
        assert!(
            error.contains("-32602") && error.contains("fee_rate"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_checkpoint_is_built_at_its_fee_rate_whatever_the_node_estimate() {
    for fee_rate in [1, 51, 1000] {
        assert!(checkpoint_answer(Some(10.0), Some(fee_rate)).await.is_ok());
    }
    assert!(checkpoint_answer(None, Some(60)).await.is_ok());
}

#[tokio::test]
async fn a_checkpoint_fee_that_overflows_is_an_error() {
    let error = checkpoint_answer(None, Some(u64::MAX / 250)).await.err();
    assert!(error.is_some());
}

#[tokio::test]
async fn the_fee_estimate_is_the_node_estimate_rounded_up() {
    let wallet = WalletRpc::default();
    wallet.0.lock().unwrap().estimate = Some(0.000045);
    let f = EpochZeroFixture::new([1000; 4]).await;
    let (_dir, data) = provider(f, &wallet);
    let answer = rpc(
        &make_rpc_server(data),
        "getfeeestimate",
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(answer["result"], 5, "{answer}");
}

// Checkpoints that the subnet created and that the monitor has not recorded at `P_h`

/// The parent finality of the requests below.
const P_H: u64 = 110;

/// The fund UTXO record `outpoint` of `value` sat under the configuration `committee_number`.
fn fund_record(
    db: &db::HeedDb,
    id: SubnetId,
    outpoint: OutPoint,
    value: u64,
    committee_number: u64,
    accepted_height: u64,
) {
    let record = db::FundUtxo {
        subnet_id: id,
        outpoint,
        value: Amount::from_sat(value),
        committee_number,
        accepted_height,
        accepted_txid: outpoint.txid,
        spent: None,
    };
    let mut txn = db.write_txn().unwrap();
    db.put_fund_utxo(&mut txn, &record).unwrap();
    txn.commit().unwrap();
}

/// `gencheckpointpsbt` of the provider `data`.
fn generate(
    data: &ServerData,
    params: serde_json::Value,
) -> Result<GenCheckpointPsbtResponse, JsonRpcError> {
    gen_checkpoint_psbt_blocking(data, params)
}

/// The provider of the validator `secret(n)` over the database of `data`.
fn provider_of_validator(
    data: &ServerData,
    id: SubnetId,
    n: u8,
) -> (tempfile::TempDir, ServerData) {
    let dir = tempfile::tempdir().unwrap();
    let other = ServerData {
        db: data.db.clone(),
        btc_rpc: data.btc_rpc.clone(),
        validator_keys: Arc::new(ValidatorKeys::load(dir.path()).unwrap()),
        eots_keys: Arc::new(EotsKeys::load(dir.path().to_path_buf()).unwrap()),
    };
    hold_validator_key(&other, id, n);
    (dir, other)
}

/// The same provider after a restart: its keys are loaded again from `dir`.
fn restarted(data: &ServerData, dir: &std::path::Path) -> ServerData {
    ServerData {
        db: data.db.clone(),
        btc_rpc: data.btc_rpc.clone(),
        validator_keys: Arc::new(ValidatorKeys::load(dir).unwrap()),
        eots_keys: Arc::new(EotsKeys::load(dir.to_path_buf()).unwrap()),
    }
}

/// The posted Bitcoin signatures of the keys `secret(n)`, `n` in `signers`, of every input of
/// `psbt`: one list per signer.
fn posted_signatures(psbt: &bitcoin::Psbt, signers: &[u8]) -> Vec<Vec<String>> {
    let secp = Secp256k1::new();
    signers
        .iter()
        .map(|n| {
            let keypair = bitcoin::key::Keypair::from_secret_key(&secp, &secret(*n));
            let (_, signatures) = multisig::sign_spend_psbt(&secp, psbt.clone(), keypair).unwrap();
            signatures.iter().map(|s| s.to_string()).collect()
        })
        .collect()
}

/// An entry of `earlier_checkpoints`: the checkpoint `psbt` of subnet height `height` with the
/// Bitcoin signatures of the keys `signers`.
fn earlier_checkpoint(height: u64, psbt: &bitcoin::Psbt, signers: &[u8]) -> serde_json::Value {
    serde_json::json!({
        "checkpoint_height": height,
        "unsigned_psbt_base64": base64::engine::general_purpose::STANDARD.encode(psbt.serialize()),
        "signatures": posted_signatures(psbt, signers),
    })
}

/// The Bitcoin signatures of three keys of `C_wlist` reach its threshold, those of two do not.
const AT_THRESHOLD: [u8; 3] = [1, 2, 3];
const BELOW_THRESHOLD: [u8; 2] = [1, 2];

/// The change output of the checkpoint transaction `tx`.
fn change_outpoint(tx: &bitcoin::Transaction) -> OutPoint {
    OutPoint::new(tx.compute_txid(), tx.output.len() as u32 - 1)
}

fn checkpoint_hash_of(height: u64) -> bitcoin::hashes::sha256::Hash {
    bitcoin::hashes::sha256::Hash::hash(&height.to_le_bytes())
}

/// The subnet of the epoch zero fixture whose fund UTXOs under `C_wlist` are recorded at
/// Bitcoin height 90, with the monitor at `P_H`.
struct Chain {
    dir: tempfile::TempDir,
    wallet: WalletRpc,
    data: Arc<ServerData>,
    id: SubnetId,
    address: Address,
    msg: IpcCheckpointSubnetMsg,
}

fn fund_outpoint(n: u8) -> OutPoint {
    OutPoint::new(Txid::from_byte_array([0xf0 + n; 32]), 1)
}

impl Chain {
    async fn new(funds: &[u64], min_deposit: u64) -> Self {
        let f = EpochZeroFixture::new([9000; 4]).await;
        let mut genesis = f.db.get_subnet_genesis_info(f.id).unwrap().unwrap();
        genesis.create_subnet_msg.min_deposit = Amount::from_sat(min_deposit);
        let mut txn = f.db.write_txn().unwrap();
        f.db.save_subnet_genesis_info(&mut txn, f.id, &genesis)
            .unwrap();
        txn.commit().unwrap();
        let t = Self::over(f, P_H);
        for (n, value) in funds.iter().enumerate() {
            fund_record(&t.data.db, t.id, fund_outpoint(n as u8), *value, 0, 90);
        }
        t
    }

    /// The provider over the fixture `f`, the monitor at `processed`.
    fn over(f: EpochZeroFixture, processed: u64) -> Self {
        let id = f.id;
        let address = f.signer().address;
        let msg = request_of(&f);
        let wallet = WalletRpc::default();
        let (dir, data) = provider(f, &wallet);
        set_processed(&data, processed);
        Self {
            dir,
            wallet,
            data,
            id,
            address,
            msg,
        }
    }

    /// The `k`-th checkpoint height.
    fn height(&self, k: u64) -> u64 {
        let genesis = self
            .data
            .db
            .get_subnet_genesis_info(self.id)
            .unwrap()
            .unwrap();
        k * genesis.create_subnet_msg.bottomup_check_period
    }

    fn message(&self, height: u64) -> IpcCheckpointSubnetMsg {
        let mut msg = self.msg.clone();
        msg.checkpoint_height = height;
        msg.checkpoint_hash = checkpoint_hash_of(height);
        msg
    }

    fn request_of(
        &self,
        msg: &IpcCheckpointSubnetMsg,
        p_h: u64,
        earlier: &[serde_json::Value],
    ) -> serde_json::Value {
        let mut params = checkpoint_request(msg, None, p_h);
        params["earlier_checkpoints"] = earlier.to_vec().into();
        params
    }

    fn request(&self, height: u64, p_h: u64, earlier: &[serde_json::Value]) -> serde_json::Value {
        self.request_of(&self.message(height), p_h, earlier)
    }

    fn generate(
        &self,
        params: serde_json::Value,
    ) -> Result<GenCheckpointPsbtResponse, JsonRpcError> {
        generate(&self.data, params)
    }

    /// The checkpoint of `height` as the provider builds it.
    fn built(&self, height: u64, p_h: u64, earlier: &[serde_json::Value]) -> bitcoin::Psbt {
        succeeded(self.generate(self.request(height, p_h, earlier))).unsigned_psbt
    }

    /// Records the checkpoint `psbt` as the monitor does in the Bitcoin block at `bitcoin_height`.
    fn record(&self, psbt: &bitcoin::Psbt, bitcoin_height: u64) {
        let processed = last_processed_height(&self.data.db).unwrap();
        crate::test_utils::process_tx(&self.data.db, &psbt.unsigned_tx, bitcoin_height);
        set_processed(&self.data, processed.max(bitcoin_height));
    }

    /// The refusal of `params`, with no Bitcoin RPC made before it.
    fn refusal(&self, params: serde_json::Value) -> String {
        let error = self.generate(params).err().expect("refused");
        refusal(error)
    }

    fn assert_refused_before_any_bitcoin_rpc(&self, params: serde_json::Value, case: &str) {
        let error = self.refusal(params);
        assert!(error.contains("-32602"), "{case}: {error}");
        assert!(
            self.wallet.0.lock().unwrap().calls.is_empty(),
            "{case}: no Bitcoin RPC"
        );
    }

    fn assert_signatures_missing(&self, params: serde_json::Value, case: &str) {
        let error = self.refusal(params);
        assert!(error.contains("-32005"), "{case}: {error}");
    }

    fn last_checkpoint_number(&self) -> Option<u64> {
        self.data
            .db
            .get_subnet_state(self.id)
            .unwrap()
            .unwrap()
            .last_checkpoint_number
    }
}

/// A request that leaves out an earlier checkpoint, the first, one in the middle, the last or
/// every one, is refused, and so is an entry at a subnet height that is no checkpoint height.
#[tokio::test]
async fn a_request_that_leaves_out_an_earlier_checkpoint_is_refused() {
    let t = Chain::new(&[10_000_000], 330).await;
    let mut earlier = vec![];
    for k in 1..=3 {
        let psbt = t.built(t.height(k), P_H, &earlier);
        earlier.push(earlier_checkpoint(t.height(k), &psbt, &AT_THRESHOLD));
    }
    let fourth = t.height(4);
    for (left_out, case) in [(1, "the first"), (2, "one in the middle"), (3, "the last")] {
        let mut sent = earlier.clone();
        sent.remove(left_out - 1);
        let error = t.refusal(t.request(fourth, P_H, &sent));
        let missing = format!(
            "earlier checkpoint of subnet height {}: missing",
            t.height(left_out as u64)
        );
        assert!(
            error.contains("-32005") && error.contains(&missing),
            "{case}: {error}"
        );
    }
    t.assert_signatures_missing(t.request(fourth, P_H, &[]), "every one");
    let mut shifted = earlier.clone();
    shifted[2]["checkpoint_height"] = (t.height(3) + 1).into();
    t.assert_refused_before_any_bitcoin_rpc(
        t.request(fourth, P_H, &shifted),
        "no checkpoint height",
    );
    succeeded(t.generate(t.request(fourth, P_H, &earlier)));
}

/// A final scriptSig in the posted transaction does not change the earlier checkpoint: the next
/// checkpoint spends the change of the unsigned transaction.
#[tokio::test]
async fn a_final_script_sig_in_the_posted_transaction_does_not_change_the_earlier_checkpoint() {
    let t = Chain::new(&[10_000_000], 330).await;
    let (first, second) = (t.height(1), t.height(2));
    let one = t.built(first, P_H, &[]);
    let mut posted = one.clone();
    posted.inputs[0].final_script_sig = Some(bitcoin::ScriptBuf::from_bytes(vec![0x51]));
    let entry = earlier_checkpoint(first, &posted, &AT_THRESHOLD);
    let two = t.built(second, P_H, &[entry]);
    assert_eq!(
        two.unsigned_tx.input[0].previous_output,
        change_outpoint(&one.unsigned_tx)
    );
}

/// Every checkpoint of 30 that the monitor has not recorded carries the ones before it: each one
/// spends the change of the one before, and every provider builds the same transaction.
#[tokio::test]
async fn thirty_checkpoints_are_built_one_after_the_other_before_the_monitor_records_one() {
    let t = Chain::new(&[10_000_000], 330).await;
    let others: Vec<_> = (2..=4)
        .map(|n| provider_of_validator(&t.data, t.id, n))
        .collect();
    let mut earlier = vec![];
    let mut previous: Option<bitcoin::Transaction> = None;
    for k in 1..=30 {
        let height = t.height(k);
        let psbt = t.built(height, P_H, &earlier);
        let tx = psbt.unsigned_tx.clone();
        let expected = previous.as_ref().map_or(fund_outpoint(0), change_outpoint);
        assert_eq!(tx.input[0].previous_output, expected, "checkpoint {k}");
        for (_, other) in &others {
            let built = succeeded(generate(other, t.request(height, P_H, &earlier)));
            assert_eq!(
                built.unsigned_psbt.unsigned_tx.compute_txid(),
                tx.compute_txid(),
                "checkpoint {k}: another validator"
            );
        }
        let restarted = restarted(&t.data, t.dir.path());
        let built = succeeded(generate(&restarted, t.request(height, P_H, &earlier)));
        assert_eq!(
            built.unsigned_psbt.unsigned_tx.compute_txid(),
            tx.compute_txid(),
            "checkpoint {k}: after a restart"
        );
        assert_eq!(
            t.built(height, P_H, &earlier),
            psbt,
            "checkpoint {k}: built twice"
        );
        earlier.push(earlier_checkpoint(height, &psbt, &AT_THRESHOLD));
        previous = Some(tx);
    }
    assert_eq!(t.last_checkpoint_number(), None, "nothing is stored");
    for entry in &earlier {
        let psbt = base64::engine::general_purpose::STANDARD
            .decode(entry["unsigned_psbt_base64"].as_str().unwrap())
            .unwrap();
        let txid = bitcoin::Psbt::deserialize(&psbt)
            .unwrap()
            .unsigned_tx
            .compute_txid();
        assert!(
            t.data.db.get_transaction(&txid).unwrap().is_none(),
            "{txid}"
        );
    }
    let txn = t.data.db.read_txn().unwrap();
    let state = t.data.db.state_at(&txn, Some(P_H)).unwrap();
    let funds = fund_utxos::at(&state, t.id).unwrap();
    assert_eq!(
        funds
            .iter()
            .map(|f| (f.outpoint, f.spent))
            .collect::<Vec<_>>(),
        vec![(fund_outpoint(0), None)],
        "the fund UTXOs at P_h"
    );
}

/// The checkpoint after two earlier ones spends none of their inputs again.
#[tokio::test]
async fn a_checkpoint_spends_no_input_of_an_earlier_checkpoint_again() {
    let t = Chain::new(&[1_000_000, 10_000_000], 330).await;
    let one = t.built(t.height(1), P_H, &[]);
    let mut earlier = vec![earlier_checkpoint(t.height(1), &one, &AT_THRESHOLD)];
    let two = t.built(t.height(2), P_H, &earlier);
    earlier.push(earlier_checkpoint(t.height(2), &two, &AT_THRESHOLD));
    let three = t.built(t.height(3), P_H, &earlier).unsigned_tx;
    for spent in one.unsigned_tx.input.iter().chain(&two.unsigned_tx.input) {
        assert!(
            three
                .input
                .iter()
                .all(|i| i.previous_output != spent.previous_output),
            "{} spent again",
            spent.previous_output
        );
    }
}

/// A fund UTXO that the monitor accepts above `P_h` changes neither the checkpoint nor its
/// batch-transfer transaction, from the checkpoint route and the dev route.
#[tokio::test]
async fn a_checkpoint_request_gives_the_same_transactions_after_later_bitcoin_blocks() {
    let mut t = Chain::new(&[10_000_000], 330).await;
    t.msg
        .token_registrations
        .push(crate::ipc_lib::IpcErcTokenRegistration {
            home_token_address: alloy_primitives::Address::from([1; 20]),
            name: "Bitcoin".into(),
            symbol: "BTC".into(),
            decimals: 8,
            initial_supply: alloy_primitives::U256::ZERO,
        });
    let one = t.built(t.height(1), P_H, &[]);
    let entry = earlier_checkpoint(t.height(1), &one, &AT_THRESHOLD);
    let request = t.request(t.height(2), P_H, &[entry]);
    let expected = succeeded(t.generate(request.clone()));
    assert!(expected.batch_transfer_tx_hex.is_some());
    fund_record(&t.data.db, t.id, fund_outpoint(1), 9_000_000, 0, P_H + 5);
    set_processed(&t.data, P_H + 10);
    let actual = succeeded(t.generate(request.clone()));
    assert_eq!(actual.unsigned_psbt_base64, expected.unsigned_psbt_base64);
    assert_eq!(actual.batch_transfer_tx_hex, expected.batch_transfer_tx_hex);
    #[cfg(feature = "dev")]
    {
        let dev =
            succeeded(dev_gen_checkpoint_psbt(Data::new(t.data.clone()), Params(request)).await);
        assert_eq!(dev.unsigned_psbt_base64, expected.unsigned_psbt_base64);
        assert_eq!(dev.batch_transfer_tx_hex, expected.batch_transfer_tx_hex);
    }
}

/// The monitor records checkpoint 1 above `P_h`: the request at `P_h` with it as an earlier
/// checkpoint gives the same transaction, and a request at a parent finality that has it recorded
/// spends its change too.
#[tokio::test]
async fn a_checkpoint_that_the_monitor_recorded_above_the_parent_finality_changes_nothing() {
    let t = Chain::new(&[10_000_000], 330).await;
    let (first, second) = (t.height(1), t.height(2));
    let one = t.built(first, P_H, &[]);
    let entry = earlier_checkpoint(first, &one, &AT_THRESHOLD);
    let before = t.built(second, P_H, &[entry.clone()]);
    assert_eq!(
        before.unsigned_tx.input[0].previous_output,
        change_outpoint(&one.unsigned_tx)
    );

    t.record(&one, 115);
    let after = t.built(second, P_H, &[entry]);
    assert_eq!(
        after.unsigned_tx.compute_txid(),
        before.unsigned_tx.compute_txid()
    );

    crate::test_utils::set_last_processed(&t.data.db, 120);
    let later = t.built(second, 120, &[]);
    assert_eq!(
        later.unsigned_tx.input[0].previous_output,
        change_outpoint(&one.unsigned_tx)
    );
}

#[tokio::test]
async fn a_request_without_earlier_checkpoints_is_refused_before_any_bitcoin_rpc() {
    let t = Chain::new(&[10_000_000], 330).await;
    let mut params = t.request(t.height(1), P_H, &[]);
    params
        .as_object_mut()
        .unwrap()
        .remove("earlier_checkpoints");
    t.assert_refused_before_any_bitcoin_rpc(params, "field missing");
}

#[tokio::test]
async fn earlier_checkpoints_out_of_height_order_are_refused_before_any_bitcoin_rpc() {
    let t = Chain::new(&[10_000_000], 330).await;
    let (first, second) = (t.height(1), t.height(2));
    let one = t.built(first, P_H, &[]);
    let entry_one = earlier_checkpoint(first, &one, &AT_THRESHOLD);
    let two = t.built(second, P_H, &[entry_one.clone()]);
    let entry_two = earlier_checkpoint(second, &two, &AT_THRESHOLD);
    let params = t.request(t.height(3), P_H, &[entry_two.clone(), entry_one.clone()]);
    t.assert_refused_before_any_bitcoin_rpc(params, "descending");
    let params = t.request(t.height(3), P_H, &[entry_one.clone(), entry_one]);
    t.assert_refused_before_any_bitcoin_rpc(params, "equal heights");
}

#[tokio::test]
async fn an_earlier_checkpoint_at_a_height_not_below_the_checkpoint_is_refused_before_any_bitcoin_rpc(
) {
    let t = Chain::new(&[10_000_000], 330).await;
    let (first, second) = (t.height(1), t.height(2));
    let one = t.built(first, P_H, &[]);
    let entry_one = earlier_checkpoint(first, &one, &AT_THRESHOLD);
    let two = t.built(second, P_H, &[entry_one.clone()]);
    let entry_two = earlier_checkpoint(second, &two, &AT_THRESHOLD);
    let at = t.request(second, P_H, &[entry_one.clone(), entry_two.clone()]);
    t.assert_refused_before_any_bitcoin_rpc(at, "at the checkpoint height");
    let above = t.request(first, P_H, &[entry_one, entry_two]);
    t.assert_refused_before_any_bitcoin_rpc(above, "above the checkpoint height");
}

#[tokio::test]
async fn an_earlier_checkpoint_not_above_the_last_recorded_one_is_refused_before_any_bitcoin_rpc() {
    let t = Chain::new(&[10_000_000], 330).await;
    let (first, second, third) = (t.height(1), t.height(2), t.height(3));
    let one = t.built(first, P_H, &[]);
    let entry_one = earlier_checkpoint(first, &one, &AT_THRESHOLD);
    let two = t.built(second, P_H, &[entry_one.clone()]);
    let entry_two = earlier_checkpoint(second, &two, &AT_THRESHOLD);
    // The monitor recorded checkpoint 1 at 104 and checkpoint 2 at 108
    t.record(&one, 104);
    let at = t.request(third, P_H, &[entry_one.clone()]);
    t.assert_refused_before_any_bitcoin_rpc(at, "at the last recorded height");
    t.record(&two, 108);
    let below = t.request(third, P_H, &[entry_one]);
    t.assert_refused_before_any_bitcoin_rpc(below, "below the last recorded height");
    let at = t.request(third, P_H, &[entry_two]);
    t.assert_refused_before_any_bitcoin_rpc(at, "at the height of checkpoint 2");
}

/// An earlier checkpoint whose Bitcoin signatures are below the threshold, also the first of two,
/// or that has no transaction, is refused with the wait for signatures. At the threshold it is
/// built upon.
#[tokio::test]
async fn an_earlier_checkpoint_below_the_threshold_is_refused_until_its_signatures_reach_it() {
    let t = Chain::new(&[10_000_000], 330).await;
    let (first, second) = (t.height(1), t.height(2));
    let one = t.built(first, P_H, &[]);
    let below = earlier_checkpoint(first, &one, &BELOW_THRESHOLD);
    t.assert_signatures_missing(
        t.request(second, P_H, &[below.clone()]),
        "two signatures of three",
    );
    let empty = serde_json::json!({
        "checkpoint_height": first,
        "unsigned_psbt_base64": "",
        "signatures": posted_signatures(&one, &AT_THRESHOLD),
    });
    t.assert_signatures_missing(t.request(second, P_H, &[empty]), "empty PSBT");
    let at = earlier_checkpoint(first, &one, &AT_THRESHOLD);
    let two = t.built(second, P_H, &[at]);
    assert_eq!(
        two.unsigned_tx.input[0].previous_output,
        change_outpoint(&one.unsigned_tx)
    );
    let entry_two = earlier_checkpoint(second, &two, &AT_THRESHOLD);
    t.assert_signatures_missing(
        t.request(t.height(3), P_H, &[below, entry_two]),
        "the first of two",
    );
}

/// Two transactions of subnet height 1: only the one at the threshold counts.
#[tokio::test]
async fn of_two_transactions_posted_for_one_height_only_the_one_at_the_threshold_counts() {
    let t = Chain::new(&[10_000_000], 330).await;
    let (first, second) = (t.height(1), t.height(2));
    let mut other = t.message(first);
    other.checkpoint_hash = bitcoin::hashes::sha256::Hash::from_byte_array([0x77; 32]);
    let a = t.built(first, P_H, &[]);
    let b = succeeded(t.generate(t.request_of(&other, P_H, &[]))).unsigned_psbt;
    assert_ne!(a.unsigned_tx.compute_txid(), b.unsigned_tx.compute_txid());
    let below = earlier_checkpoint(first, &a, &BELOW_THRESHOLD);
    t.assert_signatures_missing(
        t.request(second, P_H, &[below]),
        "the one below the threshold",
    );
    let at = earlier_checkpoint(first, &b, &AT_THRESHOLD);
    let two = t.built(second, P_H, &[at]);
    assert_eq!(
        two.unsigned_tx.input[0].previous_output,
        change_outpoint(&b.unsigned_tx)
    );
}

/// An earlier checkpoint counts once the Bitcoin signatures of every input reach the threshold of
/// the configuration that locks that input.
#[test]
fn an_earlier_checkpoint_counts_once_every_input_reaches_the_threshold_of_its_configuration() {
    let psbt = checkpoint_of_configurations(&[0, 1]);
    let funds: BTreeMap<_, _> = psbt
        .unsigned_tx
        .input
        .iter()
        .zip(&psbt.inputs)
        .map(|(input, spent)| (input.previous_output, spent.witness_utxo.clone().unwrap()))
        .collect();
    let mut signer = Signer::new(&psbt);
    let cases: &[(&[&[u8]], bool)] = &[
        (&[&[1, 2], &[]], false),
        (&[&[], &[11, 12, 14]], false),
        (&[&[1, 2], &[11, 12, 14]], true),
    ];
    for (signers, counts) in cases {
        let earlier = EarlierCheckpoint {
            checkpoint_height: 10,
            unsigned_psbt_base64: base64::engine::general_purpose::STANDARD
                .encode(psbt.serialize()),
            signatures: signer.posted(signers),
        };
        assert_eq!(
            earlier.signed_tx(&Secp256k1::new(), &funds).is_ok(),
            *counts,
            "signers {signers:?}"
        );
    }
}

/// The checkpoint transaction of `height` spending `outpoint` of `value` sat under `C_wlist`.
fn checkpoint_spending_output(
    t: &Chain,
    height: u64,
    outpoint: OutPoint,
    value: u64,
) -> bitcoin::Psbt {
    let genesis = t.data.db.get_subnet_genesis_info(t.id).unwrap().unwrap();
    let signer = crate::ipc_lib::CheckpointSigner::of_configuration(
        &t.id,
        &genesis.whitelist_configuration(),
    )
    .unwrap();
    let unspent = ListUnspentResultEntry {
        txid: outpoint.txid,
        vout: outpoint.vout,
        address: None,
        label: None,
        redeem_script: None,
        witness_script: None,
        script_pub_key: t.address.script_pubkey(),
        amount: Amount::from_sat(value),
        confirmations: 10,
        spendable: true,
        solvable: true,
        descriptor: None,
        safe: true,
    };
    t.message(height)
        .build_checkpoint_psbt(
            &signer,
            &t.address,
            false,
            crate::TEST_FEE_RATE,
            &[unspent],
            genesis.create_subnet_msg.min_deposit,
        )
        .unwrap()
}

/// An earlier checkpoint whose input is not a fund UTXO at `P_h`, whose `witness_utxo` differs
/// from it, or that has no input, is refused with the wait for signatures, also at the threshold.
#[tokio::test]
async fn an_earlier_checkpoint_with_an_input_that_is_no_fund_utxo_at_the_parent_finality_is_refused(
) {
    let t = Chain::new(&[10_000_000], 330).await;
    let (first, second) = (t.height(1), t.height(2));
    // An output that no record names
    let unknown = checkpoint_spending_output(&t, first, fund_outpoint(7), 10_000_000);
    let entry = earlier_checkpoint(first, &unknown, &AT_THRESHOLD);
    t.assert_signatures_missing(t.request(second, P_H, &[entry]), "not recorded");
    // An output that the monitor accepted above `P_h`
    let late = fund_outpoint(8);
    fund_record(&t.data.db, t.id, late, 10_000_000, 0, 115);
    crate::test_utils::set_last_processed(&t.data.db, 120);
    let above = checkpoint_spending_output(&t, first, late, 10_000_000);
    let entry = earlier_checkpoint(first, &above, &AT_THRESHOLD);
    t.assert_signatures_missing(t.request(second, P_H, &[entry]), "accepted above P_h");
    // A correct checkpoint whose `witness_utxo` value is altered, signed as altered
    let mut altered = t.built(first, P_H, &[]);
    let utxo = altered.inputs[0].witness_utxo.as_mut().unwrap();
    utxo.value -= Amount::from_sat(1);
    let entry = earlier_checkpoint(first, &altered, &AT_THRESHOLD);
    t.assert_signatures_missing(t.request(second, P_H, &[entry]), "altered witness_utxo");
    // A checkpoint transaction without inputs, which needs no signature
    let mut empty = t.built(first, P_H, &[]);
    empty.unsigned_tx.input.clear();
    empty.inputs.clear();
    let entry = serde_json::json!({
        "checkpoint_height": first,
        "unsigned_psbt_base64": base64::engine::general_purpose::STANDARD.encode(empty.serialize()),
        "signatures": [],
    });
    t.assert_signatures_missing(t.request(second, P_H, &[entry]), "no input");
}

/// The change of a checkpoint is at least `min_deposit`: below it the provider refuses, and it
/// never drops the remainder.
async fn assert_change_is_at_least_min_deposit(min_deposit: u64) {
    let large = Chain::new(&[10_000_000], min_deposit).await;
    let psbt = large.built(large.height(1), P_H, &[]);
    let fee = 10_000_000 - psbt.unsigned_tx.output.last().unwrap().value.to_sat();
    let mut remainders = vec![0, 329, 330, 331, min_deposit - 1, min_deposit];
    remainders.sort();
    remainders.dedup();
    let mut failures = vec![];
    for r in remainders {
        let t = Chain::new(&[fee + r], min_deposit).await;
        let result = t.generate(t.request(t.height(1), P_H, &[]));
        if r >= min_deposit {
            let tx = succeeded(result).unsigned_psbt.unsigned_tx;
            let change = tx.output.last().unwrap();
            if (change.value.to_sat(), &change.script_pubkey) != (r, &t.address.script_pubkey()) {
                failures.push(format!(
                    "remainder {r}: change {} sat",
                    change.value.to_sat()
                ));
            }
        } else {
            match result.map_err(refusal) {
                Err(e) if e.contains("Insufficient funds") => {}
                Err(e) => failures.push(format!("remainder {r}: refused otherwise: {e}")),
                Ok(_) => failures.push(format!("remainder {r}: built without change")),
            }
        }
    }
    assert!(
        failures.is_empty(),
        "min_deposit {min_deposit}: {failures:#?}"
    );
}

#[tokio::test]
async fn a_remainder_below_a_min_deposit_of_546_is_refused_not_dropped() {
    assert_change_is_at_least_min_deposit(546).await;
}

#[tokio::test]
async fn a_remainder_below_a_min_deposit_of_330_is_refused_not_dropped() {
    assert_change_is_at_least_min_deposit(330).await;
}

/// The number of the configuration of epoch `epoch` of the fixture `f`.
fn committee_number_of_epoch(f: &EpochZeroFixture, epoch: u64) -> u64 {
    let txn = f.db.read_txn().unwrap();
    crate::epochs::epoch_committee_number(&f.db, &txn, f.id, epoch)
        .unwrap()
        .unwrap()
}

/// The rotation checkpoint of epoch 2 (`P_h = 1090`, subnet height 90), signed by `C_1`, and the
/// regular checkpoint after it (`P_h = 1095`, subnet height 120), whose multisig `MS(C_2)` differs
/// from `MS(C_1)` as the key 5, which joined in epoch 1, is in `C_2`.
#[tokio::test]
async fn a_regular_checkpoint_after_a_rotation_checkpoint_not_recorded_is_the_same_for_a_new_member(
) {
    // The validator 4 times out before `H_4`: it is in `C_1` and not in `C_2`
    let f = EpochZeroFixture::new([9000, 9000, 9000, 1300]).await;
    in_epoch_2(&f);
    // `C_2` also holds the key 5, which is no member of `C_1`
    let number_2 = committee_number_of_epoch(&f, 2);
    let mut validators = {
        let txn = f.db.read_txn().unwrap();
        f.db.get_committee_txn(&txn, f.id, number_2)
            .unwrap()
            .unwrap()
            .validators
    };
    assert_eq!(validators.len(), 3);
    validators.push(SubnetValidator {
        pubkey: pubkey(5),
        ..validators[0].clone()
    });
    let mut txn = f.db.write_txn().unwrap();
    f.db.save_committee(
        &mut txn,
        f.id,
        number_2,
        &validators.to_committee(&f.id, number_2),
    )
    .unwrap();
    txn.commit().unwrap();
    let (c_1, c_2) = (multisig_of_epoch(&f, 1), multisig_of_epoch(&f, 2));
    assert_ne!(c_1, c_2);
    let number_1 = committee_number_of_epoch(&f, 1);
    let t = Chain::over(f, 1095);
    fund_record(
        &t.data.db,
        t.id,
        fund_outpoint(0),
        10_000_000,
        number_1,
        1005,
    );

    let old = &t.data;
    let (_dir, new) = provider_of_validator(&t.data, t.id, 5);
    let rotation_request = |p_h, previous| {
        let mut params = checkpoint_request(&t.message(90), Some(previous), p_h);
        params["earlier_checkpoints"] = serde_json::json!([]);
        params
    };
    let rotation = succeeded(generate(old, rotation_request(1090, 1089))).unsigned_psbt;
    assert_checkpoint(&rotation, true, &c_1, &c_2);
    let entry = earlier_checkpoint(90, &rotation, &AT_THRESHOLD);

    let mut regular = checkpoint_request(&t.message(120), Some(1090), 1095);
    regular["earlier_checkpoints"] = serde_json::json!([entry]);
    let by_old = succeeded(generate(old, regular.clone())).unsigned_psbt;
    let by_new = succeeded(generate(&new, regular)).unsigned_psbt;
    assert_eq!(
        by_old.unsigned_tx.compute_txid(),
        by_new.unsigned_tx.compute_txid()
    );
    assert_checkpoint(&by_new, false, &c_2, &c_2);
    assert_eq!(
        by_new.unsigned_tx.input[0].previous_output,
        change_outpoint(&rotation.unsigned_tx)
    );
}

/// A rotation checkpoint pays an unstake from the outputs of a multisig join and of a stake, the
/// only fund UTXOs of the configuration that signs it.
#[tokio::test]
async fn a_rotation_checkpoint_pays_an_unstake_from_the_outputs_of_a_multisig_join_and_a_stake() {
    use crate::db::{StakeChangeRequest, StakingChange};
    let f = EpochZeroFixture::new([9000; 4]).await;
    activate_at_1000(&f);
    record_rotation(&f, 1001);
    // A multisig join pays its collateral to the multisig in output 0, a stake in output 1
    let multisig = multisig_of_epoch(&f, 1).script_pubkey();
    let pays = |sats: u64| bitcoin::TxOut {
        value: Amount::from_sat(sats),
        script_pubkey: multisig.clone(),
    };
    let data = bitcoin::TxOut {
        value: Amount::ZERO,
        script_pubkey: bitcoin::ScriptBuf::new(),
    };
    let funding = |n: u8| [OutPoint::new(Txid::from_byte_array([n; 32]), 0)];
    let join = crate::test_utils::transaction(&funding(0xa1), vec![pays(6_000_000)]);
    let stake = crate::test_utils::transaction(&funding(0xa2), vec![data, pays(4_000_000)]);
    let mut txn = f.db.write_txn().unwrap();
    crate::ipc_lib::record_collateral_output(&f.db, &mut txn, f.id, &join, 0, 1005).unwrap();
    crate::ipc_lib::record_collateral_output(&f.db, &mut txn, f.id, &stake, 1, 1006).unwrap();
    txn.commit().unwrap();
    f.cutoff(1090);
    // The validator 4 is an ordinary member with a withdrawal that no checkpoint confirmed
    let mut state = f.state();
    state.committee.validators[3].join_txid = create_rand_txid();
    let unstake = state.committee.validators[3]
        .backup_address
        .clone()
        .assume_checked();
    let change = StakeChangeRequest {
        change: StakingChange::Withdraw {
            amount: Amount::from_sat(300_000),
        },
        validator_xpk: pubkey(4),
        validator_subnet_address: create_rand_eth_addr(),
        configuration_number: f
            .db
            .get_next_stake_change_configuration_number(f.id)
            .unwrap(),
        committee_after_change: state.committee.clone(),
        block_height: 1050,
        block_hash: create_rand_blockhash(),
        checkpoint_block_height: None,
        checkpoint_block_hash: None,
        txid: create_rand_txid(),
    };
    let change_number = change.configuration_number;
    let mut txn = f.db.write_txn().unwrap();
    f.db.save_subnet_state(&mut txn, f.id, &state, 1090)
        .unwrap();
    f.db.add_stake_change(&mut txn, f.id, change).unwrap();
    txn.commit().unwrap();
    let t = Chain::over(f, 1090);

    let mut request = checkpoint_request(&t.message(90), Some(1089), 1090);
    request["next_committee_configuration_number"] = change_number.into();
    let tx = succeeded(generate(&t.data, request))
        .unsigned_psbt
        .unsigned_tx;
    assert!(
        tx.output
            .iter()
            .any(|o| o.value.to_sat() == 300_000 && o.script_pubkey == unstake.script_pubkey()),
        "the unstake is paid"
    );
    let mut funds = vec![
        OutPoint::new(join.compute_txid(), 0),
        OutPoint::new(stake.compute_txid(), 1),
    ];
    funds.sort();
    let spent: Vec<_> = tx.input.iter().map(|i| i.previous_output).collect();
    assert_eq!(spent, funds);
}

/// A rotation checkpoint of epoch 2 pays the unstake of the validator 4, whose stake change no
/// recorded checkpoint confirmed. The rotation checkpoint of epoch 3 that follows it does not pay
/// it again, and pays the unstake of the validator 3, whose stake change comes after `P_h` of the
/// first.
#[tokio::test]
async fn a_rotation_checkpoint_does_not_pay_an_unstake_that_an_earlier_checkpoint_pays() {
    use crate::db::{StakeChangeRequest, StakingChange};
    let f = EpochZeroFixture::new([9000; 4]).await;
    in_epoch_2(&f);
    // The validator 4 is an ordinary member with a withdrawal that no checkpoint confirmed
    let mut state = f.state();
    state.committee.validators[3].join_txid = create_rand_txid();
    state.committee.validators[2].join_txid = create_rand_txid();
    let unstake = state.committee.validators[3]
        .backup_address
        .clone()
        .assume_checked();
    let later_unstake = state.committee.validators[2]
        .backup_address
        .clone()
        .assume_checked();
    let change = StakeChangeRequest {
        change: StakingChange::Withdraw {
            amount: Amount::from_sat(300_000),
        },
        validator_xpk: pubkey(4),
        validator_subnet_address: create_rand_eth_addr(),
        configuration_number: f
            .db
            .get_next_stake_change_configuration_number(f.id)
            .unwrap(),
        committee_after_change: state.committee.clone(),
        block_height: 1050,
        block_hash: create_rand_blockhash(),
        checkpoint_block_height: None,
        checkpoint_block_hash: None,
        txid: create_rand_txid(),
    };
    let change_number = change.configuration_number;
    let later = StakeChangeRequest {
        change: StakingChange::Withdraw {
            amount: Amount::from_sat(200_000),
        },
        validator_xpk: pubkey(3),
        configuration_number: change_number + 1,
        block_height: 1100,
        txid: create_rand_txid(),
        ..change.clone()
    };
    let mut txn = f.db.write_txn().unwrap();
    f.db.save_subnet_state(&mut txn, f.id, &state, 1090)
        .unwrap();
    f.db.add_stake_change(&mut txn, f.id, change).unwrap();
    f.db.add_stake_change(&mut txn, f.id, later).unwrap();
    txn.commit().unwrap();
    f.cutoff(1180);
    assert_eq!(f.state().epoch, 3);
    let number_1 = committee_number_of_epoch(&f, 1);
    let t = Chain::over(f, 1190);
    fund_record(
        &t.data.db,
        t.id,
        fund_outpoint(0),
        10_000_000,
        number_1,
        1005,
    );
    let pays = |psbt: &bitcoin::Psbt| {
        psbt.unsigned_tx
            .output
            .iter()
            .any(|o| o.value.to_sat() == 300_000 && o.script_pubkey == unstake.script_pubkey())
    };
    let pays_later = |psbt: &bitcoin::Psbt| {
        psbt.unsigned_tx.output.iter().any(|o| {
            o.value.to_sat() == 200_000 && o.script_pubkey == later_unstake.script_pubkey()
        })
    };
    let is_rotation = |psbt: &bitcoin::Psbt| {
        psbt.unsigned_tx.output[0]
            .script_pubkey
            .as_bytes()
            .last()
            .unwrap()
            & 0x04
            != 0
    };

    let mut first = checkpoint_request(&t.message(90), Some(1089), 1090);
    first["next_committee_configuration_number"] = change_number.into();
    let first = succeeded(generate(&t.data, first)).unsigned_psbt;
    assert!(
        is_rotation(&first) && pays(&first) && !pays_later(&first),
        "the first rotation checkpoint pays it"
    );

    let mut second = checkpoint_request(&t.message(120), Some(1090), 1181);
    second["earlier_checkpoints"] =
        serde_json::json!([earlier_checkpoint(90, &first, &AT_THRESHOLD)]);
    let second = succeeded(generate(&t.data, second)).unsigned_psbt;
    assert!(is_rotation(&second), "the second is a rotation checkpoint");
    assert!(
        !pays(&second),
        "the second pays no unstake that the first pays"
    );
    assert!(pays_later(&second), "the second pays the later unstake");
    assert_eq!(
        second.unsigned_tx.input[0].previous_output,
        change_outpoint(&first.unsigned_tx)
    );
}
