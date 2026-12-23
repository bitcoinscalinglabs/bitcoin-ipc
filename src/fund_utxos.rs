//! The fund UTXOs of a subnet: the accepted outputs locked under the multisig of one of its
//! configurations, each with the Bitcoin height that accepted it and the one that spent it.

use bitcoin::{Amount, OutPoint, Transaction, Txid};
use heed::RwTxn;

use crate::db::{DatabaseCore, DbError, FundUtxo, Spend, StateAt};
use crate::SubnetId;

/// Records the output `outpoint`, accepted at Bitcoin height `height` by the transaction `txid`,
/// with its spend if a Bitcoin block spent it before. An outpoint that has a record keeps it.
#[allow(clippy::too_many_arguments)]
pub fn record_accepted<D: DatabaseCore>(
    db: &D,
    txn: &mut RwTxn,
    subnet_id: SubnetId,
    outpoint: OutPoint,
    value: Amount,
    committee_number: u64,
    height: u64,
    txid: Txid,
) -> Result<(), DbError> {
    if db.get_fund_utxo_txn(txn, &outpoint)?.is_some() {
        return Ok(());
    }
    let record = FundUtxo {
        subnet_id,
        outpoint,
        value,
        committee_number,
        accepted_height: height,
        accepted_txid: txid,
        spent: db.get_saved_output_spend_txn(txn, &outpoint)?,
    };
    db.put_fund_utxo(txn, &record)
}

/// Records every fund UTXO that `tx`, in a Bitcoin block at `height`, spends, and every output
/// of a saved transaction that it spends: a transfer output can be credited after its spend.
pub fn record_spends<D: DatabaseCore>(
    db: &D,
    txn: &mut RwTxn,
    tx: &Transaction,
    height: u64,
) -> Result<(), DbError> {
    let spend = Spend {
        height,
        txid: tx.compute_txid(),
    };
    for input in &tx.input {
        let outpoint = &input.previous_output;
        if let Some(mut record) = db.get_fund_utxo_txn(txn, outpoint)? {
            if record.spent.is_none() {
                record.spent = Some(spend);
                db.put_fund_utxo(txn, &record)?;
            }
        } else if db.get_transaction_txn(txn, &outpoint.txid)?.is_some() {
            db.put_saved_output_spend(txn, outpoint, &spend)?;
        }
    }
    Ok(())
}

/// The fund UTXOs of the subnet at the height of `state`: accepted at or below it and not spent
/// at or below it.
pub fn at(state: &StateAt, subnet_id: SubnetId) -> Result<Vec<FundUtxo>, DbError> {
    let height = state.height();
    Ok(state
        .fund_utxo_records(subnet_id)?
        .into_iter()
        .filter(|r| r.accepted_height <= height && r.spent.is_none_or(|s| s.height > height))
        .map(|r| FundUtxo { spent: None, ..r })
        .collect())
}

/// The sum of the fund UTXOs of the subnet at the height of `state`, over every configuration.
pub fn balance_at(state: &StateAt, subnet_id: SubnetId) -> Result<Amount, DbError> {
    Ok(at(state, subnet_id)?.iter().map(|r| r.value).sum())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::HeedDb;
    use crate::ipc_lib::IpcCheckpointSubnetMsg;
    use crate::test_utils::{
        create_rand_addr, create_rand_txid, create_test_db, deposit_tx, generate_subnet_id,
        process_tx, set_last_processed, transaction, EpochZeroFixture,
    };
    use bitcoincore_rpc::json::ListUnspentResultEntry;

    fn fund_utxos_at(db: &HeedDb, subnet_id: SubnetId, height: u64) -> Vec<OutPoint> {
        let txn = db.read_txn().unwrap();
        let state = db.state_at(&txn, Some(height)).unwrap();
        at(&state, subnet_id)
            .unwrap()
            .iter()
            .map(|r| r.outpoint)
            .collect()
    }

    fn balance(db: &HeedDb, subnet_id: SubnetId, height: u64) -> Amount {
        let txn = db.read_txn().unwrap();
        balance_at(&db.state_at(&txn, Some(height)).unwrap(), subnet_id).unwrap()
    }

    /// A deposit of `sats` to `MS(C_wlist)` of the fixture's subnet
    fn deposit(f: &EpochZeroFixture, sats: u64) -> Transaction {
        deposit_tx(f.id, sats, &f.signer().address.script_pubkey())
    }

    /// A checkpoint transaction of the fixture's subnet whose only fund input is output 1 of
    /// `deposit`
    fn checkpoint_spending(f: &EpochZeroFixture, deposit: &Transaction) -> Transaction {
        let signer = f.signer();
        let input = ListUnspentResultEntry {
            txid: deposit.compute_txid(),
            vout: 1,
            address: None,
            label: None,
            redeem_script: None,
            witness_script: None,
            script_pub_key: signer.address.script_pubkey(),
            amount: deposit.output[1].value,
            confirmations: 1,
            spendable: true,
            solvable: true,
            descriptor: None,
            safe: true,
        };
        f.message(&[])
            .build_checkpoint_psbt(
                &signer,
                &signer.address,
                false,
                crate::TEST_FEE_RATE,
                &[input],
                crate::ipc_lib::P2TR_DUST_LIMIT,
            )
            .unwrap()
            .unsigned_tx
    }

    /// Records output 1 of the transaction `txid` as a fund UTXO of `subnet_id` of `sats`,
    /// accepted at Bitcoin height `height`
    fn accept(db: &HeedDb, subnet_id: SubnetId, txid: Txid, sats: u64, height: u64) {
        let mut txn = db.write_txn().unwrap();
        record_accepted(
            db,
            &mut txn,
            subnet_id,
            OutPoint::new(txid, 1),
            Amount::from_sat(sats),
            0,
            height,
            txid,
        )
        .unwrap();
        db.set_last_processed_block(&mut txn, height).unwrap();
        txn.commit().unwrap();
    }

    /// Records a transaction at Bitcoin height `height` that spends output 1 of `txid`
    fn spend(db: &HeedDb, txid: Txid, height: u64) {
        let mut txn = db.write_txn().unwrap();
        let tx = transaction(&[OutPoint::new(txid, 1)], vec![]);
        record_spends(db, &mut txn, &tx, height).unwrap();
        db.set_last_processed_block(&mut txn, height).unwrap();
        txn.commit().unwrap();
    }

    #[test]
    fn fund_utxo_is_held_from_its_accepting_height_until_its_spending_height() {
        // (accepting height, spending height, heights at which the output is a fund UTXO,
        // heights at which it is not)
        for (accepted, spent, held, not_held) in [
            (110, 115, vec![110, 114], vec![109, 115, 120]),
            (110, 110, vec![], vec![109, 110, 120]),
        ] {
            let db = create_test_db();
            let id = generate_subnet_id();
            let txid = create_rand_txid();
            accept(&db, id, txid, 50_000, accepted);
            spend(&db, txid, spent);
            set_last_processed(&db, 120);
            let txn = db.read_txn().unwrap();
            for height in held {
                let records = at(&db.state_at(&txn, Some(height)).unwrap(), id).unwrap();
                assert_eq!(records.len(), 1, "Bitcoin height {height}");
                assert_eq!(records[0].subnet_id, id);
                assert_eq!(records[0].outpoint, OutPoint::new(txid, 1));
                assert_eq!(records[0].value, Amount::from_sat(50_000));
                assert_eq!(records[0].committee_number, 0);
                assert_eq!(records[0].accepted_height, accepted);
                assert_eq!(records[0].accepted_txid, txid);
                // A spend above the height is not part of the answer
                assert!(records[0].spent.is_none(), "Bitcoin height {height}");
            }
            for height in not_held {
                let records = at(&db.state_at(&txn, Some(height)).unwrap(), id).unwrap();
                assert!(records.is_empty(), "Bitcoin height {height}");
            }
        }
    }

    #[test]
    fn answer_at_a_height_is_unchanged_by_later_bitcoin_blocks() {
        let db = create_test_db();
        let id = generate_subnet_id();
        let (first, second) = (create_rand_txid(), create_rand_txid());
        accept(&db, id, first, 500, 10);
        let before = {
            let txn = db.read_txn().unwrap();
            serde_json::to_value(at(&db.state_at(&txn, Some(10)).unwrap(), id).unwrap()).unwrap()
        };
        accept(&db, id, second, 700, 11);
        spend(&db, first, 20);
        let txn = db.read_txn().unwrap();
        let after = at(&db.state_at(&txn, Some(10)).unwrap(), id).unwrap();
        assert_eq!(serde_json::to_value(after).unwrap(), before);
    }

    #[test]
    fn balance_at_height_counts_only_the_subnets_unspent_fund_utxos() {
        let db = create_test_db();
        let (id, other) = (generate_subnet_id(), generate_subnet_id());
        let (d1, d2) = (create_rand_txid(), create_rand_txid());
        accept(&db, id, d1, 500, 10);
        accept(&db, id, d2, 700, 11);
        accept(&db, other, create_rand_txid(), 900, 12);
        spend(&db, d1, 20);
        let txn = db.read_txn().unwrap();
        for (height, sats) in [(9, 0), (10, 500), (11, 1200), (12, 1200), (20, 700)] {
            let state = db.state_at(&txn, Some(height)).unwrap();
            assert_eq!(
                balance_at(&state, id).unwrap(),
                Amount::from_sat(sats),
                "Bitcoin height {height}"
            );
        }
    }

    #[tokio::test]
    async fn checkpoint_change_replaces_its_spent_input_in_the_balance() {
        let f = EpochZeroFixture::new([1000; 4]).await;
        let (d1, d2) = (deposit(&f, 50_000), deposit(&f, 70_000));
        process_tx(&f.db, &d1, 110);
        process_tx(&f.db, &d2, 111);
        let checkpoint = checkpoint_spending(&f, &d1);
        let change = {
            let txn = f.db.read_txn().unwrap();
            IpcCheckpointSubnetMsg::from_checkpoint_tx(&f.db, &txn, &checkpoint)
                .unwrap()
                .change_output
                .unwrap()
                .1
        };
        process_tx(&f.db, &checkpoint, 112);

        assert_eq!(balance(&f.db, f.id, 111), Amount::from_sat(120_000));
        assert_eq!(balance(&f.db, f.id, 112), change + Amount::from_sat(70_000));
    }

    #[tokio::test]
    async fn payment_without_a_message_is_never_a_fund_utxo() {
        let f = EpochZeroFixture::new([1000; 4]).await;
        let multisig = f.signer().address.script_pubkey();
        let payment = bitcoin::TxOut {
            value: Amount::from_sat(50_000),
            script_pubkey: multisig,
        };
        let random = OutPoint::new(create_rand_txid(), 0);
        process_tx(&f.db, &transaction(&[random], vec![payment]), 110);
        let other_script = deposit_tx(f.id, 50_000, &create_rand_addr().script_pubkey());
        process_tx(&f.db, &other_script, 110);

        assert!(fund_utxos_at(&f.db, f.id, 110).is_empty());
    }
}
