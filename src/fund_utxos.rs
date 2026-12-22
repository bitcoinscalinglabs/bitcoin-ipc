//! The fund UTXOs of a subnet: the accepted outputs locked under the multisig of one of its
//! configurations, each with the Bitcoin height that accepted it and the one that spent it.

use bitcoin::{Amount, OutPoint, Transaction, Txid};
use heed::RwTxn;

use crate::db::{DatabaseCore, DbError, FundUtxo, Spend, StateAt};
use crate::SubnetId;

/// Records the output `outpoint`, accepted at Bitcoin height `height` by the transaction `txid`.
/// An outpoint that has a record keeps it.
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
        spent: None,
    };
    db.put_fund_utxo(txn, &record)
}

/// Records every fund UTXO that `tx`, in a Bitcoin block at `height`, spends.
pub fn record_spends<D: DatabaseCore>(
    db: &D,
    txn: &mut RwTxn,
    tx: &Transaction,
    height: u64,
) -> Result<(), DbError> {
    let txid = tx.compute_txid();
    for input in &tx.input {
        let Some(mut record) = db.get_fund_utxo_txn(txn, &input.previous_output)? else {
            continue;
        };
        if record.spent.is_none() {
            record.spent = Some(Spend { height, txid });
            db.put_fund_utxo(txn, &record)?;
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
        create_rand_addr, deposit_tx, process_tx, set_last_processed, transaction, EpochZeroFixture,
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
                crate::DEFAULT_BTC_FEE_RATE,
                &[input],
            )
            .unwrap()
            .unsigned_tx
    }

    #[tokio::test]
    async fn fund_utxo_is_held_from_its_accepting_height_until_its_spending_height() {
        let f = EpochZeroFixture::new([1000; 4]).await;
        let deposit = deposit(&f, 50_000);
        let held = OutPoint::new(deposit.compute_txid(), 1);
        process_tx(&f.db, &deposit, 110);
        process_tx(&f.db, &transaction(&[held], vec![]), 115);
        set_last_processed(&f.db, 120);

        assert!(fund_utxos_at(&f.db, f.id, 109).is_empty());
        assert_eq!(fund_utxos_at(&f.db, f.id, 110), vec![held]);
        assert_eq!(fund_utxos_at(&f.db, f.id, 114), vec![held]);
        assert!(fund_utxos_at(&f.db, f.id, 115).is_empty());
        assert!(fund_utxos_at(&f.db, f.id, 120).is_empty());
    }

    #[tokio::test]
    async fn balance_at_height_is_the_sum_of_the_fund_utxos() {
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
        let random = OutPoint::new(crate::test_utils::create_rand_txid(), 0);
        process_tx(&f.db, &transaction(&[random], vec![payment]), 110);
        let other_script = deposit_tx(f.id, 50_000, &create_rand_addr().script_pubkey());
        process_tx(&f.db, &other_script, 110);

        assert!(fund_utxos_at(&f.db, f.id, 110).is_empty());
    }
}
