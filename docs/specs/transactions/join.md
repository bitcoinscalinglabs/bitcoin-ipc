# Join

A validator joins a subnet with a collateral in its own output under the [collateral script](../encoding.md#collateral-script). Only the validator can spend it, through the unilateral-exit leaf after its timeout `T`, and the [slash transaction](slash.md) burns it if the validator equivocates. The code calls this transaction join-ue (message tag `IPCJUE`).

## Transaction format

A [commit-reveal pair](../encoding.md#commit-reveal-pair) whose commit transaction carries the collateral UTXO and has only these outputs:

| Output | Value | scriptPubKey |
|---|---|---|
| 0 | the reveal transaction's output plus its fee | commitment to `D` |
| 1 | the collateral UTXO | collateral script of `pk`, `pk_eots`, `T` and the named configuration `C` |
| 2 | wallet change | optional |

The named configuration `C` is `C_wlist` before activation. After activation it is the current or the previous configuration when the validator creates the join transaction: a join transaction may name the previous configuration for a whole epoch. The reveal transaction pays its output to an address of the validator's wallet.

Data `D`:

| Field | Encoding | Meaning |
|---|---|---|
| tag | ASCII `IPCJUE` (6 bytes) | |
| `subnet_id` | subnet id | the subnet to join |
| `ip` | socket address | the validator's network address |
| `backup_address` | Bitcoin address | where the exit transaction pays the collateral |
| `pubkey` | x-only key | the validator key `pk` (consensus key and Bitcoin key) |
| `timeout` | `u32` | `T`, a Bitcoin block height |
| `pk_eots` | x-only key | the [EOTS](../encoding.md#notation) key used for slashing |
| `nonce_commitment` | `(start: u64, count: u32, root: 32 bytes)` | the [EOTS nonce commitment](../encoding.md#eots-nonce-commitment) of `pk_eots` for subnet heights `start ≤ h < start + count` |
| `nonce_commitment_signature` | 64 bytes | BIP340 signature under `pk_eots` on `tagged_sha256("IPCJUE/nonce_commitment", every preceding byte)` |
| `signature` | 64 bytes | BIP340 signature under `pk` on `tagged_sha256("IPCJUE/signature", every preceding byte)` |

The fields from `subnet_id` to `nonce_commitment_signature` are postcard-encoded as one tuple, followed by the raw 64-byte `signature`. [Encoding](../encoding.md#notation) defines `tagged_sha256`.

## Creating the transaction

The validator calls its provider's `joinsubnet` with `epochs`, the number `n` of epochs for which the collateral UTXO seats it, with `min_timeout ≤ n ≤ max_timeout`. The provider follows [creating a transaction](../lifecycle.md#creating-a-transaction). It refuses the join, before any transaction, when it holds no validator key or no EOTS key for the subnet ([keys of the provider](../modules.md#keys-of-the-provider)), when `pk` is not that key, when an accepted join transaction of the subnet carries that key, when the subnet takes no join of the key (rule 3), when `n` or `T` breaks rule 2.6, when the total power would exceed `MAX_TOTAL_POWER`, or when an accepted join transaction carries its EOTS key. It keeps no record of the transactions it sends: a second join while one is pending is the monitor's to reject. Otherwise the provider:

1. Sets `T = H_0 + (e + n + 3) · K`, the last Bitcoin block of epoch `e + n + 3`, where `e` is the epoch at `tip + 1`. Before activation, `e = 0` and the next Bitcoin block height takes the place of `H_0`: `T = tip + 1 + (n + 3) · K`, with `tip` the node's tip. `T` satisfies rule 2.6 if the join transaction is included in epoch `e` after activation, or at a Bitcoin height `≤ min(tip + K, H_0)` before activation. The collateral UTXO then seats the validator in at most `n` configurations, `C_{e+1}` to `C_{e+n}`. If the join transaction is included later, the collateral UTXO seats the validator in fewer configurations, and the monitor refuses the join transaction when `n = min_timeout`. After activation, when `tip + 1 > H_e − 5`, one of the last 5 Bitcoin blocks of epoch `e`, with `H_e` the cutoff that ends epoch `e`, the provider refuses the join unless the request carries the validator's confirmation ([confirmation](../ipc-cli.md#common-behaviour)). Its error says that the join transaction may be included after the cutoff (**unimplemented**).
2. Uses its validator key of the subnet as `pk`, because the message carries its signature, and sets `pk_eots` and the EOTS nonce commitment from the subnet's EOTS key and nonce seed ([EOTS key](../slashing.md#eots-key-and-eots-nonce-commitments)).
3. Builds the commit and reveal transactions with its wallet, checks them against the monitor's rules below at the next Bitcoin block height and with the node's mempool, and sends them together.

The validator's subnet address needs an account on the subnet to broadcast its checkpoint signatures, Bitcoin signatures and slash pre-signatures, which cost no fee. It has one as a member of `C_wlist`, or gets one from a [deposit transaction](deposit.md) to that address. The subnet credits a deposit transaction once its parent finality reaches the Bitcoin block that includes it.

## Verifying the transaction

1. A monitor finds the message in a reveal transaction: an input, at any index, whose executed leaf holds data that starts with `IPCJUE`. It processes every such input of a transaction, in input order, as a separate join transaction.
2. The monitor reads the commit transaction spent by that input, in the same Bitcoin block or an earlier one, and requires, in order:
   1. The input spends output 0 of the commit transaction, a P2TR output, through a single leaf that is exactly the data leaf script of the message.
   2. The message decodes, `signature` verifies under `pubkey`, `nonce_commitment_signature` verifies under `pk_eots`, `pk_eots ≠ pubkey`, and the EOTS nonce commitment has `start ≥ 1` and `count ≥ 1`.
   3. The commit transaction has 2 or 3 outputs.
   4. Output 1 is locked under the collateral script of the message's `pubkey`, `pk_eots` and `T`, naming the configuration required above.
   5. Output 1 is unspent at the reveal transaction: neither another input of the reveal transaction nor a transaction before it spends it. The transactions before it are those before it in its Bitcoin block and those in the Bitcoin blocks from the commit transaction's on. The value of the collateral UTXO is `> 0`, the backup address is valid for the network, and `T < 500,000,000`.
   6. `H + 1 < T`, with `H` the height of the Bitcoin block that includes the join transaction, and the epoch `E_T = ⌈(T − H_0) / K⌉` that contains `T` satisfies `e + min_timeout + 3 ≤ E_T ≤ e + max_timeout + 3`, where `e` is the current epoch ([epochs](../lifecycle.md#epochs)). Before activation, `e = 0` and `H` takes the place of `H_0`.
   7. No earlier accepted join transaction carries `pk_eots`, and no earlier accepted join transaction of the subnet carries `pubkey`: a validator key joins a subnet at most once, and adds collateral with a [stake transaction](stake.md).
3. Then:
   - The subnet exists. Before activation, the key is in the whitelist. After activation, the subnet's status is active or to be killed.
   - The value of the collateral UTXO is `≥ min_validator_stake`.
   - The monitor checks the join transaction against the [next configuration as filled so far](../lifecycle.md#epochs): the validators that hold a *collateral UTXO that counts*, a collateral UTXO of the subnet that is unspent and has a timeout `> H_{e+3}`, whatever configuration it names. Before activation, `H_{e+3}` is computed with `H` in place of `H_0`.
     - The validator limit (**unimplemented**): if `pk` holds no collateral UTXO that counts, fewer than `active_validators_limit` validators hold one.
     - The total power: with the new collateral UTXO, the validators that hold a collateral UTXO that counts have a total power `≤ MAX_TOTAL_POWER` ([power and thresholds](../lifecycle.md#power-and-thresholds)).
4. The monitor rejects a join transaction that fails any rule: it changes no subnet state and stores nothing for it. The collateral output stays locked under its script, and its owner spends it through the unilateral-exit leaf after `T`, with a transaction it builds by hand.
5. State changes of an accepted join transaction:
   - The monitor records the collateral UTXO (outpoint = output 1 of the commit transaction, value, `T`, key, backup address, join txid = txid of the reveal transaction).
   - Before bootstrap, it adds the join transaction to the accepted join transactions of the genesis info. The `boot_validators`-th one bootstraps the subnet ([C_gen](../lifecycle.md#computing-configuration-c_gen)).
   - The collateral UTXO seats the validator in the configurations computed at later cutoffs that it qualifies for.
6. The validators of the named configuration pre-sign the slash transaction of the new collateral UTXO, and a later checkpoint carries the slash pre-signatures ([slashing](../slashing.md#slash-pre-signatures)).

The message does not bind the transaction that funds the collateral UTXO: anyone can copy a join transaction's data into another commit-reveal pair whose output 1 has the same collateral script. The monitor accepts whichever it processes first and rejects the other by rule 2.7. Only `pk` can spend the accepted collateral UTXO, so the copier gains nothing.

The collateral UTXO stops seating the validator before it matures. From Bitcoin block `T + 1` on, the validator spends it with the [exit transaction](exit.md).


## Multisig join, stake and unstake

A subnet also supports three transactions of the code that this specification does not give in detail: the multisig join (`IPCJOI`), which pays the validator's collateral to the multisig of a configuration instead of a collateral UTXO of its own, the stake (`IPCSTK`), which adds to that collateral, and the unstake (`IPCUST`), which a later checkpoint pays out. The monitor accepts multisig joins. `ipc-cli` submits the join transaction above by default. A validator that joined with a multisig join has no EOTS key and casts no EOTS vote, so in a `C_gen` with members of both kinds, the members that joined with the join transaction must hold more than 2/3 of the power. The code's kill transaction (`IPCKIL`) is not one of them: a subnet ends with the [kill procedure](../lifecycle.md#the-end-of-a-subnet).

The code still has to fix these defects:

- The multisig join and the stake carry no signature of the validator, and the keys of `whitelist` are public, so anyone can submit one that names a validator's key. Such a multisig join registers the key, and the monitor then rejects that validator's join transaction as a second join of the key.
- The signature of the unstake covers the txid of input 0 but not its vout, so one signature authorizes several spends.
- A member of `C_gen` that joined with a multisig join has power 1 in `C_gen` and, in the code, the power of its collateral in `C_1`. This specification does not define its power in `C_1`.
- When every member of `C_gen` joined with a multisig join, `H_0` is `H_boot`, which is also the Bitcoin height of Fendermint's genesis. The first parent finality commit reads from the next Bitcoin height on, so the subnet never stores the configuration updates of `C_1`, and the provider refuses every checkpoint because its last change number is 0.
- A rotation checkpoint pays every unstake (`Withdraw` configuration update) that no recorded checkpoint has applied yet, also one that an earlier checkpoint already paid.
