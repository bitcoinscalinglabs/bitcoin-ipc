# ipc-cli with a Bitcoin parent

The `ipc-cli` commands for subnets whose parent is Bitcoin L1. Commands that act on Bitcoin L1 or read the monitor's state go through the provider named in the parent's entry of the configuration. The other commands go to the subnet's EVM endpoint.

## Common behaviour

- **Configuration.** `ipc-cli` reads `~/.ipc/config.toml`, or the file given with `--config-path`. The entry of the parent subnet names its provider (URL and bearer token).
- **Default key.** An optional `--from` or `--to` defaults to the default key of the EVM keystore.
- **Bitcoin L1 transactions.** The provider funds and signs them with its wallet, and with its validator key of the subnet for a validator ([keys of the provider](modules.md#keys-of-the-provider)), except the exit transaction: the provider signs it with the validator key only, and its inputs pay the fee. A command that submits a transaction paid by the wallet or an exit transaction takes an optional `--fee-rate <sat/vB>`, which sets the transaction's [fee rate](encoding.md#fee-rate), and an optional `--yes`, which gives the confirmation below in advance (`--fee-rate` and `--yes` **unimplemented**).
- **Confirmation.** When the provider refuses a transaction for a [high fee](encoding.md#fee-rate) or a [join near the cutoff](transactions/join.md#creating-the-transaction), `ipc-cli` shows the error and asks `Send anyway? [y/N]`. On yes, it sends the request again with the confirmation and the fee rate of the error. Otherwise the command ends with the error. With `--yes`, the first request carries the confirmation. Without a terminal and without `--yes`, the command ends with the error. `ipc-cli` never refuses a transaction for its fee on its own (**unimplemented**).
- **Heights.** "submitted at height `<n>`" gives the last Bitcoin block that the monitor has processed at submission, not the Bitcoin block that includes the transaction.
- **Output.** Lines go to stdout. A line marked "logs" is a log line, with timestamp and level, shown at log level `info`.
- **Errors.** Any error ends the command with exit code 1 and `main process failed: <error>`. A subnet missing from the configuration gives `subnet not found: <id>; known subnets: [<ids>]`. A provider error gives `JSON-RPC error: code=<code>, message=<message>, details=<details>`. While the provider refuses a command that submits a Bitcoin L1 transaction, other than the checkpoint relayer, because its monitor has not processed the Bitcoin block at `tip − CONFIRMATIONS − 1` ([creating a transaction](lifecycle.md#creating-a-transaction)), `ipc-cli` sends the request again once a second, until 30 seconds after the first request.

## Commands that configure the provider

### Import a validator key

```
ipc-cli wallet import --wallet-type btc --subnet <id> --path <key file>
```

- Parameters: `--path` is the file of the validator's secret key for the subnet, 64 hex characters.
- Action: passes the absolute path of the key file to the running provider for the subnet ([keys of the provider](modules.md#keys-of-the-provider)). The provider reads and checks the file, stores the key for the subnet durably in its key directory and signs for the subnet at once, without a restart. A second import for the same subnet replaces its key. A missing or unreadable file, or one that holds no valid secret key, gives an error and leaves the provider as it was. Two providers must not share a key directory.

### Import an EOTS key

```
ipc-cli wallet import --wallet-type eots --subnet <id> --path <key file> --nonce-seed-path <seed file>
```

- Parameters: `--path` is the file of the EOTS secret key and `--nonce-seed-path` the file of the nonce seed, both written by [generate an EOTS key](#generate-an-eots-key).
- Action: passes the absolute paths of both files to the running provider for the subnet ([keys of the provider](modules.md#keys-of-the-provider)). The provider reads and checks the files, and stores the EOTS key and the nonce seed for the subnet durably in its key directory. It refuses the import when it holds an EOTS key for the subnet. A missing or unreadable file, a file without 64 hex characters, or a key file that holds no valid secret key gives an error and leaves the provider as it was.

## Commands that act on Bitcoin L1

### Create a subnet

```
ipc-cli subnet create --parent <prefix> --min-validators <n> --bottomup-check-period <n> [--active-validators-limit <n>] btc --min-validator-stake <sats> --power-unit-exponent <p> [--min-cross-msg-fee <sats>] --validator-whitelist <keys> --epoch-length <n> --min-timeout <n> --max-timeout <n> --min-deposit <sats> --fee-reserve <sats> --kill-vote-period <n> --kill-delay-period <n> [--fee-rate <sat/vB>] [--yes]
```

- Parameters: `--parent` is the prefix of the Bitcoin L1 network ([network parameters](lifecycle.md#network-parameters)). `--validator-whitelist` is a comma-separated list of x-only keys in hex. `--epoch-length` sets `K`, and `--fee-reserve` sets `Q` (`--fee-reserve` **unimplemented**). Every other flag sets the [subnet parameter](lifecycle.md#subnet-parameters) of the same name. Defaults: `--active-validators-limit` 100, `--min-cross-msg-fee` 1.
- Action: submits a [create transaction](transactions/create-subnet.md), whose reveal transaction pays a new address of the provider's wallet.
- Returns: logs `created subnet with id: <subnet id>`.

### Join

```
ipc-cli subnet join-ue [--from <address>] --subnet <id> --collateral <sats> --ip <ip:port> --backup-address <address> --epochs <n> [--eots-nonce-start <height>] [--eots-nonce-count <n>] [--fee-rate <sat/vB>] [--yes]
```

- Parameters: `--from` is the validator's EVM key, whose x-only key is `pk` and must be the provider's validator key of the subnet. `--ip` is the validator's network address. `--backup-address` is the Bitcoin L1 address to which the exit transaction pays the collateral. `--epochs` is the number of epochs for which the collateral UTXO seats the validator, from `min_timeout` to `max_timeout`. `--eots-nonce-start` and `--eots-nonce-count` are the `start` and `count` of the [EOTS nonce commitment](encoding.md#eots-nonce-commitment), 1 and 100,000 by default.
- Action: submits a [join transaction](transactions/join.md) that names the current configuration, with the timeout `T` set from `--epochs`. The provider does not wait for its monitor. It refuses the join, without any transaction, when a check of [creating the transaction](transactions/join.md#creating-the-transaction) fails, for example when it holds no [EOTS key](slashing.md#eots-key-and-eots-nonce-commitments) for the subnet, when its validator key or its EOTS key joined before, or when the total power would exceed its maximum. When `tip + 1` is one of the last 5 Bitcoin blocks of its epoch, `ipc-cli` asks for the [confirmation](#common-behaviour): the join transaction may be included after the cutoff, and then seats the validator in one configuration fewer, or is refused when `--epochs` is `min_timeout`, and its collateral stays locked until `T` (**unimplemented**).
- Returns: `join-ue transaction submitted at height: <n>`.

### Multisig join, stake and unstake

```
ipc-cli subnet join [--from <address>] --subnet <id> btc --collateral <sats> --ip <ip:port> --backup-address <address> [--fee-rate <sat/vB>] [--yes]
ipc-cli subnet stake --subnet <id> btc [--validator-address <address>] --collateral <sats> [--fee-rate <sat/vB>] [--yes]
ipc-cli subnet unstake --subnet <id> btc --collateral <sats>
```

- Action: submits a [multisig join, stake or unstake](transactions/join.md#multisig-join-stake-and-unstake). The multisig join and the stake pay `--collateral` to the subnet's multisig, and the unstake withdraws it.
- Returns: for the join, `join transaction submitted at height: <n>`.

### Stake

```
ipc-cli subnet stake-ue [--from <address>] --subnet <id> --collateral <sats> --epochs <n> [--renew <txid:vout>] [--fee-rate <sat/vB>] [--yes]
```

- Parameters: `--epochs` as for the join. `--renew` is a matured collateral UTXO of the validator that the stake transaction spends.
- Action: submits a [stake transaction](transactions/stake.md) (command **unimplemented**).
- Returns: `stake transaction submitted at height: <n>`.

### Exit with the matured collateral UTXOs

```
ipc-cli subnet unstake-ue --subnet <id> [--fee-rate <sat/vB>] [--yes]
```

- Action: submits an [exit transaction](transactions/exit.md).
- Returns: `unstake-ue transaction submitted: txid <txid>; <amount> sats of collateral spent, paid minus the fee to <address>`.

### Refresh collateral UTXOs

```
ipc-cli subnet refresh --subnet <id> [--collateral <txid:vout>]
```

- Action: signs with the validator key and `SIGHASH_SINGLE|ANYONECANPAY` the refresh pair, for the current configuration, of the given collateral UTXO, or of every unspent collateral UTXO of the validator in the subnet that is locked under the previous configuration. The signatures go to the subnet, and a later checkpoint of the epoch carries the refresh pairs ([collateral refresh](lifecycle.md#collateral-refresh)) (command **unimplemented**).
- Returns: the collateral UTXOs whose refresh pairs were signed.

### Leave the subnet before the timeout

```
ipc-cli subnet leave --subnet <id> [--collateral <txid:vout>]
```

- Action: signs with the validator key and `SIGHASH_SINGLE|ANYONECANPAY` the cooperative-exit pair, for the current configuration, of the given collateral UTXO, or of every unspent collateral UTXO of the validator in the subnet. The signatures go to the subnet, and a later checkpoint carries the exits ([cooperative exit](lifecycle.md#cooperative-exit)) (command **unimplemented**).
- Returns: the collateral UTXOs whose exits were signed.

### Vote to kill the subnet

```
ipc-cli subnet kill --subnet <id> btc
```

- Action: posts on the subnet the validator's kill vote, or a kill proposal if none is open, signed with the validator key ([the end of a subnet](lifecycle.md#the-end-of-a-subnet)). No Bitcoin L1 transaction (vote on the subnet **unimplemented**).
- Returns: nothing.

### Deposit into the subnet

```
ipc-cli cross-msg fund --subnet <id> btc [--to <address>] [--fee-rate <sat/vB>] [--yes] <sats>
```

- Parameters: `--to` is the EVM address to credit.
- Action: submits a [deposit transaction](transactions/deposit.md) to the multisig of the current configuration.
- Returns: `fund transaction submitted at height: <n>`.

### Top up the fee reserve

```
ipc-cli cross-msg fee-top-up --subnet <id> btc --validator <key> [--fee-rate <sat/vB>] [--yes] <sats>
```

- Parameters: `--validator` is the x-only key, in hex, of the validator that the fee top-up pays for. Anyone may pay for a validator.
- Action: submits a fee top-up transaction ([deposit](transactions/deposit.md)) that names the validator (command **unimplemented**). A validator's provider also pays the validator's share of the [fee reserve](lifecycle.md#fee-reserve) on its own.
- Returns: `fee top-up submitted at height: <n>`.

### Run the checkpoint relayer

```
ipc-cli checkpoint relayer --subnet <id> [--checkpoint-interval-sec <s>] [--finalization-blocks <n>] [--max-parallelism <n>] [--metrics-address <ip:port>]
```

- Parameters: defaults `--checkpoint-interval-sec` 15, `--finalization-blocks` 0, `--max-parallelism` 4. Metrics are served only with `--metrics-address`.
- Action: every interval, reads the [checkpoints](transactions/checkpoint.md) and their Bitcoin signatures from the subnet, has its provider combine them, and, once the signatures reach the threshold, submits each checkpoint and then its batch-transfer transaction, again until the monitor has recorded both ([creating the checkpoint](transactions/checkpoint.md#creating-the-transaction)). Every validator runs it.
- Returns: runs until stopped. Logs `checkpoint submitted on btc at height: <n>` for each checkpoint and `cannot submit checkpoint due to: <error>` on a failure. It logs at level info a submitted transaction, a transaction that the Bitcoin L1 node already holds, and a wait for signatures, finality, the fee reserve or the next checkpoint. It logs at level error an RPC failure, an invalid transaction, and an input that another transaction spent, with the txid of that transaction (**unimplemented**: the info level for a wait for the fee reserve and for the next checkpoint, and the txid of a spending transaction that the Bitcoin L1 node's mempool does not hold, for which the relayer logs the spent input).

## Queries of the monitor's state

### List the subnets

```
ipc-cli subnet list --parent <prefix>
```

- Returns: one line `<subnet id>: <status>, created at <Bitcoin height>` per subnet that the monitor has recorded, in the order of their create transactions, with a [subnet status](lifecycle.md#subnet-status) value. No subnet: no line (command **unimplemented**).

### List the validators

```
ipc-cli subnet list-validators --subnet <id>
```

- Returns: one line per member of the current configuration, then per validator with an accepted join transaction that the current configuration does not seat yet: `<f410 address>: ValidatorInfo(staking: ValidatorStaking(confirmed_collateral: <BTC>, total_collateral: <BTC>, metadata: 0x), is_active: <bool>, is_waiting: <bool>)`, amounts in BTC. Before bootstrap it fails with `Subnet <id> not found.`

### Show the genesis epoch

```
ipc-cli subnet genesis-epoch --subnet <id>
```

- Returns: `genesis epoch: <H_boot>`. Before bootstrap it fails with `Invalid bootstrap_block_height`.

### List the top-down messages

```
ipc-cli cross-msg list-topdown-msgs --subnet <id> --from <height> --to <height>
```

- Parameters: `--from` and `--to` are Bitcoin L1 heights.
- Returns: per height, `block height: <height>, block hash: <hash>, number of messages: <n>`, then per message `from: <address>, to: <address>, message: <hex>, value: <amount>, nonce: <n>`, with the value in the subnet's smallest unit (10¹⁰ per sat) and the message nonce.

### List the validator changes

```
ipc-cli checkpoint list-validator-changes --subnet <id> --from-epoch <height> --to-epoch <height>
```

- Parameters: `--from-epoch` and `--to-epoch` are Bitcoin L1 heights.
- Returns: per height, logs `changes at height: <height> are: <changes>`, the [configuration updates](lifecycle.md#configuration-updates) that the monitor released at that Bitcoin block.

### Show the last checkpoint height

```
ipc-cli checkpoint last-bottomup-checkpoint-height --subnet <id>
```

- Returns: `height: <n>`, the subnet height of the last recorded checkpoint, or 0 without one.

## Commands that run on the subnet

These commands call the subnet's EVM endpoint.

### Withdraw to Bitcoin

```
ipc-cli cross-msg release [--from <address>] --subnet <id> btc --to <address> <sats>
```

- Parameters: `--to` is the Bitcoin L1 address to pay.
- Action: a withdrawal on the subnet, which a later [checkpoint](transactions/checkpoint.md) pays. The gateway refuses a withdrawal below 546 sat or that is not a whole number of satoshis, and does not check the address. A withdrawal to an address that is not a Bitcoin L1 address of the network is lost ([creating the checkpoint](transactions/checkpoint.md#creating-the-transaction)).
- Returns: `release performed in epoch: <subnet height>`.

### Transfer BTC to another subnet

```
ipc-cli cross-msg transfer [--source-gateway-address <address>] --source-subnet <id> [--source-address <address>] --destination-subnet <id> --destination-address <address> <sats>
```

- Parameters: `--source-gateway-address` defaults to the gateway of the configuration file, `--source-address` to the default key.
- Action: a cross-subnet transfer on the source subnet, which a [batch-transfer transaction](transactions/batch-transfer.md) carries. The gateway refuses a transfer below 330 sat or that is not a whole number of satoshis.
- Returns: `transfer performed in epoch: <subnet height>`.

### Transfer an ERC20 token to another subnet

```
ipc-cli cross-msg transfer-erc [--source-gateway-address <address>] --source-subnet <id> [--source-address <address>] --destination-subnet <id> --destination-address <address> --token <address> <amount>
```

- Parameters: `<amount>` is an integer in the token's smallest unit.
- Action: an ERC20 transfer on the source subnet, which a batch-transfer transaction carries.
- Returns: `transfer-erc performed in epoch: <subnet height>`. A revert gives `transfer-erc failed: <reason>`.

### Show a wrapped token's metadata

```
ipc-cli cross-msg query-token-metadata --subnet <id> --home-subnet <id> --home-token <address> [--gateway-address <address>]
```

- Returns: the JSON object `{"name", "symbol", "decimals", "wrapped_token"}` of the token on the queried subnet, with `wrapped_token` null on the home subnet. A token that is not registered gives `Token (<home subnet>, <home token>) is not registered on subnet <id>`.

### Send value within the subnet

```
ipc-cli subnet send-value [--from <address>] --to <address> --subnet <id> <amount>
```

- Parameters: `<amount>` is in BTC, a decimal number.
- Returns: logs `sending FIL from <from> to <to> in tx <hash>`.

### Show the parent finality

```
ipc-cli cross-msg parent-finality --subnet <id>
```

- Returns: the latest Bitcoin L1 height committed as parent finality on the subnet.

### List checkpoint signature bundles

```
ipc-cli checkpoint list-bottomup-bundle --subnet <id> --from-epoch <height> --to-epoch <height>
```

- Parameters: `--from-epoch` and `--to-epoch` are subnet heights.
- Returns: per height with a bundle, `bottom up checkpoint bundle at height: <height>`, then the bundle as one JSON line.

### List quorum-reached events

```
ipc-cli checkpoint quorum-reached-events --subnet <id> --from-epoch <height> --to-epoch <height>
```

- Parameters: `--from-epoch` and `--to-epoch` are subnet heights.
- Returns: one line per event, `QuorumReachedEvent<height: <height>, checkpoint: <hash>, quorum_weight: <weight>>`.

### Show wallet balances

```
ipc-cli wallet balances --subnet <id> --wallet-type <type>
```

- Parameters: `--wallet-type` is `evm`, `btc` or `fvm`.
- Returns: one line `<address> - Balance: <amount>` per key: the keys of the EVM keystore for `evm` (balance in the subnet's smallest unit) and `btc` (in sats), the keys of the FVM wallet for `fvm`. A failed lookup fails the whole command with `Error fetching balances`.

## Local commands

These commands need neither the provider nor the subnet.

### Generate an EOTS key

```
ipc-cli wallet new --wallet-type eots --path <key file> --nonce-seed-path <seed file>
```

- Parameters: the files to write.
- Action: generates an EOTS key and a nonce seed ([EOTS key](slashing.md#eots-key-and-eots-nonce-commitments)), each a random 32-byte secret. It writes the secret key of the EOTS key to `--path` and the nonce seed to `--nonce-seed-path`, each as 64 hex characters, readable by its owner only. It refuses, and writes nothing, when either file exists.
- Returns: the EOTS key `pk_eots`, an x-only key, as 64 hex characters.

The other `wallet` commands, `wallet import` without `--subnet`, the `util` commands and `config init` are local.
