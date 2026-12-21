# Deposit and fee top-up

With a deposit transaction, a user sends BTC into a subnet, which credits it to an EVM address (a top-down fund message). With a fee top-up transaction, anyone adds BTC to the subnet's [fee reserve](../lifecycle.md#fee-reserve) for a validator, and the monitor credits the payment to that validator (fee top-up **unimplemented**). A fee top-up transaction is a deposit transaction without a destination address. The code calls the deposit "fund" (tag `IPCFND`).

## Transaction format

One transaction, funded by the depositor's wallet:

| Output | Value | scriptPubKey |
|---|---|---|
| 0 | 0 | OP_RETURN with 46 data bytes (deposit) or 58 data bytes (fee top-up) |
| 1 | the deposited amount | `MS(C)` of the subnet's current configuration `C` |
| 2 | wallet change | optional |

OP_RETURN data:

| Offset (bytes) | Size (bytes) | Field |
|---|---|---|
| 0 | 6 | ASCII `IPCFND` |
| 6 | 20 | `txid20` of the subnet id |
| 26 | 20 | deposit: the EVM address to credit |
| 26 | 32 | fee top-up: the validator key `pk` of the validator it pays for, x-only |

Its inputs signal replacement (BIP125).

## Creating the transaction

The provider's `fundsubnet` call builds it with its wallet ([creating a transaction](../lifecycle.md#creating-a-transaction)), paying the multisig of the current configuration (`C_wlist` in epoch 0), for a subnet in a status that condition (b) allows. A validator's provider submits the fee top-up transactions of its validator's share automatically ([fee reserve](../lifecycle.md#fee-reserve)).

## Verifying the transaction

A deposit transaction in the Bitcoin block at height `H` is valid iff, when the monitor processes it in `H` ([order](../lifecycle.md#processing-bitcoin-l1-blocks)):

- (a) output 0 is an [OP_RETURN output](../encoding.md#op_return-output) whose data has 46 bytes and starts with `IPCFND`,
- (b) the subnet that the data names is in epoch 0 or active,
- (c) output 1 has a value `≥ min_deposit`, and
- (d) output 1 pays `MS(C)`, where `C` is the current configuration (`C_wlist` in epoch 0) or an earlier one within its [delayed-arrival window](checkpoint.md#fund-utxos).

A fee top-up transaction is valid under the same conditions, with 58 data bytes in (a) and the subnet in epoch 0, active or to be killed in (b) (fee top-up **unimplemented**).

When the monitor processes `H`, a valid deposit or fee top-up transaction makes output 1 a fund UTXO of `C`, which checkpoints spend. For a deposit transaction, the monitor records a fund rootnet message for the subnet: the address, the amount (output 1's value), the next message nonce of the subnet and the Bitcoin block at `H`. The subnet credits the amount once its parent finality reaches `H`, in epoch 0 as after activation. Deposits back the BTC that the subnet mints. A fee top-up transaction records no message. It adds its value to the fee reserve, which alone pays for checkpoints, and to the payments of the validator key that it names in the current epoch.

The monitor ignores an invalid deposit or fee top-up transaction as a message: the subnet mints nothing for it, and output 1 is not a fund UTXO.

The deposit and fee top-up transactions of epoch 0 are fund UTXOs of `C_wlist`, which the checkpoints of epoch 0 and the rotation checkpoint of epoch 1 spend.
