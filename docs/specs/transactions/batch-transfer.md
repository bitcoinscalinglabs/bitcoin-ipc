# Batch-transfer transaction

The reveal transaction of a checkpoint's commitment output. It carries the data that does not fit in the checkpoint's OP_RETURN: the recipients of the outgoing BTC transfers, the ERC20 records (token registrations, supply adjustments and transfers) and the slash pre-signatures. A relayer submits it after its checkpoint. The code calls it the batch transfer (tag `IPCTFR`).

## Transaction format

| Field | Value |
|---|---|
| version | 2 |
| nLockTime | 0 |
| input 0 | the checkpoint's commitment output (index `p + W + 1`, with `p` and `W` as in the [checkpoint format](checkpoint.md#transaction-format)). Witness `[S, cb]` with `S` the data leaf script of `D` ([commit-reveal pair](../encoding.md#commit-reveal-pair)). nSequence `0xffffffff` |
| output 0 | `max(110·r, 330)` sat to `MS` of the checkpoint's configuration |

Data `D` = `"IPCTFR"` ‖ postcard of:

| Field | Encoding |
|---|---|
| `transfers` | the transfer batches: a map from the destination subnet's `txid20` to the list of its native transfers, each an EVM recipient and an amount |
| `token_registrations` | list of `(home_token_address: EVM address, name: string, symbol: string, decimals: u8, initial_supply: compact U256)` |
| `token_supply_adjustments` | list of `(home_token_address: EVM address, delta: compact I256)`, `> 0` for a mint, `< 0` for a burn |
| `token_transfers` | map from the destination subnet's `txid20` to the list of its ERC20 transfers, each `(home_subnet_id: subnet id, home_token_address: EVM address, amount: compact U256, recipient: EVM address)` |
| `slash_signatures` | the [slash](slash.md) pre-signatures: a list of entries `(txid: 32 bytes, vout: u32, signatures: list of (index: u16, signature: 64 bytes))`, one per collateral UTXO or unbonding output, in ascending order of `(txid, vout)`. `(txid, vout)` is the output's outpoint, with the txid in internal byte order (the reverse of its hex form). Each signature is the BIP340 signature `s_i` of the slash transaction's witness, and `index` is `i − 1`, the position of the signer's key in the ascending order of the keys of the configuration that the output's slash leaf names. The signatures are in ascending order of `index`, at most one per index |

Map entries are in ascending order of `txid20`. All fields are present, empty or not. The home subnet of the registrations and supply adjustments is the checkpoint's subnet.

## Creating the transaction

A subnet accepts a transfer, native or ERC20, only if its destination is active in the Bitcoin L1 state of the subnet's [parent finality](../lifecycle.md#applying-configuration-updates-in-the-subnet). A transfer to any other destination (unknown, in epoch 0, to be killed or killed) fails on the source subnet and moves nothing. So no checkpoint carries a transfer to a killed subnet, while the source subnet creates checkpoints: a destination stays to be killed for `kill_delay_period` epochs, and the monitor still credits it ([verifying the transaction](#verifying-the-transaction)) (**unimplemented**: the source subnet accepts any destination).

Every provider builds it with its checkpoint, from the same checkpoint data and its monitor's state at `P_h` ([creating the checkpoint](checkpoint.md#creating-the-transaction)). It leaves out every entry that the monitor would reject by the rules below, the same way as every other provider. The [limits of one checkpoint](checkpoint.md#creating-the-transaction) keep the transaction standard. It needs no signature.

## Verifying the transaction

1. A monitor finds the message in a reveal transaction that spends the commitment output of a checkpoint it has processed, in this Bitcoin block or an earlier one: the data of the leaf executed by that input starts with `IPCTFR` and decodes.
2. Format. At least one of the lists and maps is not empty. Every native transfer has an amount `> 0`. The number of destination subnets in `transfers` equals the checkpoint's `B` ([OP_RETURN data](checkpoint.md#op_return-data)), and the transfer output of each destination has the sum of its transfers. Every entry of `slash_signatures` satisfies rule 1 of [slashable outputs](../slashing.md#slashable-outputs). A batch-transfer transaction that breaks a rule of steps 1 and 2 changes nothing: the monitor applies none of its data, neither transfers nor ERC20 records nor slash pre-signatures. Its checkpoint keeps its effect.
3. Native transfers. The monitor credits the transfers of a destination only if the destination is active or to be killed, and its transfer output, of at least the dust limit, pays the multisig of the destination's current configuration, or of an earlier one within its [delayed-arrival window](checkpoint.md#fund-utxos), at the height of the Bitcoin block that includes the checkpoint. When a later Bitcoin block includes the batch-transfer transaction, the destination's state is its [state at the checkpoint's Bitcoin height](../lifecycle.md#state-kept-by-the-monitor). When the same Bitcoin block includes both, the destination's state is the one that the monitor has reached when it processes the batch-transfer transaction, in the [order](../lifecycle.md#processing-bitcoin-l1-blocks) of that Bitcoin block. It then credits every transfer of that destination, and the output is a fund UTXO of the destination. Otherwise it credits none of them, and the output is not a fund UTXO. A configuration change of a destination never makes the monitor reject another subnet's checkpoint or batch-transfer transaction. The monitor does not check the recipients: every 20-byte address can be credited. If a recipient refuses the payment on the destination, the BTC stays in the destination's gateway.
4. ERC20 records. The monitor checks the ERC20 records one by one, in their order in the batch-transfer data, with running balances (the balance of a token held by a subnet). A record that breaks a rule is rejected: it changes no balance and records no rootnet message. The other ERC20 records and the native transfers still apply.
   1. Registrations: the token address is not zero, and the name and the symbol are not empty. The token has no registration record yet, and `initial_supply ≤ 2²⁵⁵ − 1`. The monitor records the registration, and the home subnet's balance becomes `initial_supply`.
   2. Supply adjustments: the token has a registration record. A mint must keep the token's balances, summed over all subnets, at most `2²⁵⁵ − 1`. A burn must be `≤` the home subnet's balance.
   3. ERC20 transfers: the token address and the recipient are not zero, and the amount is `> 0` and `≤` the source subnet's balance of that token. The monitor applies an ERC20 transfer only to a destination whose status is active or to be killed, at the height of the Bitcoin block that includes the checkpoint, as for native transfers. For any other destination it applies nothing, and the amount stays with the source.

   The sender of a rejected ERC20 transfer loses its tokens: the source subnet took them, and the monitor leaves the source subnet's balance unchanged.
5. The monitor then applies these state changes together, numbering the rootnet messages in this order: the credited native transfers (destinations in ascending order of `txid20`, each list in its order), the accepted registrations, then the accepted ERC20 transfers (in the order of the native transfers).
   - It adds the txid and height of the batch-transfer transaction to the checkpoint record.
   - It records each credited native transfer as a fund rootnet message for its destination subnet, and each accepted registration as an ERC20 registration rootnet message for every other subnet.
   - It changes the balances as in step 4, moving the amount of each accepted ERC20 transfer from the source subnet's balance to the destination's, and records each as an ERC20 transfer rootnet message for the destination.
   - It records the slash pre-signatures.
   - If output 0 pays `MS` of the checkpoint's configuration, it adds that output to the fund UTXOs of that configuration and its value to the fee reserve (fee reserve **unimplemented**). A credited transfer output adds nothing to any fee reserve.
