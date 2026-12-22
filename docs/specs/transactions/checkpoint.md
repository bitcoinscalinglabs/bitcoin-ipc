# Checkpoint

A checkpoint is the Bitcoin L1 transaction that a subnet creates at each [checkpoint height](../lifecycle.md#checkpoints). It commits the subnet block, pays withdrawals and outgoing transfers from the subnet's fund UTXOs, refreshes and exits collateral UTXOs, and commits to the data that its [batch-transfer transaction](batch-transfer.md) reveals. A relayer submits both ([creating the transaction](#creating-the-transaction)).

## Rotation and regular checkpoints

[Regular and rotation checkpoints](../lifecycle.md#regular-and-rotation-checkpoints) defines both kinds and the epoch of a checkpoint. The **checkpoint's configuration** is the configuration of its epoch (`C_wlist` in epoch 0), and its **previous configuration** that of the epoch before (`C_wlist` in epoch 1). Both kinds have the format below.

## Transaction format

Version 2, nLockTime 0, nSequence `0xffffffff` on every input. `p` is the number of collateral UTXOs that the checkpoint refreshes or exits, `W` the number of withdrawals it pays, and `B` the number of its transfer batches, one per destination subnet, each with any number of native transfers to that subnet. [Encoding](../encoding.md#notation) defines `r`, `fee_r`, `MS` and `txid20`.

### Inputs

| Index | Count | Input | Spent through | Signed by |
|---|---|---|---|---|
| 0 | 1 | the first fund input (list below) | leaf `M(C)` of `MS(C)`, with the [multisig witness](../encoding.md#configuration-multisig), where `C` is the configuration that locks the input | validators of `C` |
| 1 … p | p (note 1) | the collateral UTXOs that the checkpoint refreshes or exits | the [cooperative-exit leaf](../encoding.md#collateral-script) | the collateral UTXO's owner, and validators of the configuration that the collateral UTXO names |
| p + 1 … | the other fund inputs | the remaining fund inputs (list below) | as input 0 | as input 0 |

The fund inputs are fund UTXOs, in this order:

1. The change of the previous checkpoint (note 2).
2. Fund UTXOs of the earlier configurations that still hold funds, oldest configuration first (note 3).
3. Fund UTXOs of the checkpoint's configuration.

Within each group and each configuration, the inputs are in their order on Bitcoin L1, each fund UTXO once (this order **unimplemented**). Within the size of a standard transaction, the provider takes the fund inputs first, then the pairs, then the payments, each as a prefix of its list. The next checkpoint spends the rest. A checkpoint may spend the change output of the previous checkpoint before that checkpoint is in a final Bitcoin block. Every other input must spend an output of a transaction in a final Bitcoin block that the monitor has processed (**unimplemented**). No two checkpoints that are not final may spend the same fund UTXO.

The validators of the configuration that locks or names an input sign that input with `SIGHASH_DEFAULT`, seated or not (**unimplemented**: a validator posts its Bitcoin signatures only if it is in the [validator set](../slashing.md#casting-an-eots-vote) at the checkpoint height). These [Bitcoin signatures](../lifecycle.md#signatures-of-the-validators) cover the whole transaction.

Notes:

1. Every checkpoint of epoch `e ≥ 1` refreshes the collateral UTXOs locked under `C_{e−1}` (`C_wlist` for `e = 1`) whose owners have signed the refresh pair and that no earlier checkpoint refreshed ([collateral refresh](../lifecycle.md#collateral-refresh)). It also exits the collateral UTXOs, locked under its configuration or the previous one, whose owners have signed a [cooperative exit](../lifecycle.md#cooperative-exit). `p` is 0 when there is none, and in epoch 0.
2. Present when the previous checkpoint has a change output, which is locked under an earlier configuration in a rotation checkpoint and under the checkpoint's configuration in a regular one. Checkpoint number 0 has no previous change.
3. In a rotation checkpoint whose configuration's multisig differs from the previous configuration's, and in every rotation checkpoint of epoch 1, all fund UTXOs of the earlier configurations, which hold the subnet's funds when the epoch begins. In every other checkpoint, only those that arrived late or that an earlier checkpoint left out.

### Outputs

| Index | Count | Value | scriptPubKey |
|---|---|---|---|
| 0 | 1 | 0, or in the kill checkpoint the remainder, which this output burns | OP_RETURN with the 77 bytes of the checkpoint data |
| 1 … p | p (note 1) | the value of the collateral UTXO at the same input index | for a refresh pair, the [collateral script](../encoding.md#collateral-script) of that collateral UTXO's `pk`, `pk_eots` and `T`, and for a cooperative exit, the [unbonding script](../encoding.md#unbonding-script) of its `pk` and `pk_eots`. Both name the checkpoint's configuration |
| p + 1 … p + W | W | the withdrawal's amount | the withdrawal's Bitcoin L1 address |
| p + W + 1 | 1 if the checkpoint has batch-transfer data (a transfer, an ERC20 record or a slash pre-signature), otherwise 0 | `max(110·r, 330) + fee_r(w)`, where `w` is the weight of the batch-transfer transaction | the commitment to the batch-transfer data |
| next B | B, one per transfer batch, in ascending order of the destination's `txid20` | the sum of the transfers of the batch | `MS` of the destination's current configuration, or of an earlier one within its [delayed-arrival window](#fund-utxos) |
| last | 1, except 0 in the kill checkpoint | the remainder, at least `min_deposit` | change: `MS` of the checkpoint's configuration |

The remainder is the value of the inputs minus the other outputs and the fee.

Each collateral refresh or cooperative exit is a pair: input `i` and output `i`, for `1 ≤ i ≤ p`. The owner signs input `i` with `SIGHASH_SINGLE|ANYONECANPAY` (hash type `0x83`), which covers only input `i` and output `i`, so the owner's signature stays valid whatever else the checkpoint holds.

The provider that builds the checkpoint, the batch-transfer transaction that spends its commitment output and the monitor that parses it must compute this output list with the same function.

### OP_RETURN data

Output 0 is an [OP_RETURN output](../encoding.md#op_return-output) whose data is these 77 bytes (this layout **unimplemented**: the code keeps a 78-byte layout with a count of the unstake outputs of the [multisig join](join.md#multisig-join-stake-and-unstake)):

| Offset (bytes) | Size (bytes) | Field | Encoding |
|---|---|---|---|
| 0 | 6 | tag | ASCII `IPCCPT` |
| 6 | 20 | subnet id | `txid20` |
| 26 | 32 | `checkpoint_hash` | the subnet block hash |
| 58 | 8 | `checkpoint_height` | `u64`, little-endian: the subnet block height |
| 66 | 1 | W | `u8`, the number of withdrawal outputs |
| 67 | 1 | B | `u8`, the number of transfer batches, one per destination subnet |
| 68 | 8 | `last_change_number` | `u64`, little-endian: the [change number](../lifecycle.md#configuration-updates) of the last configuration update that the subnet applied when it created the checkpoint, 0 if it applied none. A rotation checkpoint of epoch `e` may carry 0 or an older change number, because the subnet applies the configuration updates of `C_e` once its parent finality reaches them, possibly in a later regular checkpoint ([applying configuration updates in the subnet](../lifecycle.md#applying-configuration-updates-in-the-subnet)) |
| 76 | 1 | flags | bit `0x04` for a rotation checkpoint, bit `0x02` for the checkpoint that records an accepted kill proposal ([the end of a subnet](../lifecycle.md#the-end-of-a-subnet)) (bit `0x02` **unimplemented**, with the kill procedure), bit `0x01` for the kill checkpoint, every other bit 0 |

## Fund UTXOs

The fund UTXOs of a configuration are the outputs locked under its multisig that the monitor accepted: deposit and fee top-up transactions, credited incoming transfers, the change of the previous checkpoint, and output 0 of a processed batch-transfer transaction. The fund UTXOs at Bitcoin height `H` are the outputs that the monitor accepted at a height `≤ H` and that no transaction spent at a height `≤ H` ([state at a Bitcoin height](../lifecycle.md#state-kept-by-the-monitor)). A Bitcoin block above `H` does not change them. No wallet of a Bitcoin L1 node defines the fund UTXOs: a wallet also sees payments that the monitor did not accept.

**Delayed arrivals.** The subnet accepts delayed arrivals for half an epoch (the `K/2` window **unimplemented**: the code accepts the multisig of the previous configuration instead). A deposit transaction, fee top-up transaction or incoming transfer that pays the multisig of the current configuration is a fund UTXO. One that pays the multisig of an earlier configuration `C_e` (`e ≥ 1`) or `C_wlist` is a fund UTXO if its Bitcoin block height is at most `H_e + K/2`, where `H_e` is the cutoff that ends epoch `e` (`H_0` for `C_wlist`) and `e` is the latest epoch whose configuration has that multisig. The next checkpoint spends it into the current configuration.

**Fee reserve** (fee reserve and fee top-up transactions **unimplemented**). The BTC of the fund UTXOs is the users' funds, which back the BTC minted on the subnet, and the fee reserve, which fee top-up transactions supply ([fee reserve](../lifecycle.md#fee-reserve)) and which alone pays for checkpoints. The monitor keeps each subnet's fee reserve as a balance: each credited fee top-up transaction and each batch-transfer output 0 that pays `MS` of its checkpoint's configuration adds its value, and each processed checkpoint subtracts its cost. A checkpoint's *cost* is the value of its fund inputs minus its withdrawal outputs, transfer outputs, change and, in the kill checkpoint, the burned value. It equals the checkpoint's fee plus its commitment output. A checkpoint's cost must be at most the fee reserve before it.

## Checkpoints of epoch 0

The checkpoints before the rotation checkpoint of epoch 1 are regular checkpoints of `C_wlist` ([epoch 0](../lifecycle.md#epoch-0)). Their Bitcoin signatures come from `C_wlist`, their checkpoint signatures from `C_gen`. They spend fund UTXOs of `C_wlist`: deposit and fee top-up transactions and the previous change. They pay their change to `MS(C_wlist)`, carry `last_change_number` 0 and no rotation flag, and refresh and exit no collateral UTXO.

## The kill checkpoint

When the checkpoint that recorded an accepted kill proposal belongs to epoch `e`, the rotation checkpoint of epoch `e + kill_delay_period + 1` is the kill checkpoint ([the end of a subnet](../lifecycle.md#the-end-of-a-subnet)). Its flags have the bits `0x04` and `0x01`. It spends every fund UTXO of the subnet and exits the collateral UTXOs whose owners have signed a cooperative exit, as many as a standard transaction holds after the fund UTXOs. Its output 0 burns the remainder, and it has no change. The owner of any other collateral UTXO spends it through the unilateral-exit leaf once it matures. The subnet creates no further checkpoint.

## Creating the transaction

The subnet decides the content of each checkpoint, its *checkpoint data*: the subnet block hash and height, the withdrawals, the outgoing transfers, the ERC20 records, `last_change_number`, and the slash pre-signatures that the checkpoint carries. The subnet must never create a checkpoint or batch-transfer transaction that is not standard, so that Bitcoin L1 nodes relay both. A checkpoint carries at most 255 withdrawals and 255 destination subnets, and at most as many transfers and ERC20 records, with token names and symbols of [bounded length](../erc20.md#registration), as keep the largest batch-transfer transaction standard. The subnet keeps the rest for the next checkpoint (these limits **unimplemented**). It accepts a withdrawal only if its value is a whole number of satoshis and at least 546 sat, the largest dust limit of any address type. It accepts a native transfer only if its value is a whole number of satoshis and at least 330 sat, the dust limit of the P2TR output that pays the destination's multisig. It does not check the Bitcoin L1 address: that is the user's responsibility.

1. Every validator's provider builds the checkpoint of subnet height `h`, with its batch-transfer transaction, from the checkpoint data and from its monitor's state at `P_h` ([parent finality](../lifecycle.md#applying-configuration-updates-in-the-subnet)): the fund UTXOs, the configurations, the epoch, the latest rotation checkpoint, the status, the configuration updates that no recorded checkpoint has applied, the collateral UTXOs, the slash pre-signatures, the multisigs of the destination subnets, the token registrations and balances, and the fee reserve, all as they were at Bitcoin height `P_h` ([state at a Bitcoin height](../lifecycle.md#state-kept-by-the-monitor)). Its fee rate is `r_h` ([fee rate](../encoding.md#fee-rate)). A provider whose monitor has not processed `P_h` refuses to build it, with the error for a Bitcoin height that its monitor has not processed. Fendermint asks again at every later subnet height that is a multiple of `bottomup_check_period`, while the validator's signature of the checkpoint is missing. Every provider builds the identical checkpoint (**unimplemented**: except for the epoch, the rotation flag and the configurations of the inputs and the change, which it decides from `P_h` and the previous checkpoint's `P_{h'}`, the provider takes its monitor's latest state, such as the status and the kill decision, the configuration updates that a rotation checkpoint pays and the multisigs of the destination subnets, the fund UTXOs from a wallet of its Bitcoin L1 node and the fee rate from that node's estimate).
2. The provider leaves out every entry of the checkpoint data that the monitor would reject or that would make the checkpoint or its batch-transfer transaction invalid, as far as the checkpoint data and the monitor's state at `P_h` show (**unimplemented**: the provider keeps the ERC20 records that the monitor would reject). For example, it leaves out a withdrawal whose address is not a Bitcoin L1 address of the network. Every provider leaves out the same entries. An entry left out is lost to its owner.
3. The checkpoint must satisfy every monitor rule below. Its pairs are in the order in which the subnet recorded the owners' signatures, and a collateral UTXO is in at most one pair: the first request recorded for it counts. It pays the longest prefix (**unimplemented**), in subnet order, of the withdrawals and then of the individual transfers that its inputs cover after the fee, within the fee reserve and within the size of a standard transaction for both the checkpoint and its batch-transfer transaction. The entries that the provider leaves out (step 2) are never paid: the prefix holds only the other entries. It groups the paid transfers into one batch per destination subnet. A later checkpoint pays what it leaves out. The provider computes the fee at rate `r_h` for the largest witness, in which every key of each input's configuration signs. When the fee reserve cannot pay for a checkpoint, the subnet creates none until fee top-up transactions arrive (fee reserve and fee top-up transactions **unimplemented**). Every withdrawal and every transfer is at least the dust limit of its output.
4. Fee raising (**unimplemented**). A checkpoint that spends the change output of a previous checkpoint that the monitor has not recorded at `P_h` pays from the fee reserve, besides its own fee at rate `r_h`, the fee that this previous checkpoint and every earlier one not recorded at `P_h` lack to pay rate `r_h` (child pays for parent). No checkpoint is replaced, and no relayer pays a fee.
5. The provider adds slash pre-signatures to the batch-transfer data as [slash pre-signatures](../slashing.md#slash-pre-signatures) describes. It signs every input with the validator key once the checkpoint is final ([protocol consumers](../slashing.md#protocol-consumers)) and the subnet holds slash pre-signatures for every collateral UTXO and unbonding output that the checkpoint creates ([slashing](../slashing.md#after-activation)).
6. Each validator posts its Bitcoin signatures to the subnet, without a key: the subnet stores the signatures only. A relayer reads the checkpoint and its Bitcoin signatures from the subnet and has its provider combine them. The provider places each signature in the key list of the input it signs, at the key of that input's configuration for which it verifies, and drops a signature that verifies for no key of the input's leaf. The keys come from the configuration that locks or names each input, also after a rotation, so the relayer needs no validator set. Once the signatures of every input reach the threshold of the configuration that locks it, the relayer submits the checkpoint and, once the checkpoint counts as submitted, its batch-transfer transaction, each on its own. A transaction that the Bitcoin L1 node already holds, in its mempool or in a Bitcoin block, counts as submitted. The relayer submits both again until the monitor has recorded both, also the batch-transfer transaction of a checkpoint below the latest recorded checkpoint. For the kill checkpoint, it passes `maxburnamount` (in BTC) of at least the burned value (**unimplemented**).

## Verifying the transaction

1. A monitor finds the checkpoint by output 0: an OP_RETURN with 77 data bytes starting with `IPCCPT`, naming a subnet.
2. A transaction that spends no fund UTXO of that subnet is not a checkpoint of the subnet. The monitor ignores a checkpoint of a subnet that has not bootstrapped. Every input must be a fund UTXO or an accepted collateral UTXO of the subnet (input check **unimplemented**, as is the check of the first sentence). The inputs that spend collateral UTXOs must be inputs 1 … p, for some `p ≥ 0`, which gives `p`.
3. The outputs must follow the format above, with `p` from the inputs and `W` and `B` from the OP_RETURN data. The change of a regular checkpoint, like that of a rotation checkpoint, must pay `MS` of the checkpoint's configuration. The monitor does not check the scriptPubKey of a transfer output: a configuration change of a destination subnet never makes it reject the checkpoint ([batch-transfer transaction](batch-transfer.md#verifying-the-transaction)). The monitor checks the commitment output's value, which depends on the builder's fee rate, only against the dust limit of 330 sat. For `1 ≤ i ≤ p`, output `i` has the value of input `i` and names the checkpoint's configuration, with the collateral script of the same keys and timeout for a refresh pair, or the unbonding script of the same keys for a cooperative exit. The checkpoint's cost is at most the fee reserve (fee reserve **unimplemented**). The monitor rejects a checkpoint that breaks any rule as a whole: no part of it takes effect.
4. Height order. The monitor records a checkpoint whose `checkpoint_height` is greater than that of the last recorded one, and ignores one with a lower height: it records no checkpoint for it. It processes one with an equal height (equal height **unimplemented**, with collateral refresh), with every state change of rule 7 and of its batch-transfer transaction, but gives it no checkpoint number. It keeps a record of that transaction (txid, flags, Bitcoin height), to which its batch-transfer transaction attaches, and the last recorded checkpoint stays.
5. Flags. A checkpoint with the bit `0x04` is the rotation checkpoint of the monitor's current epoch `e`, whatever its `last_change_number`. The monitor rejects it in epoch 0 and once it has recorded the rotation checkpoint of epoch `e`. It gives that checkpoint and the later ones up to the next rotation checkpoint the configuration `C_e`. The bit `0x01` must be set exactly in the kill checkpoint, and the bit `0x02` only while the subnet is active. Every other bit is 0.
6. Change number. A `last_change_number` other than 0 must be the change number of a configuration update that the monitor has released.
7. State changes. The monitor records the checkpoint (number = previous + 1, starting at 0) with its Bitcoin height and txid, and every configuration update up to a non-zero `last_change_number` as applied by the subnet. It removes the spent fund UTXOs and adds the change as a fund UTXO of the checkpoint's configuration. It subtracts the checkpoint's cost from the fee reserve. It records each refreshed collateral UTXO under its new outpoint and each unbonding output that the checkpoint creates. It marks the subnet to be killed at a checkpoint with the bit `0x02`, and killed at the kill checkpoint.
8. The monitor cannot check the withdrawal outputs against the subnet's state and relies on the configurations that provide its Bitcoin signatures ([honest validators](../lifecycle.md#assumptions)). It credits the transfer outputs when it processes the batch-transfer transaction.

## Future work

Every checkpoint has at most one reveal transaction. Checkpoints may need to carry more data than one standard transaction holds: slash pre-signatures beyond the [limit of one checkpoint](../slashing.md#slash-pre-signatures), or more transfers than one batch-transfer transaction holds, which otherwise wait for later checkpoints. Several reveal transactions per checkpoint solve this: the checkpoint carries one commitment output per reveal transaction, and the monitor applies the checkpoint's data once it has processed all of them. Deleting slash pre-signatures from the subnet is future work too.
