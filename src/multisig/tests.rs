use super::*;
use crate::test_utils::{generate_equal_weighted_keys, generate_keypairs, generate_subnet_id};
use bitcoin::consensus::encode;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::Message;
use bitcoin::sighash::{Prevouts, SighashCache, TapSighashType};
use bitcoin::taproot::LeafVersion;
use bitcoin::{
    absolute::LockTime, secp256k1::Secp256k1, transaction, AddressType, Amount, Network, OutPoint,
    Sequence, Transaction, TxIn, TxOut, Txid, Witness,
};
use bitcoincore_rpc::json::ListUnspentResultEntry;
use std::str::FromStr;

/// Verifies that this transaction is able to spend its inputs.
///
/// The `spent` closure should return the [`TxOut`] for the given [`OutPoint`] (the ones we're spending).
/// The `spent` closure should not return the same [`TxOut`] twice!
pub fn verify_transaction<S>(tx: &Transaction, mut spent: S) -> Result<(), bitcoinconsensus::Error>
where
    S: FnMut(&OutPoint) -> Option<TxOut>,
{
    let serialized_tx = encode::serialize(tx);

    // First, collect all UTXOs being spent in this transaction; `all_spent_utxos` points into them
    let spent_outputs: Vec<TxOut> = tx
        .input
        .iter()
        .map(|input| {
            spent(&input.previous_output)
                .unwrap_or_else(|| panic!("Unknown spent output: {:?}", input.previous_output))
        })
        .collect();
    let all_spent_utxos: Vec<_> = spent_outputs
        .iter()
        .map(|output| bitcoinconsensus::Utxo {
            script_pubkey: output.script_pubkey.as_bytes().as_ptr(),
            script_pubkey_len: output.script_pubkey.len() as u32,
            value: output.value.to_sat() as i64,
        })
        .collect();

    for (idx, output) in spent_outputs.iter().enumerate() {
        bitcoinconsensus::verify_with_flags(
            output.script_pubkey.as_bytes(),
            output.value.to_sat(),
            serialized_tx.as_slice(),
            Some(&all_spent_utxos),
            idx,
            bitcoinconsensus::VERIFY_ALL_PRE_TAPROOT | bitcoinconsensus::VERIFY_TAPROOT,
        )?;
    }
    Ok(())
}

#[test]
fn test_create_multisig_address_single_key() {
    let secp = Secp256k1::new();
    let public_keys = generate_equal_weighted_keys(1);
    let required_sigs = 1;
    let network = Network::Bitcoin;

    let address = create_subnet_multisig_address(
        &secp,
        &generate_subnet_id(),
        &public_keys,
        required_sigs,
        network,
    )
    .expect("Failed to create multisig address");

    assert_eq!(address.address_type(), Some(AddressType::P2tr));
}

#[test]
fn test_create_multisig_address_multiple_keys() {
    let secp = Secp256k1::new();
    let public_keys = generate_equal_weighted_keys(3);
    let required_sigs = 2;
    let network = Network::Bitcoin;

    let address = create_subnet_multisig_address(
        &secp,
        &generate_subnet_id(),
        &public_keys,
        required_sigs,
        network,
    )
    .expect("Failed to create multisig address");

    assert_eq!(address.address_type(), Some(AddressType::P2tr));
}

//
// Test spending
//

#[test]
fn test_spend_multisig_script() {
    let secp = Secp256k1::new();

    //
    // Setup: Create 3-of-5 multisig
    //

    let keypairs = generate_keypairs(5);

    for keypair in keypairs.iter() {
        let (x_only, parity) = keypair.x_only_public_key();
        println!(
            "PK = {}\nP = {:?}\nXPK = {}\nSK = {}\nADDR = {}\n\n",
            keypair.public_key(),
            parity,
            x_only,
            keypair.secret_key().display_secret(),
            alloy_primitives::Address::from_raw_public_key(
                &keypair.public_key().serialize_uncompressed()[1..]
            ),
        );
    }

    let power_per_validator = 2000;

    let committee_keys: Vec<WeightedKey> = keypairs
        .iter()
        .map(|kp| (kp.x_only_public_key().0, power_per_validator))
        .collect();

    let required_sigs = 3;
    let network = Network::Regtest;

    let subnet_id = generate_subnet_id();

    let script = create_multisig_script(&committee_keys, required_sigs)
        .expect("Failed to create multisig script");

    // dbg!(&script);

    let spend_info =
        create_subnet_multisig_spend_info(&secp, &subnet_id, &committee_keys, required_sigs)
            .expect("Failed to create multisig spend info");

    let control_block = spend_info
        .control_block(&(script.clone(), LeafVersion::TapScript))
        .expect("Should create control block");

    // dbg!(&control_block.size());

    let multisig_address =
        create_subnet_multisig_address(&secp, &subnet_id, &committee_keys, required_sigs, network)
            .expect("Failed to create multisig address");

    dbg!(&multisig_address);

    //
    // Create funding transaction
    //

    let funding_amount = Amount::from_sat(100_000);
    let funding_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: Txid::all_zeros(),
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: funding_amount,
            script_pubkey: multisig_address.script_pubkey(),
        }],
    };
    let funding_txid = funding_tx.compute_txid();

    //
    // Create spending transaction
    //

    let spending_amount = Amount::from_sat(90_000);
    let spending_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: funding_txid,
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: spending_amount,
            script_pubkey: ScriptBuf::new_op_return([1]),
        }],
    };

    //
    //  Create sighash for signing
    //

    let mut sighash_cache = SighashCache::new(&spending_tx);
    let leaf_hash = script.tapscript_leaf_hash();
    let sighash = sighash_cache
        .taproot_script_spend_signature_hash(
            0,
            &Prevouts::All(&[funding_tx.output[0].clone()]),
            leaf_hash,
            TapSighashType::Default,
        )
        .expect("Failed to create sighash");

    //
    // Case 1: Not enough signatures (only 2)
    //

    {
        let mut tx_insufficient = spending_tx.clone();
        let mut witness = Witness::new();

        // Sign with only 2 keys
        for keypair in keypairs.iter().take(2) {
            let msg =
                Message::from_digest_slice(sighash.as_ref()).expect("Failed to create message");
            let sig = secp.sign_schnorr(&msg, keypair);
            witness.push(sig.serialize());
            dbg!(sig);
        }

        // Push empty signatures for the remaining keys
        for _ in 2..keypairs.len() {
            witness.push([]); // Empty signature slots for unused keys
        }

        witness.push(script.to_bytes());
        witness.push(control_block.serialize());

        tx_insufficient.input[0].witness = witness;

        let verify_result =
            verify_transaction(&tx_insufficient, |_| Some(funding_tx.output[0].clone()));

        dbg!(&verify_result);

        assert!(
            verify_result.is_err(),
            "Transaction with insufficient signatures should fail"
        );
    }

    //
    // Case 2: Valid spend with required signatures (3 of 5)
    //
    {
        let mut tx_valid = spending_tx.clone();
        let mut witness = Witness::new();

        // Sign with 3 keys
        for (idx, keypair) in keypairs.iter().rev().enumerate() {
            // Skip keys 4 and 5, pushing empty signatures
            if idx > 2 {
                witness.push([]);
                continue;
            }
            let msg =
                Message::from_digest_slice(sighash.as_ref()).expect("Failed to create message");
            let sig = secp.sign_schnorr(&msg, keypair);
            witness.push(sig.serialize());
        }

        witness.push(script.to_bytes());
        witness.push(control_block.serialize());

        // Test the spend witness size calculation
        let spend_witness_size = multisig_spend_max_witness_size(&committee_keys, 3).unwrap();
        dbg!(spend_witness_size);
        dbg!(witness.size());
        assert!(witness.size() < spend_witness_size);

        tx_valid.input[0].witness = witness;

        let verify_result = verify_transaction(&tx_valid, |_| Some(funding_tx.output[0].clone()));

        dbg!(&verify_result);

        assert!(
            verify_result.is_ok(),
            "Transaction with sufficient signatures should pass"
        );
    }

    //
    // Case 3: Valid spend with all signatures
    //
    {
        let mut tx_all = spending_tx.clone();
        let mut witness = Witness::new();

        // Sign with all keys
        for keypair in keypairs.iter().rev() {
            let msg =
                Message::from_digest_slice(sighash.as_ref()).expect("Failed to create message");
            let sig = secp.sign_schnorr(&msg, keypair);
            witness.push(sig.serialize());
        }

        witness.push(script.to_bytes());
        witness.push(control_block.serialize());

        tx_all.input[0].witness = witness;

        let verify_result = verify_transaction(&tx_all, |_| Some(funding_tx.output[0].clone()));

        dbg!(&verify_result);

        assert!(
            verify_result.is_ok(),
            "Transaction with all signatures should pass"
        );
    }

    //
    // Case 4: Wrong signature order
    //
    {
        let mut tx_wrong_order = spending_tx.clone();
        let mut witness = Witness::new();

        // Sign with 3 keys but push signatures in wrong order
        for keypair in keypairs.iter().take(3).rev() {
            // Reverse order
            let msg =
                Message::from_digest_slice(sighash.as_ref()).expect("Failed to create message");
            let sig = secp.sign_schnorr(&msg, keypair);
            witness.push(sig.serialize());
        }

        // Push empty signatures for the remaining keys
        for _ in 3..keypairs.len() {
            witness.push([]); // Empty signature slots for unused keys
        }

        witness.push(script.to_bytes());
        witness.push(
            spend_info
                .control_block(&(script.clone(), LeafVersion::TapScript))
                .unwrap()
                .serialize(),
        );

        tx_wrong_order.input[0].witness = witness;

        let verify_result =
            verify_transaction(&tx_wrong_order, |_| Some(funding_tx.output[0].clone()));

        dbg!(&verify_result);

        assert!(
            verify_result.is_err(),
            "Transaction with wrong signature order should fail"
        );
    }
}

#[test]
fn test_multisig_addresses_different_subnet_id() {
    let secp = Secp256k1::new();
    let public_keys = generate_equal_weighted_keys(3);
    let required_sigs = 2;
    let network = Network::Bitcoin;

    let subnet_id_1 = generate_subnet_id();
    let subnet_id_2 = generate_subnet_id();

    let address_1 =
        create_subnet_multisig_address(&secp, &subnet_id_1, &public_keys, required_sigs, network)
            .expect("Failed to create first multisig address");
    dbg!(&address_1);

    let address_2 =
        create_subnet_multisig_address(&secp, &subnet_id_2, &public_keys, required_sigs, network)
            .expect("Failed to create second multisig address");
    dbg!(&address_2);

    assert_ne!(
        address_1, address_2,
        "Addresses should be different with different subnet IDs"
    );
}

#[test]
fn test_witness_size_calculation() {
    let committee_configs: [(u32, u32); 12] = [
        (1, 1),
        (2, 2),
        (2, 3),
        (3, 3),
        (3, 4),
        (3, 5),
        (5, 7),
        (7, 10),
        (11, 15),
        (11, 20),
        (14, 20),
        (19, 20),
    ];

    let secp = Secp256k1::new();

    for (threshold, committee_size) in committee_configs {
        let keypairs = generate_keypairs(committee_size as usize);
        let public_keys: Vec<WeightedKey> = keypairs
            .iter()
            .map(|kp| (kp.x_only_public_key().0, 100000))
            .collect();

        let subnet_id = generate_subnet_id();
        let script = create_multisig_script(&public_keys, threshold).unwrap();

        let spend_info =
            create_subnet_multisig_spend_info(&secp, &subnet_id, &public_keys, threshold).unwrap();
        let control_block = spend_info
            .control_block(&(script.clone(), LeafVersion::TapScript))
            .unwrap();

        // Create a witness
        let mut witness = Witness::new();

        // Add required signatures
        let dummy_sig = [1u8; bitcoin::key::constants::SCHNORR_SIGNATURE_SIZE];
        for _ in 0..threshold {
            witness.push(&dummy_sig[..]);
        }
        // Add empty signatures for unused keys
        for _ in threshold..committee_size {
            witness.push([]);
        }
        // Add the script and control block
        witness.push(script.to_bytes());
        witness.push(control_block.serialize());

        // Calculate the actual size
        let actual_size = witness.size();

        // Calculate using our function
        let calculated_size = multisig_spend_max_witness_size(&public_keys, threshold).unwrap();

        // They should match
        println!(
            "{threshold}-of-{committee_size} Witness Size: Actual={}, Calculated={}",
            actual_size, calculated_size
        );
        assert!(actual_size <= calculated_size);
    }
}

/// The maximum witness size covers the witness in which every key of the configuration signs.
#[test]
fn maximum_witness_size_covers_every_configuration_key_signature() {
    for power in [1, 16, 17, 127, 128, 255, 256, 32767, 40000] {
        let keys: Vec<WeightedKey> = sorted_test_keys().into_iter().map(|k| (k, power)).collect();
        let threshold = 2 * 4 * power / 3 + 1;
        let script = create_multisig_script(&keys, threshold).unwrap();
        let mut elements = vec![vec![0; 64]; keys.len()];
        elements.push(script.into_bytes());
        elements.push(vec![0; 65]);
        let actual = Witness::from_slice(&elements).size();
        assert!(
            multisig_spend_max_witness_size(&keys, threshold).unwrap() >= actual,
            "power {power}"
        );
    }
}

fn sorted_test_keys() -> Vec<XOnlyPublicKey> {
    let secp = Secp256k1::new();
    let mut keys: Vec<_> = (1..=4)
        .map(|n| {
            let mut bytes = [0; 32];
            bytes[31] = n;
            bitcoin::secp256k1::SecretKey::from_slice(&bytes)
                .unwrap()
                .x_only_public_key(&secp)
                .0
        })
        .collect();
    keys.sort_by_key(|k| k.serialize());
    keys
}

#[test]
fn signature_indices_follow_key_bytes_instead_of_insertion_order_or_weight() {
    let k = sorted_test_keys();
    let c = Configuration {
        keys: vec![(k[2], 99), (k[0], 7), (k[3], 1), (k[1], 40)],
        threshold: 99,
    };
    for (i, key) in k.iter().enumerate() {
        assert_eq!(c.key_index(key), Some(i as u16));
    }
    assert_eq!(c.power_at(0), Some(7));
    assert_eq!(c.power_at(1), Some(40));
    assert_eq!(c.power_at(2), Some(99));
    assert_eq!(c.power_at(3), Some(1));
}

#[test]
fn absent_configuration_key_does_not_alias_an_existing_signature_index() {
    let k = sorted_test_keys();
    let c = Configuration {
        keys: vec![(k[2], 2), (k[0], 1)],
        threshold: 3,
    };
    assert_eq!(c.key_index(&k[1]), None);
    assert_eq!(c.key_index(&k[3]), None);
}

#[test]
fn signature_indices_at_the_length_and_u16_maximum_have_no_member() {
    let k = sorted_test_keys();
    let c = Configuration {
        keys: vec![(k[0], 1), (k[1], 2)],
        threshold: 3,
    };
    assert_eq!(c.power_at(2), None);
    assert_eq!(c.power_at(u16::MAX), None);
}

#[test]
fn multisig_threshold_is_one_more_than_two_thirds_of_the_total_power() {
    for (power, threshold) in [
        (4, 3),
        (5, 4),
        (6, 5),
        (7, 5),
        (8, 6),
        (9, 7),
        (10, 7),
        (2_147_483_645, 1_431_655_764),
        (2_147_483_646, 1_431_655_765),
        (2_147_483_647, 1_431_655_765),
    ] {
        assert_eq!(multisig_threshold(power), threshold, "total power {power}");
    }
}

#[test]
fn collateral_to_power_discards_a_fraction_of_the_power_unit() {
    for (satoshis, power) in [(100, 1), (199, 1), (200, 2), (799, 7), (800, 8)] {
        assert_eq!(
            collateral_to_power(
                &Amount::from_sat(satoshis),
                &Amount::from_sat(100),
                &Amount::from_sat(100),
            )
            .unwrap(),
            power,
            "collateral {satoshis} sat"
        );
    }
}

fn create_test_utxo(amount: u64, txid: &str, vout: u32) -> ListUnspentResultEntry {
    ListUnspentResultEntry {
        txid: txid.parse().unwrap(),
        vout,
        address: None,
        label: None,
        redeem_script: None,
        witness_script: None,
        script_pub_key: ScriptBuf::new(),
        amount: Amount::from_sat(amount),
        confirmations: 1,
        spendable: true,
        solvable: true,
        descriptor: None,
        safe: true,
    }
}

#[test]
fn test_basic() {
    let target = Amount::from_sat(1000);
    let utxos = vec![
        create_test_utxo(
            500,
            "7224e1f11ddc838100abd123d23af0d02493001fdd746685dc539fe062b45e3e",
            0,
        ),
        create_test_utxo(
            1000,
            "d7f3553b9631f48a2842a2cb6e0f2b6e344bf82d3ee78295a5361adc17b838b1",
            0,
        ),
    ];
    let fee_rate = FeeRate::from_sat_per_vb(1).expect("works");
    let base_weight = Weight::from_wu(100);
    let input_weight = Weight::from_wu(50);
    let change_address = Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
        .unwrap()
        .assume_checked();

    let (selected, change) = select_coins(
        target,
        &utxos,
        fee_rate,
        base_weight,
        input_weight,
        &change_address,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();

    assert_eq!(selected.len(), 2);
    assert_eq!(change.value, Amount::from_sat(450));
}

#[test]
fn test_consolidation_sweeps_dust() {
    // One large UTXO that alone covers the target, plus dust UTXOs that selection in the
    // given order would never touch (distinct by vout).
    let target = Amount::from_sat(1000);
    let large_txid = "d7f3553b9631f48a2842a2cb6e0f2b6e344bf82d3ee78295a5361adc17b838b1";
    let dust_txid = "7224e1f11ddc838100abd123d23af0d02493001fdd746685dc539fe062b45e3e";
    let mut utxos = vec![create_test_utxo(100_000, large_txid, 0)];
    for vout in 0..5u32 {
        utxos.push(create_test_utxo(330, dust_txid, vout));
    }

    let fee_rate = FeeRate::from_sat_per_vb(1).expect("works");
    let base_weight = Weight::from_wu(100);
    let input_weight = Weight::from_wu(50);
    let change_address = Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
        .unwrap()
        .assume_checked();

    // Limit 0: selection takes only the large UTXO.
    let (selected, _) = select_coins(
        target,
        &utxos,
        fee_rate,
        base_weight,
        input_weight,
        &change_address,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].amount, Amount::from_sat(100_000));

    // Limit 3: additionally folds in the last 3 UTXOs, value into change.
    let (selected, change) = select_coins(
        target,
        &utxos,
        fee_rate,
        base_weight,
        input_weight,
        &change_address,
        3,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();
    assert_eq!(selected.len(), 4);
    assert_eq!(selected[0].amount, Amount::from_sat(100_000));
    assert!(selected[1..]
        .iter()
        .all(|u| u.amount == Amount::from_sat(330)));
    assert!(change.value >= crate::ipc_lib::P2TR_DUST_LIMIT);

    // Limit exceeding the available dust sweeps them all without overshooting.
    let (selected, _) = select_coins(
        target,
        &utxos,
        fee_rate,
        base_weight,
        input_weight,
        &change_address,
        100,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();
    assert_eq!(selected.len(), 6); // large + all 5 dust
}

/// The inputs taken beyond the ones that cover the target are the next ones of the list.
#[test]
fn test_consolidation_takes_the_next_inputs_of_the_list() {
    let txids = [
        "7224e1f11ddc838100abd123d23af0d02493001fdd746685dc539fe062b45e3e",
        "f4184fc596403b9d638783cf57adfe4c75c605f6356fbc91338530e9831e9e16",
    ];
    let mut utxos = vec![create_test_utxo(
        100_000,
        "d7f3553b9631f48a2842a2cb6e0f2b6e344bf82d3ee78295a5361adc17b838b1",
        0,
    )];
    for (n, amount) in [1_000, 2_000, 3_000, 4_000].into_iter().enumerate() {
        utxos.push(create_test_utxo(amount, txids[n % 2], n as u32));
    }
    let change_address = Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
        .unwrap()
        .assume_checked();

    let (selected, _) = select_coins(
        Amount::from_sat(1000),
        &utxos,
        FeeRate::from_sat_per_vb(1).expect("works"),
        Weight::from_wu(100),
        Weight::from_wu(50),
        &change_address,
        2,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();

    let outpoints = |utxos: &[ListUnspentResultEntry]| -> Vec<_> {
        utxos.iter().map(|u| (u.txid, u.vout)).collect()
    };
    assert_eq!(outpoints(&selected), outpoints(&utxos[..3]));
}

/// With more inputs than a standard transaction holds, the transaction spends the longest prefix
/// of the list that fits.
#[test]
fn test_inputs_within_the_size_of_a_standard_transaction() {
    let secp = Secp256k1::new();
    let committee_keys: Vec<WeightedKey> = generate_keypairs(3)
        .iter()
        .map(|kp| (kp.x_only_public_key().0, 1))
        .collect();
    let committee_address = create_subnet_multisig_address(
        &secp,
        &generate_subnet_id(),
        &committee_keys,
        2,
        bitcoin::Network::Regtest,
    )
    .unwrap();
    let txid = "7224e1f11ddc838100abd123d23af0d02493001fdd746685dc539fe062b45e3e";
    let utxos: Vec<_> = (0..1_000)
        .map(|vout| create_test_utxo(10_000, txid, vout))
        .collect();
    let max = Weight::from_wu(u64::from(bitcoin::policy::MAX_STANDARD_TX_WEIGHT));
    let witness = Weight::from_witness_data_size(
        multisig_spend_max_witness_size(&committee_keys, 2).unwrap() as u64,
    );
    let input = Weight::from_non_witness_data_size(bitcoin::TxIn::default().base_size() as u64);

    for exhaust_unspent in [true, false] {
        let tx = construct_spend_unsigned_transaction(
            &committee_keys,
            2,
            &committee_address,
            &utxos,
            exhaust_unspent,
            &[],
            &FeeRate::from_sat_per_vb(1).unwrap(),
            usize::MAX,
            crate::ipc_lib::P2TR_DUST_LIMIT,
        )
        .unwrap();
        let spent = tx.input.len() as u64;
        // 2 weight units for the segwit marker and flag
        let weight = tx.weight() + witness * spent + Weight::from_wu(2);
        assert!(weight <= max, "exhaust_unspent {exhaust_unspent}: {weight}");
        assert!(weight + input + witness > max, "one more input fits");
        let vouts: Vec<_> = tx.input.iter().map(|i| i.previous_output.vout).collect();
        assert_eq!(vouts, (0..spent as u32).collect::<Vec<_>>());
    }
}

#[test]
fn test_change_below_dust() {
    let target = Amount::from_sat(1000);
    let utxos = vec![create_test_utxo(
        1050,
        "d7f3553b9631f48a2842a2cb6e0f2b6e344bf82d3ee78295a5361adc17b838b1",
        0,
    )];
    let fee_rate = FeeRate::from_sat_per_vb(1).expect("works");
    let base_weight = Weight::from_wu(100);
    let input_weight = Weight::from_wu(50);
    let change_address = Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
        .unwrap()
        .assume_checked();

    // A remainder below the smallest change is refused
    let result = select_coins(
        target,
        &utxos,
        fee_rate,
        base_weight,
        input_weight,
        &change_address,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    );
    assert!(matches!(result, Err(MultisigError::CoinSelectionFailed(_))));

    // A remainder of exactly the smallest change is paid
    let fee = fee_rate.fee_wu(base_weight + input_weight).unwrap();
    let utxos = vec![create_test_utxo(
        (target + fee + crate::ipc_lib::P2TR_DUST_LIMIT).to_sat(),
        "d7f3553b9631f48a2842a2cb6e0f2b6e344bf82d3ee78295a5361adc17b838b1",
        0,
    )];
    let (selected, change) = select_coins(
        target,
        &utxos,
        fee_rate,
        base_weight,
        input_weight,
        &change_address,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(change.value, crate::ipc_lib::P2TR_DUST_LIMIT);
}

#[test]
fn test_insufficient_funds() {
    let target = Amount::from_sat(2000);
    let utxos = vec![
        create_test_utxo(
            500,
            "7224e1f11ddc838100abd123d23af0d02493001fdd746685dc539fe062b45e3e",
            0,
        ),
        create_test_utxo(
            1000,
            "d7f3553b9631f48a2842a2cb6e0f2b6e344bf82d3ee78295a5361adc17b838b1",
            0,
        ),
    ];
    let fee_rate = FeeRate::from_sat_per_vb(1).expect("works");
    let base_weight = Weight::from_wu(100);
    let input_weight = Weight::from_wu(50);
    let change_address = Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
        .unwrap()
        .assume_checked();

    let result = select_coins(
        target,
        &utxos,
        fee_rate,
        base_weight,
        input_weight,
        &change_address,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    );

    assert!(result.is_err());
    match result {
        Err(MultisigError::CoinSelectionFailed(_)) => {}
        _ => panic!("Expected CoinSelectionFailed error"),
    }
}

#[test]
fn test_given_order() {
    let target = Amount::from_sat(1500);
    let utxos = vec![
        create_test_utxo(
            500,
            "7224e1f11ddc838100abd123d23af0d02493001fdd746685dc539fe062b45e3e",
            0,
        ),
        create_test_utxo(
            2000,
            "d7f3553b9631f48a2842a2cb6e0f2b6e344bf82d3ee78295a5361adc17b838b1",
            0,
        ),
        create_test_utxo(
            1000,
            "f4184fc596403b9d638783cf57adfe4c75c605f6356fbc91338530e9831e9e16",
            0,
        ),
    ];
    let fee_rate = FeeRate::from_sat_per_vb(1).expect("works");
    let base_weight = Weight::from_wu(100);
    let input_weight = Weight::from_wu(50);
    let change_address = Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
        .unwrap()
        .assume_checked();

    let (selected, _) = select_coins(
        target,
        &utxos,
        fee_rate,
        base_weight,
        input_weight,
        &change_address,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();

    // The UTXOs are taken in the given order
    let amounts: Vec<_> = selected.iter().map(|u| u.amount.to_sat()).collect();
    assert_eq!(amounts, vec![500, 2000]);
}

#[test]
fn test_high_fee() {
    let target = Amount::from_sat(1000);
    let utxos = vec![create_test_utxo(
        1500,
        "7224e1f11ddc838100abd123d23af0d02493001fdd746685dc539fe062b45e3e",
        0,
    )];
    // Very high fee rate
    let fee_rate = FeeRate::from_sat_per_vb(100).expect("works");
    let base_weight = Weight::from_wu(1000); // Large tx
    let input_weight = Weight::from_wu(500); // Heavy input
    let change_address = Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
        .unwrap()
        .assume_checked();

    let result = select_coins(
        target,
        &utxos,
        fee_rate,
        base_weight,
        input_weight,
        &change_address,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    );

    assert!(result.is_err());
    match result {
        Err(MultisigError::CoinSelectionFailed(_)) => {}
        _ => panic!("Expected CoinSelectionFailed error"),
    }
}

#[test]
fn test_multiple_utxos_needed() {
    let target = Amount::from_sat(3000);
    let utxos = vec![
        create_test_utxo(
            1000,
            "7224e1f11ddc838100abd123d23af0d02493001fdd746685dc539fe062b45e3e",
            0,
        ),
        create_test_utxo(
            1200,
            "d7f3553b9631f48a2842a2cb6e0f2b6e344bf82d3ee78295a5361adc17b838b1",
            0,
        ),
        create_test_utxo(
            1500,
            "f4184fc596403b9d638783cf57adfe4c75c605f6356fbc91338530e9831e9e16",
            0,
        ),
    ];
    let fee_rate = FeeRate::from_sat_per_vb(1).expect("works");
    let base_weight = Weight::from_wu(100);
    let input_weight = Weight::from_wu(50);
    let change_address = Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
        .unwrap()
        .assume_checked();

    let (selected, change) = select_coins(
        target,
        &utxos,
        fee_rate,
        base_weight,
        input_weight,
        &change_address,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();

    // We should select at least 2 UTXOs to meet the target
    assert!(selected.len() >= 2);

    // Verify the total amount is sufficient
    let total_selected = selected
        .iter()
        .fold(Amount::ZERO, |acc, utxo| acc + utxo.amount);
    let total_fee = fee_rate
        .fee_wu(base_weight + input_weight * selected.len() as u64)
        .unwrap();
    assert!(total_selected >= target + total_fee);

    let change_out = change;
    assert_eq!(change_out.script_pubkey, change_address.script_pubkey());
    assert_eq!(change_out.value, total_selected - target - total_fee);
}

#[test]
fn test_sign_psbt() {
    let secp = Secp256k1::new();

    // Generate keypairs for the committee
    let committee_keypairs = generate_keypairs(3);
    let committee_pubkeys: Vec<WeightedKey> = committee_keypairs
        .iter()
        .map(|kp| (kp.x_only_public_key().0, 1))
        .collect();

    // Generate a subnet ID
    let subnet_id = generate_subnet_id();

    // Create the multisig script and spend info
    let required_sigs = 2;
    let script = create_multisig_script(&committee_pubkeys, required_sigs).unwrap();

    // Create a multisig address
    let multisig_address = create_subnet_multisig_address(
        &secp,
        &subnet_id,
        &committee_pubkeys,
        required_sigs,
        crate::network(),
    )
    .unwrap();

    // Create a "funding UTXO" - a UTXO that sends funds to our multisig address
    let funding_amount = Amount::from_sat(100_000);
    let utxo = bitcoincore_rpc::json::ListUnspentResultEntry {
        txid: bitcoin::Txid::from_str(
            "f61b1742ca13176464adb3cb66050c00787bb3a4eead37e985f2df1e37718126",
        )
        .unwrap(),
        vout: 0,
        address: None,
        label: None,
        redeem_script: None,
        witness_script: None,
        script_pub_key: multisig_address.script_pubkey(),
        amount: funding_amount,
        confirmations: 1,
        spendable: true,
        solvable: true,
        descriptor: None,
        safe: true,
    };

    // Destination address and amount
    let destination = Address::from_str("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080")
        .unwrap()
        .assume_checked();
    let spend_amount = Amount::from_sat(50_000);

    // Construct a PSBT for spending
    let fee_rate = FeeRate::from_sat_per_vb(2).unwrap();
    let psbt = construct_spend_psbt(
        &secp,
        &subnet_id,
        &committee_pubkeys,
        2,                 // required signatures
        &multisig_address, // Use the same address for change
        &vec![utxo],
        false,
        &[bitcoin::TxOut {
            value: spend_amount,
            script_pubkey: destination.script_pubkey(),
        }],
        &fee_rate,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();

    // Sign the PSBT with the first keypair
    let (signed_psbt, signatures) = sign_spend_psbt(&secp, psbt, committee_keypairs[0]).unwrap();

    // Verify we got exactly one signature (one for each input)
    assert_eq!(signatures.len(), 1);

    // Verify the signature is actually in the PSBT
    let (xonly_pubkey, _parity) = committee_keypairs[0].x_only_public_key();
    let found_sig = signed_psbt.inputs[0]
        .tap_script_sigs
        .iter()
        .find(|((pubkey, _), _)| *pubkey == xonly_pubkey)
        .map(|(_, sig)| sig);

    assert!(found_sig.is_some());
    assert_eq!(found_sig.unwrap().signature, signatures[0]);

    // Verify the signature is valid by checking it against the sighash
    let mut sighash_cache = SighashCache::new(&signed_psbt.unsigned_tx);
    let leaf_hash = script.tapscript_leaf_hash();

    // We need to recreate the TxOut that's being spent
    let prev_txout = TxOut {
        value: funding_amount,
        script_pubkey: multisig_address.script_pubkey(),
    };

    let sighash = sighash_cache
        .taproot_script_spend_signature_hash(
            0,
            &Prevouts::All(&[prev_txout]),
            leaf_hash,
            TapSighashType::Default,
        )
        .unwrap();

    let msg = Message::from_digest_slice(sighash.as_ref()).unwrap();

    assert!(
        secp.verify_schnorr(&signatures[0], &msg, &xonly_pubkey)
            .is_ok(),
        "Schnorr signature verification failed"
    );
}

#[test]
fn test_signing_and_spending() {
    let secp = Secp256k1::new();

    // Generate 3 keypairs for the committee
    let keypairs = generate_keypairs(3);

    for keypair in keypairs.iter() {
        let (x_only, parity) = keypair.x_only_public_key();
        println!(
            "PK = {}\nP = {:?}\nXPK = {}\nSK = {}\nADDR = {}\n\n",
            keypair.public_key(),
            parity,
            x_only,
            keypair.secret_key().display_secret(),
            alloy_primitives::Address::from_raw_public_key(
                &keypair.public_key().serialize_uncompressed()[1..]
            ),
        );
    }

    let committee_pubkeys: Vec<WeightedKey> = keypairs
        .iter()
        .map(|kp| (kp.x_only_public_key().0, 1))
        .collect();

    // Generate a subnet ID
    let subnet_id = generate_subnet_id();

    // Create a 2-of-3 multisig setup
    let required_sigs = 2_u16;
    let script = create_multisig_script(&committee_pubkeys, required_sigs.into()).unwrap();

    // Create multisig address
    let multisig_address = create_subnet_multisig_address(
        &secp,
        &subnet_id,
        &committee_pubkeys,
        required_sigs.into(),
        crate::network(),
    )
    .unwrap();

    println!("Multisig address: {}", multisig_address);

    // Create a funding UTXO that sends to our multisig address
    let funding_amount = Amount::from_sat(100_000);

    // Create the actual funding transaction (for verification later)
    let funding_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: Txid::all_zeros(),
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: funding_amount,
            script_pubkey: multisig_address.script_pubkey(),
        }],
    };

    let utxo = bitcoincore_rpc::json::ListUnspentResultEntry {
        txid: funding_tx.compute_txid(),
        vout: 0,
        address: None,
        label: None,
        redeem_script: None,
        witness_script: None,
        script_pub_key: multisig_address.script_pubkey(),
        amount: funding_amount,
        confirmations: 1,
        spendable: true,
        solvable: true,
        descriptor: None,
        safe: true,
    };

    // Destination for the spending transaction
    let destination = Address::from_str("bcrt1qrj2fz0jj45y5gx9nawgmpyzegnn828vzvletjm")
        .unwrap()
        .assume_checked();
    let spend_amount = Amount::from_sat(90_000);

    let tx_out = TxOut {
        value: spend_amount,
        script_pubkey: destination.script_pubkey(),
    };

    // Create a PSBT to spend from the multisig
    let fee_rate = FeeRate::from_sat_per_vb(2).unwrap();
    let unsigned_psbt = construct_spend_psbt(
        &secp,
        &subnet_id,
        &committee_pubkeys,
        2,                 // required signatures
        &multisig_address, // Use the same address for change
        &vec![utxo.clone()],
        false,
        &[tx_out],
        &fee_rate,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();

    // dbg!(&unsigned_psbt);

    // Sign with first keypair
    let (psbt_signed_once, sigs1) =
        sign_spend_psbt(&secp, unsigned_psbt, keypairs[0]).expect("First signature should work");

    println!("Signed with first keypair");
    assert_eq!(sigs1.len(), 1);

    // Sign with second keypair
    let (psbt_signed_twice, sigs2) = sign_spend_psbt(&secp, psbt_signed_once, keypairs[1])
        .expect("Second signature should work");

    println!("Signed with second keypair");
    assert_eq!(sigs2.len(), 1);

    // Verify the signatures are for the correct pubkeys
    let (xonly_pubkey1, _) = keypairs[0].x_only_public_key();
    let (xonly_pubkey2, _) = keypairs[1].x_only_public_key();

    // Check that signatures for both pubkeys exist in the PSBT
    let leaf_hash = script.tapscript_leaf_hash();

    assert!(psbt_signed_twice.inputs[0]
        .tap_script_sigs
        .contains_key(&(xonly_pubkey1, leaf_hash)));
    assert!(psbt_signed_twice.inputs[0]
        .tap_script_sigs
        .contains_key(&(xonly_pubkey2, leaf_hash)));

    //
    // Finalize the PSBT
    //

    let finalized_tx = finalize_spend_psbt(
        &secp,
        &subnet_id,
        &committee_pubkeys,
        required_sigs.into(),
        &psbt_signed_twice,
    )
    .expect("Failed to finalize PSBT");

    dbg!(&finalized_tx);

    // Verify the finalized transaction can spend the UTXO
    let verify_result = verify_transaction(&finalized_tx, |_| Some(funding_tx.output[0].clone()));

    assert!(
        verify_result.is_ok(),
        "Transaction should be valid with 2 of 3 signatures: {:?}",
        verify_result
    );
    println!("Transaction successfully verified with 2-of-3 signatures!");
}

#[test]
#[test_retry::retry(5)]
// For some reason this test is flaky
fn test_parallel_signing_and_spending() {
    let secp = Secp256k1::new();

    // Generate 3 keypairs for the committee
    let keypairs = generate_keypairs(3);
    let committee_pubkeys: Vec<WeightedKey> = keypairs
        .iter()
        .map(|kp| (kp.x_only_public_key().0, 1))
        .collect();

    // Generate a subnet ID
    let subnet_id = generate_subnet_id();

    // Create a 2-of-3 multisig setup
    let threshold = 2_u32;

    // Create multisig address
    let multisig_address = create_subnet_multisig_address(
        &secp,
        &subnet_id,
        &committee_pubkeys,
        threshold,
        crate::network(),
    )
    .unwrap();

    println!("Multisig address: {}", multisig_address);

    // Create two funding UTXOs that send to our multisig address
    let funding_amount1 = Amount::from_sat(70_000);
    let funding_amount2 = Amount::from_sat(60_000);

    // Create the first funding transaction (for verification later)
    let funding_tx1 = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: Txid::all_zeros(),
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: funding_amount1,
            script_pubkey: multisig_address.script_pubkey(),
        }],
    };

    // Create the second funding transaction
    let funding_tx2 = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: Txid::from_str(
                    "1111111111111111111111111111111111111111111111111111111111111111",
                )
                .unwrap(),
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: funding_amount2,
            script_pubkey: multisig_address.script_pubkey(),
        }],
    };

    let utxos = vec![
        bitcoincore_rpc::json::ListUnspentResultEntry {
            txid: funding_tx1.compute_txid(),
            vout: 0,
            address: None,
            label: None,
            redeem_script: None,
            witness_script: None,
            script_pub_key: multisig_address.script_pubkey(),
            amount: funding_amount1,
            confirmations: 1,
            spendable: true,
            solvable: true,
            descriptor: None,
            safe: true,
        },
        bitcoincore_rpc::json::ListUnspentResultEntry {
            txid: funding_tx2.compute_txid(),
            vout: 0,
            address: None,
            label: None,
            redeem_script: None,
            witness_script: None,
            script_pub_key: multisig_address.script_pubkey(),
            amount: funding_amount2,
            confirmations: 1,
            spendable: true,
            solvable: true,
            descriptor: None,
            safe: true,
        },
    ];

    // Destination for the spending transaction
    let destination = Address::from_str("bcrt1qrj2fz0jj45y5gx9nawgmpyzegnn828vzvletjm")
        .unwrap()
        .assume_checked();
    let spend_amount = Amount::from_sat(90_000);
    let tx_out = TxOut {
        value: spend_amount,
        script_pubkey: destination.script_pubkey(),
    };

    // Create a PSBT to spend from the multisig
    let fee_rate = FeeRate::from_sat_per_vb(2).unwrap();
    let unsigned_psbt = construct_spend_psbt(
        &secp,
        &subnet_id,
        &committee_pubkeys,
        2,                 // required signatures
        &multisig_address, // Use the same address for change
        &utxos,
        false,
        &[tx_out],
        &fee_rate,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();

    // Verify the PSBT has two inputs (one for each UTXO)
    assert_eq!(unsigned_psbt.inputs.len(), 2, "PSBT should have two inputs");

    // Clone the unsigned PSBT for each signer
    let unsigned_psbt_for_signer1 = unsigned_psbt.clone();
    let unsigned_psbt_for_signer2 = unsigned_psbt.clone();

    // Each signer signs their own copy of the PSBT independently
    let (_, sigs1) = sign_spend_psbt(&secp, unsigned_psbt_for_signer1, keypairs[0])
        .expect("First signature should work");

    let (_, sigs2) = sign_spend_psbt(&secp, unsigned_psbt_for_signer2, keypairs[1])
        .expect("Second signature should work");

    println!("Signed independently with two keypairs");

    // Verify we have signatures for both inputs
    assert_eq!(sigs1.len(), 2, "First signer should sign both inputs");
    assert_eq!(sigs2.len(), 2, "Second signer should sign both inputs");

    let posted = |key: usize, sigs: &Vec<bitcoin::secp256k1::schnorr::Signature>| {
        (
            committee_pubkeys[key].0,
            sigs.iter().copied().map(Some).collect::<Vec<_>>(),
        )
    };

    // Create a fresh PSBT and manually add all signatures
    let finalized_tx = finalize_spend_psbt_from_sigs(
        &secp,
        &unsigned_psbt,
        &[posted(0, &sigs1), posted(1, &sigs2)],
    )
    .expect("should finalize");

    // Verify the finalized transaction can spend the UTXO
    let verify_result = verify_transaction(&finalized_tx, |outpoint| {
        dbg!(&outpoint);
        dbg!(funding_tx1.compute_txid());
        dbg!(funding_tx2.compute_txid());

        if outpoint.txid == funding_tx1.compute_txid() && outpoint.vout == 0 {
            Some(funding_tx1.output[0].clone())
        } else if outpoint.txid == funding_tx2.compute_txid() && outpoint.vout == 0 {
            Some(funding_tx2.output[0].clone())
        } else {
            None
        }
    });

    assert!(
        verify_result.is_ok(),
        "Transaction should be valid with signatures collected in parallel but in reverse: {:?}",
        verify_result
    );

    // Create a fresh PSBT and manually add all signatures
    let finalized_tx = finalize_spend_psbt_from_sigs(
        &secp,
        &unsigned_psbt,
        &[posted(1, &sigs2), posted(0, &sigs1)],
    )
    .expect("should finalize");

    // Verify the finalized transaction can spend the UTXO
    let verify_result = verify_transaction(&finalized_tx, |outpoint| {
        dbg!(&outpoint);
        dbg!(funding_tx1.compute_txid());
        dbg!(funding_tx2.compute_txid());

        if outpoint.txid == funding_tx1.compute_txid() && outpoint.vout == 0 {
            Some(funding_tx1.output[0].clone())
        } else if outpoint.txid == funding_tx2.compute_txid() && outpoint.vout == 0 {
            Some(funding_tx2.output[0].clone())
        } else {
            None
        }
    });

    assert!(
        verify_result.is_ok(),
        "Transaction should be valid with signatures collected in parallel: {:?}",
        verify_result
    );

    println!("Transaction successfully verified with signatures collected in parallel!");
}

#[test]
fn test_weighted_spend() {
    let secp = Secp256k1::new();

    // Generate 4 keypairs with different weights
    let keypairs = crate::test_utils::generate_keypairs(4);

    // Assign different weights to each validator:
    // - Validator 0: 10 power (heavy)
    // - Validator 1: 5 power (medium)
    // - Validator 2: 3 power (light)
    // - Validator 3: 2 power (light)
    // Total power: 20
    let committee_pubkeys: Vec<WeightedKey> = vec![
        (keypairs[0].x_only_public_key().0, 10), // Heavy validator
        (keypairs[1].x_only_public_key().0, 5),  // Medium validator
        (keypairs[2].x_only_public_key().0, 3),  // Light validator
        (keypairs[3].x_only_public_key().0, 2),  // Light validator
    ];

    // Set threshold to 12 (60% of total power)
    let threshold = 12_u32;
    let subnet_id = generate_subnet_id();

    // Create multisig address
    let network = bitcoin::Network::Regtest;
    let multisig_address =
        create_subnet_multisig_address(&secp, &subnet_id, &committee_pubkeys, threshold, network)
            .unwrap();

    println!("Multisig address: {}", multisig_address);

    // Create the multisig script
    let script = create_multisig_script(&committee_pubkeys, threshold).unwrap();
    let leaf_hash = script.tapscript_leaf_hash();

    // Get spend info for the multisig
    let spend_info =
        create_subnet_multisig_spend_info(&secp, &subnet_id, &committee_pubkeys, threshold)
            .unwrap();

    // Create control block
    let control_block = spend_info
        .control_block(&(script.clone(), LeafVersion::TapScript))
        .unwrap();

    // Create a funding transaction that sends to our multisig
    let funding_amount = Amount::from_sat(100_000);
    let funding_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: Txid::all_zeros(),
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: funding_amount,
            script_pubkey: multisig_address.script_pubkey(),
        }],
    };
    let funding_txid = funding_tx.compute_txid();

    // Create spending transaction
    let spending_amount = Amount::from_sat(90_000);
    let spending_tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: funding_txid,
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: spending_amount,
            script_pubkey: ScriptBuf::new_op_return([1]),
        }],
    };

    // Create sighash for signing
    let mut sighash_cache = SighashCache::new(&spending_tx);
    let sighash = sighash_cache
        .taproot_script_spend_signature_hash(
            0,
            &Prevouts::All(&[funding_tx.output[0].clone()]),
            leaf_hash,
            TapSighashType::Default,
        )
        .expect("Failed to create sighash");

    // Test case 1: Only the heavy validator (10 power) - insufficient
    {
        let mut tx_insufficient = spending_tx.clone();
        let mut witness = Witness::new();

        // Sign with the heavy validator only (10 power)
        let msg = Message::from_digest_slice(sighash.as_ref()).expect("Failed to create message");
        let sig = secp.sign_schnorr(&msg, &keypairs[0]);

        // Add signature for validator 0 (heavy)
        witness.push(sig.serialize());

        // Empty signatures for the rest
        for _ in 1..keypairs.len() {
            witness.push([]);
        }

        witness.push(script.to_bytes());
        witness.push(control_block.serialize());

        tx_insufficient.input[0].witness = witness;

        let verify_result = super::tests::verify_transaction(&tx_insufficient, |_| {
            Some(funding_tx.output[0].clone())
        });

        // Should fail: 10 power < 12 threshold
        assert!(
            verify_result.is_err(),
            "Transaction with only the heavy validator should fail"
        );
        println!("Test case 1 passed: Heavy validator alone (10 power) cannot meet threshold");
    }

    // Test case 2: Heavy validator (10) + Light validator (2) = 12 power (exactly threshold)
    {
        let mut tx_sufficient = spending_tx.clone();
        let mut witness = Witness::new();

        // Empty signature array in reverse order of committee
        let mut signatures = vec![vec![]; keypairs.len()];

        // Sign with validators 0 (heavy, 10 power) and 3 (light, 2 power)
        let msg = Message::from_digest_slice(sighash.as_ref()).expect("Failed to create message");

        // Sign with heavy validator (index 0)
        let sig0 = secp.sign_schnorr(&msg, &keypairs[0]);
        signatures[0] = sig0.serialize().to_vec();

        // Sign with light validator (index 3)
        let sig3 = secp.sign_schnorr(&msg, &keypairs[3]);
        signatures[3] = sig3.serialize().to_vec();

        // Add signatures in reverse order
        for sig_bytes in signatures.iter().rev() {
            if sig_bytes.is_empty() {
                witness.push([]);
            } else {
                witness.push(sig_bytes.as_slice());
            }
        }

        witness.push(script.to_bytes());
        witness.push(control_block.serialize());

        tx_sufficient.input[0].witness = witness;

        let verify_result = super::tests::verify_transaction(&tx_sufficient, |_| {
            Some(funding_tx.output[0].clone())
        });

        // Should succeed: 10 + 2 = 12 power = threshold
        assert!(
            verify_result.is_ok(),
            "Transaction with exactly threshold power should succeed: {:?}",
            verify_result
        );
        println!("Test case 2 passed: Heavy validator (10 power) + Light validator (2 power) = 12 power reaches threshold");
    }

    // Test case 3: Medium validator (5) + two Light validators (3+2=5) = 10 power (insufficient)
    {
        let mut tx_insufficient = spending_tx.clone();
        let mut witness = Witness::new();

        // Empty signature array in reverse order of committee
        let mut signatures = vec![vec![]; keypairs.len()];

        // Sign with validators 1 (medium, 5 power), 2 (light, 3 power), and 3 (light, 2 power)
        let msg = Message::from_digest_slice(sighash.as_ref()).expect("Failed to create message");

        // Sign with medium validator (index 1)
        let sig1 = secp.sign_schnorr(&msg, &keypairs[1]);
        signatures[1] = sig1.serialize().to_vec();

        // Sign with light validator (index 2)
        let sig2 = secp.sign_schnorr(&msg, &keypairs[2]);
        signatures[2] = sig2.serialize().to_vec();

        // Sign with light validator (index 3)
        let sig3 = secp.sign_schnorr(&msg, &keypairs[3]);
        signatures[3] = sig3.serialize().to_vec();

        // Add signatures in reverse order
        for sig_bytes in signatures.iter().rev() {
            if sig_bytes.is_empty() {
                witness.push([]);
            } else {
                witness.push(sig_bytes.as_slice());
            }
        }

        witness.push(script.to_bytes());
        witness.push(control_block.serialize());

        tx_insufficient.input[0].witness = witness;

        let verify_result = super::tests::verify_transaction(&tx_insufficient, |_| {
            Some(funding_tx.output[0].clone())
        });

        // Should fail: 5 + 3 + 2 = 10 power < 12 threshold
        assert!(
            verify_result.is_err(),
            "Transaction with 3 validators but insufficient power should fail"
        );
        println!("Test case 3 passed: Medium (5) + two Light validators (3+2) = 10 power cannot meet threshold");
    }

    // Test case 4: Heavy validator (10) + Medium validator (5) = 15 power (above threshold)
    {
        let mut tx_above_threshold = spending_tx.clone();
        let mut witness = Witness::new();

        // Empty signature array in reverse order of committee
        let mut signatures = vec![vec![]; keypairs.len()];

        // Sign with validators 0 (heavy, 10 power) and 1 (medium, 5 power)
        let msg = Message::from_digest_slice(sighash.as_ref()).expect("Failed to create message");

        // Sign with heavy validator (index 0)
        let sig0 = secp.sign_schnorr(&msg, &keypairs[0]);
        signatures[0] = sig0.serialize().to_vec();

        // Sign with medium validator (index 1)
        let sig1 = secp.sign_schnorr(&msg, &keypairs[1]);
        signatures[1] = sig1.serialize().to_vec();

        // Add signatures in reverse order
        for sig_bytes in signatures.iter().rev() {
            if sig_bytes.is_empty() {
                witness.push([]);
            } else {
                witness.push(sig_bytes.as_slice());
            }
        }

        witness.push(script.to_bytes());
        witness.push(control_block.serialize());

        tx_above_threshold.input[0].witness = witness;

        let verify_result = super::tests::verify_transaction(&tx_above_threshold, |_| {
            Some(funding_tx.output[0].clone())
        });

        // Should succeed: 10 + 5 = 15 power > 12 threshold
        assert!(
            verify_result.is_ok(),
            "Transaction with above threshold power should succeed"
        );
        println!(
            "Test case 4 passed: Heavy (10) + Medium validator (5) = 15 power exceeds threshold"
        );
    }
}

#[test]
fn test_exhaust_unspent() {
    let secp = Secp256k1::new();

    // Create committee keys
    let keypairs = generate_keypairs(3);
    let committee_keys: Vec<WeightedKey> = keypairs
        .iter()
        .map(|kp| (kp.x_only_public_key().0, 1))
        .collect();

    // Generate subnet ID and address
    let subnet_id = generate_subnet_id();
    let network = bitcoin::Network::Regtest;
    let committee_address = create_subnet_multisig_address(
        &secp,
        &subnet_id,
        &committee_keys,
        2, // threshold
        network,
    )
    .unwrap();

    // Create UTXOs with different amounts
    let utxos = vec![
        create_test_utxo(
            5000,
            "7224e1f11ddc838100abd123d23af0d02493001fdd746685dc539fe062b45e3e",
            0,
        ),
        create_test_utxo(
            3000,
            "d7f3553b9631f48a2842a2cb6e0f2b6e344bf82d3ee78295a5361adc17b838b1",
            0,
        ),
        create_test_utxo(
            9000,
            "f4184fc596403b9d638783cf57adfe4c75c605f6356fbc91338530e9831e9e16",
            0,
        ),
    ];

    // Calculate total input amount
    let total_input_amount = utxos.iter().map(|utxo| utxo.amount).sum::<Amount>();

    // Define output
    let destination = Address::from_str("bcrt1qzswe5l7xyzvgfn4v9s96r3cxtlxhq87x2etpp7")
        .unwrap()
        .assume_checked();

    let output_amount = Amount::from_sat(1000);
    let tx_out = TxOut {
        value: output_amount,
        script_pubkey: destination.script_pubkey(),
    };

    let fee_rate = FeeRate::from_sat_per_vb(2).unwrap();

    // Case 1: Normal spend (don't exhaust UTXOs)
    let tx_normal = construct_spend_unsigned_transaction(
        &committee_keys,
        2, // threshold
        &committee_address,
        &utxos,
        false, // don't exhaust
        &[tx_out.clone()],
        &fee_rate,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();

    // Should select just enough UTXOs to cover the output
    assert!(
        tx_normal.input.len() < utxos.len(),
        "Normal spend should not use all UTXOs, used {} of {}",
        tx_normal.input.len(),
        utxos.len()
    );
    // As the checkpoint and its batch-transfer transaction: nLockTime 0, nSequence 0xffffffff
    assert_eq!(tx_normal.lock_time, bitcoin::absolute::LockTime::ZERO);
    assert!(tx_normal
        .input
        .iter()
        .all(|input| input.sequence == bitcoin::Sequence::MAX));

    // Case 2: Exhaust UTXOs
    let tx_exhaust = construct_spend_unsigned_transaction(
        &committee_keys,
        2, // threshold
        &committee_address,
        &utxos,
        true, // exhaust all UTXOs
        &[tx_out.clone()],
        &fee_rate,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();

    // Should use all UTXOs
    assert_eq!(
        tx_exhaust.input.len(),
        utxos.len(),
        "Exhaust spend should use all UTXOs"
    );

    // Should have exactly one change output plus the specified output
    assert_eq!(
        tx_exhaust.output.len(),
        2,
        "Exhaust spend should have original output plus change"
    );

    // Verify the change goes to the committee address
    assert_eq!(
        tx_exhaust.output[1].script_pubkey,
        committee_address.script_pubkey(),
        "Change output has incorrect script pubkey"
    );

    // Verify change amount is approximately what we expect
    // (total_inputs - output_amount - fees)
    let change_output_amount = tx_exhaust.output[1].value;
    let spent_amount = output_amount;
    let fee_estimate = fee_rate.fee_wu(tx_exhaust.weight()).unwrap();

    assert!(
        change_output_amount < total_input_amount - spent_amount,
        "Change amount should be less than total input minus spent amount"
    );

    // Check that the change plus output plus estimated fee is approximately equal to total input
    let total_accounted_for = change_output_amount + spent_amount + fee_estimate;
    let margin = Amount::from_sat(600); // Allow for a small margin of error in fee calculation

    assert!(
        total_accounted_for <= total_input_amount,
        "Total outputs plus fee ({}) should not exceed total input ({})",
        total_accounted_for,
        total_input_amount
    );

    dbg!(&tx_exhaust);
    dbg!(total_input_amount - total_accounted_for);

    assert!(
        total_input_amount - total_accounted_for <= margin,
        "Difference between total input and (outputs + fee) should be small"
    );

    // Case 3: Exhaust UTXOs with multiple outputs
    let tx_out2 = TxOut {
        value: Amount::from_sat(2000),
        script_pubkey: destination.script_pubkey(),
    };

    let tx_exhaust_multi = construct_spend_unsigned_transaction(
        &committee_keys,
        2, // threshold
        &committee_address,
        &utxos,
        true, // exhaust all UTXOs
        &[tx_out, tx_out2],
        &fee_rate,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();

    // Should have exactly one change output plus the two specified outputs
    assert_eq!(
        tx_exhaust_multi.output.len(),
        3,
        "Exhaust spend with multiple outputs should have all outputs plus change"
    );

    // Verify change amount reflects all outputs
    let total_outputs = tx_exhaust_multi
        .output
        .iter()
        .filter(|out| out.script_pubkey != committee_address.script_pubkey())
        .map(|out| out.value)
        .sum::<Amount>();

    let multi_change_output_amount = tx_exhaust_multi
        .output
        .iter()
        .find(|out| out.script_pubkey == committee_address.script_pubkey())
        .map(|out| out.value)
        .unwrap();

    assert!(
        multi_change_output_amount < total_input_amount - total_outputs,
        "Multi-output change amount should be less than total input minus all outputs"
    );
}

#[test]
fn parse_multisig_script_reads_keys_powers_and_threshold() {
    let keys: Vec<WeightedKey> = generate_keypairs(4)
        .iter()
        .zip([1, 16, 17, 300])
        .map(|(kp, power)| (kp.x_only_public_key().0, power))
        .collect();
    let script = create_multisig_script(&keys, 200).unwrap();
    let (parsed, threshold) = parse_multisig_script(&script).unwrap();
    assert_eq!(threshold, 200);
    assert_eq!(parsed, sort_committee_keys(&keys));
    let subnet_id_script = create_unspendable_subnet_id_script(&generate_subnet_id());
    assert!(parse_multisig_script(&subnet_id_script).is_none());
}

#[test]
fn finalize_from_sigs_counts_valid_signatures_up_to_the_threshold() {
    let secp = Secp256k1::new();
    let keypairs = generate_keypairs(4);
    let keys: Vec<WeightedKey> = keypairs
        .iter()
        .map(|kp| (kp.x_only_public_key().0, 1))
        .collect();
    let subnet_id = generate_subnet_id();
    let address =
        create_subnet_multisig_address(&secp, &subnet_id, &keys, 3, crate::network()).unwrap();
    let funding = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::from_sat(70_000),
            script_pubkey: address.script_pubkey(),
        }],
    };
    let utxo = ListUnspentResultEntry {
        txid: funding.compute_txid(),
        vout: 0,
        address: None,
        label: None,
        redeem_script: None,
        witness_script: None,
        script_pub_key: address.script_pubkey(),
        amount: Amount::from_sat(70_000),
        confirmations: 1,
        spendable: true,
        solvable: true,
        descriptor: None,
        safe: true,
    };
    let tx_out = TxOut {
        value: Amount::from_sat(30_000),
        script_pubkey: address.script_pubkey(),
    };
    let fee_rate = FeeRate::from_sat_per_vb(2).unwrap();
    let psbt = construct_spend_psbt(
        &secp,
        &subnet_id,
        &keys,
        3,
        &address,
        &[utxo],
        false,
        &[tx_out],
        &fee_rate,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();
    let posted = |i: usize| {
        let (_, sigs) = sign_spend_psbt(&secp, psbt.clone(), keypairs[i]).unwrap();
        (keys[i].0, sigs.into_iter().map(Some).collect::<Vec<_>>())
    };
    let (other, _) = generate_keypairs(1)[0].x_only_public_key();
    let (_, foreign) = sign_spend_psbt(&secp, psbt.clone(), generate_keypairs(1)[0]).unwrap();

    // two valid signatures, a key outside the leaf, a malformed one and a signature of another key
    let mut signatures = vec![
        posted(0),
        posted(1),
        (other, foreign.iter().copied().map(Some).collect()),
        (keys[2].0, vec![None]),
        (keys[3].0, foreign.iter().copied().map(Some).collect()),
    ];
    match finalize_spend_psbt_from_sigs(&secp, &psbt, &signatures) {
        Err(MultisigError::SignaturesMissing(missing)) => assert_eq!(missing, vec![(0, 2, 3)]),
        other => panic!(
            "expected missing signatures, got {:?}",
            other.map(|tx| tx.compute_txid())
        ),
    }

    // the valid signature of key 3 after its invalid one reaches the threshold
    signatures.push(posted(3));
    let tx = finalize_spend_psbt_from_sigs(&secp, &psbt, &signatures).unwrap();
    verify_transaction(&tx, |outpoint| {
        (outpoint.txid == funding.compute_txid()).then(|| funding.output[0].clone())
    })
    .unwrap();
}

/// Signers posted without keys get the leaf key for which their signatures verify. A signer of a
/// key outside the leaf and one with no signature are dropped.
#[test]
fn signers_of_spend_psbt_takes_the_keys_from_the_leaf() {
    let secp = Secp256k1::new();
    let keypairs = generate_keypairs(4);
    let keys: Vec<WeightedKey> = keypairs
        .iter()
        .map(|kp| (kp.x_only_public_key().0, 1))
        .collect();
    let subnet_id = generate_subnet_id();
    let address =
        create_subnet_multisig_address(&secp, &subnet_id, &keys, 3, crate::network()).unwrap();
    let funding = Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::from_sat(70_000),
            script_pubkey: address.script_pubkey(),
        }],
    };
    let utxo = ListUnspentResultEntry {
        txid: funding.compute_txid(),
        vout: 0,
        address: None,
        label: None,
        redeem_script: None,
        witness_script: None,
        script_pub_key: address.script_pubkey(),
        amount: Amount::from_sat(70_000),
        confirmations: 1,
        spendable: true,
        solvable: true,
        descriptor: None,
        safe: true,
    };
    let tx_out = TxOut {
        value: Amount::from_sat(30_000),
        script_pubkey: address.script_pubkey(),
    };
    let fee_rate = FeeRate::from_sat_per_vb(2).unwrap();
    let psbt = construct_spend_psbt(
        &secp,
        &subnet_id,
        &keys,
        3,
        &address,
        &[utxo],
        false,
        &[tx_out],
        &fee_rate,
        0,
        crate::ipc_lib::P2TR_DUST_LIMIT,
    )
    .unwrap();
    let signed = |keypair: bitcoin::key::Keypair| {
        let (_, sigs) = sign_spend_psbt(&secp, psbt.clone(), keypair).unwrap();
        sigs.into_iter().map(Some).collect::<Vec<_>>()
    };
    let outsider = generate_keypairs(1)[0];

    let posted = vec![
        signed(keypairs[3]),
        signed(outsider),
        vec![None],
        signed(keypairs[0]),
        signed(keypairs[1]),
    ];
    let signers = signers_of_spend_psbt(&secp, &psbt, &posted).unwrap();
    assert_eq!(
        signers.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
        vec![keys[3].0, keys[0].0, keys[1].0]
    );
    assert_eq!(signers[0].1, posted[0]);

    let tx = finalize_spend_psbt_from_sigs(&secp, &psbt, &signers).unwrap();
    verify_transaction(&tx, |outpoint| {
        (outpoint.txid == funding.compute_txid()).then(|| funding.output[0].clone())
    })
    .unwrap();
}

/// A transaction with one input per configuration (keys and threshold), each input with the leaf
/// of its configuration, and the outputs that the inputs spend, in input order.
pub(crate) fn spend_of_configurations(
    secp: &Secp256k1<All>,
    configurations: &[(&[WeightedKey], Power)],
) -> (bitcoin::Psbt, Vec<TxOut>) {
    let subnet_id = generate_subnet_id();
    let fee_rate = FeeRate::from_sat_per_vb(2).unwrap();
    let (psbts, spent): (Vec<_>, Vec<_>) = configurations
        .iter()
        .enumerate()
        .map(|(n, (keys, threshold))| {
            let address = create_subnet_multisig_address(
                secp,
                &subnet_id,
                keys,
                *threshold,
                crate::network(),
            )
            .unwrap();
            let utxo = ListUnspentResultEntry {
                script_pub_key: address.script_pubkey(),
                ..create_test_utxo(70_000, &format!("{:064x}", n + 1), 0)
            };
            let tx_out = TxOut {
                value: Amount::from_sat(30_000),
                script_pubkey: address.script_pubkey(),
            };
            let psbt = construct_spend_psbt(
                secp,
                &subnet_id,
                keys,
                *threshold,
                &address,
                &[utxo],
                false,
                &[tx_out],
                &fee_rate,
                0,
                crate::ipc_lib::P2TR_DUST_LIMIT,
            )
            .unwrap();
            let spent = psbt.inputs[0].witness_utxo.clone().unwrap();
            (psbt, spent)
        })
        .unzip();
    let mut unsigned_tx = psbts[0].unsigned_tx.clone();
    unsigned_tx.input = psbts
        .iter()
        .flat_map(|psbt| psbt.unsigned_tx.input.clone())
        .collect();
    let mut psbt = bitcoin::Psbt::from_unsigned_tx(unsigned_tx).unwrap();
    psbt.inputs = psbts.iter().flat_map(|psbt| psbt.inputs.clone()).collect();
    (psbt, spent)
}

/// Verifies every input of `tx` against the output it spends, `spent` in input order.
fn verify_inputs(tx: &Transaction, spent: &[TxOut]) {
    verify_transaction(tx, |outpoint| {
        tx.input
            .iter()
            .position(|input| input.previous_output == *outpoint)
            .map(|input| spent[input].clone())
    })
    .unwrap();
}

/// Each signature of a row counts for the key of its input's leaf. Inputs of the disjoint
/// configurations {A, B, C, D} and {E, F, G, H}, threshold 3: a row with a copy of A's signature of
/// input 0 and E's signature of input 1 counts for A and for E.
#[test]
fn signers_of_spend_psbt_resolves_each_signature_of_a_row_by_its_input() {
    let secp = Secp256k1::new();
    let keypairs = generate_keypairs(8);
    let keys: Vec<WeightedKey> = keypairs
        .iter()
        .map(|kp| (kp.x_only_public_key().0, 1))
        .collect();
    let (psbt, spent) = spend_of_configurations(&secp, &[(&keys[..4], 3), (&keys[4..], 3)]);
    let signed = |n: usize| sign_spend_psbt(&secp, psbt.clone(), keypairs[n]).unwrap().1;
    let (a, e) = (signed(0), signed(4));

    let mut posted = vec![vec![Some(a[0]), Some(e[1])]];
    posted.extend([0, 1, 2, 5, 6].map(|n| signed(n).into_iter().map(Some).collect()));
    let signers = signers_of_spend_psbt(&secp, &psbt, &posted).unwrap();
    assert_eq!(signers[0], (keys[0].0, vec![Some(a[0]), None]));
    assert_eq!(signers[1], (keys[4].0, vec![None, Some(e[1])]));

    let tx = finalize_spend_psbt_from_sigs(&secp, &psbt, &signers).unwrap();
    verify_inputs(&tx, &spent);
}

/// Inputs of the configurations {A, B, C, D} and {D, E, F, G}, threshold 3. D's signature of
/// input 1 in the slot of input 0 is dropped and D's signature of input 1 after it counts. A row
/// posted twice counts its key once.
#[test]
fn signers_of_spend_psbt_drops_a_wrong_input_signature_and_counts_a_repeated_row_once() {
    let secp = Secp256k1::new();
    let keypairs = generate_keypairs(7);
    let keys: Vec<WeightedKey> = keypairs
        .iter()
        .map(|kp| (kp.x_only_public_key().0, 1))
        .collect();
    let (psbt, spent) = spend_of_configurations(&secp, &[(&keys[..4], 3), (&keys[3..], 3)]);
    let signed = |n: usize| {
        let (_, sigs) = sign_spend_psbt(&secp, psbt.clone(), keypairs[n]).unwrap();
        sigs.into_iter().map(Some).collect::<Vec<_>>()
    };
    let d = signed(3);

    let mut posted = vec![vec![d[1], d[1]], signed(0), signed(0), signed(1), signed(4)];
    let signers = signers_of_spend_psbt(&secp, &psbt, &posted).unwrap();
    assert_eq!(
        signers.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
        vec![keys[3].0, keys[0].0, keys[1].0, keys[4].0]
    );
    assert_eq!(signers[0].1, vec![None, d[1]]);
    match finalize_spend_psbt_from_sigs(&secp, &psbt, &signers) {
        Err(MultisigError::SignaturesMissing(missing)) => {
            assert_eq!(missing, vec![(0, 2, 3), (1, 2, 3)])
        }
        other => panic!(
            "expected missing signatures, got {:?}",
            other.map(|tx| tx.compute_txid())
        ),
    }

    posted.extend([signed(2), signed(5)]);
    let signers = signers_of_spend_psbt(&secp, &psbt, &posted).unwrap();
    let tx = finalize_spend_psbt_from_sigs(&secp, &psbt, &signers).unwrap();
    verify_inputs(&tx, &spent);
}
