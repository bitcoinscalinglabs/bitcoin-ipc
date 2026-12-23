# Modules

The programs and the contract that implement the protocol: what each one is, what it holds and what it trusts. The roles they serve are in [actors](lifecycle.md#actors), the paths and the interfaces between the two repositories in [code-map.md](code-map.md), and how the modules work together for checkpoints and EOTS finality, call by call, in [finality and checkpoints](../architecture/finality-and-checkpoints.md).

## IPC-aware node

An *IPC-aware node* is the set of processes that follows a subnet and verifies it against Bitcoin L1: a Bitcoin L1 node, a monitor, a provider, CometBFT, Fendermint and the Ethereum JSON-RPC API process. CometBFT and Fendermint together are the *subnet node*. A validator runs an IPC-aware node with its validator key and EOTS key. Anyone else can run one without keys.

The Bitcoin L1 node is Bitcoin Core 27.2 with a transaction index (`txindex`). It does not relay the [slash transaction](transactions/slash.md#transaction-format), which needs version 29.0: the validators pre-sign slash transactions, and the implementation submits none ([slashing a validator that equivocated](slashing.md#slashing-a-validator-that-equivocated)). At start, the monitor and the provider check that their Bitcoin L1 node runs on the deployment's network, has finished its initial block download and keeps the transaction index, and refuse to run otherwise.

## The modules

| Module | Program | Holds |
|---|---|---|
| monitor | `monitor` binary (bitcoin-ipc) | the state of every subnet ([state kept by the monitor](lifecycle.md#state-kept-by-the-monitor)), in its database. No key |
| provider | `provider` binary (bitcoin-ipc), a JSON-RPC server | the validator keys of one validator, one per subnet ([keys of the provider](#keys-of-the-provider)), with the EOTS key and the nonce seed of each subnet, or no key for a user, and the records of the EOTS votes it has signed above the latest checkpointed height. The [fallback rate](encoding.md#fee-rate) that its operator sets, which the operator can change while the provider runs and which the provider keeps across restarts (**unimplemented**). Several providers on one machine can share the database of one monitor |
| CometBFT | `cometbft` binary (upstream CometBFT), the subnet's consensus engine | the subnet blocks |
| Fendermint | `fendermint run` (ipc), the application that executes subnet blocks | the subnet state, with the gateway |
| gateway | `GatewayDiamond` contract (ipc), which the subnet's genesis creates in the subnet state | the parent finality, the configuration updates and the subnet's validator set, the checkpoints and their signatures, the slash pre-signatures, the subnet final height, the cross-subnet messages |
| Ethereum JSON-RPC API | `fendermint eth run` (ipc) | no key |
| relayer | `ipc-cli checkpoint relayer` ([command](ipc-cli.md#run-the-checkpoint-relayer)) | no key in use: it loads the `ipc-cli` keystore, and with a Bitcoin L1 parent it signs nothing |
| `ipc-cli` | `ipc-cli` binary (ipc) ([commands](ipc-cli.md)) | the keystore of its user or validator |

For each subnet, CometBFT, Fendermint and the provider of one validator must hold the same validator key ([join](transactions/join.md#transaction-format)).

## Keys of the provider

A validator's provider runs on the validator's machine, and one provider serves every subnet of the validator, possibly with a different validator key per subnet.

- The validator gives the provider the key of a subnet with the command `ipc-cli wallet import --wallet-type btc --subnet <id> --path <key file>` ([import a validator key](ipc-cli.md#import-a-validator-key)), also while the provider runs. The provider checks the key file and stores the key for the subnet durably in its key directory (`VALIDATOR_KEY_DIR`). It signs for that subnet at once, without a restart. A second import for the same subnet replaces its key. A missing or unreadable file, or one that holds no valid secret key, gives an error and leaves the provider as it was. Two providers must not share a key directory.
- The provider takes the subnet's validator key for its join transaction and its exit transaction. It signs with it, automatically, the Bitcoin signatures of checkpoints and the slash pre-signatures, and with the subnet's EOTS key the EOTS votes. A request that needs the validator key of a subnet without one gives an error for that subnet only.
- Before the join, the validator makes the EOTS key and the nonce seed of a subnet with `ipc-cli wallet new --wallet-type eots` ([generate an EOTS key](ipc-cli.md#generate-an-eots-key)) and gives them to the provider with `ipc-cli wallet import --wallet-type eots --subnet <id>` ([import an EOTS key](ipc-cli.md#import-an-eots-key)). The provider stores them durably in its key directory and never generates either. It refuses a second EOTS import for a subnet, because the subnet's EOTS nonce commitments belong to the first key.
- Fendermint and CometBFT hold the validator key themselves and sign with it on the subnet.
- The provider's wallet (`WALLET_NAME`) funds the create, join, stake, deposit and fee top-up transactions.

## Trust

Within one validator, the modules trust each other. The provider and Fendermint take the state of their monitor as true and do not check it again. For example, the collateral UTXOs that need slash pre-signatures (`getunslashableoutputs`) come from the monitor's state, without a new check that the monitor accepted each one.

Nodes do not trust each other's modules. They agree because all honest monitors hold the same state ([processing Bitcoin L1 blocks](lifecycle.md#processing-bitcoin-l1-blocks)), and a subnet block that depends on Bitcoin L1 state reads it at the same Bitcoin L1 height on every node: its parent finality ([applying configuration updates in the subnet](lifecycle.md#applying-configuration-updates-in-the-subnet)), and for EOTS votes the parent finality of the chain's latest executed subnet block ([subnet final height](slashing.md#subnet-final-height)). Likewise every provider builds the checkpoint of subnet height `h` from its monitor's state at `P_h`, the parent finality of subnet block `h` ([creating the checkpoint](transactions/checkpoint.md#creating-the-transaction)).

A relayer needs no trust. It signs nothing, and Bitcoin L1 accepts a checkpoint only once, with the Bitcoin signatures of the configurations that lock or name its inputs. Any number of relayers can run for one subnet. `ipc-cli` trusts the provider and the Ethereum JSON-RPC API that its configuration names ([rules for consumers](slashing.md#rules-for-consumers)).
