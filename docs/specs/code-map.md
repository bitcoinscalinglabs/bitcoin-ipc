# Code map

Where the code lives and the interfaces between its parts. Paths are relative to the directory that holds the `ipc` and `bitcoin-ipc` repositories. Function names, not line numbers: line numbers drift.

## Interfaces

1. **Bitcoin L1 → monitor:** transaction encoding (OP_RETURN tags, postcard witness data) in `bitcoin-ipc/src/ipc_lib.rs`, defined by [encoding.md](encoding.md) and `transactions/*.md`.
2. **Monitor → provider:** the LMDB database (`bitcoin-ipc/src/db.rs`). The provider opens it read-only, so the provider's own state (the EOTS sign record) lives in files next to its keys.
3. **Provider ↔ ipc:** JSON-RPC. Server: `make_rpc_server` in `bitcoin-ipc/src/provider/rpc.rs` registers each method with `.with_method`. Client: `BtcSubnetManager` in `ipc/ipc/provider/src/manager/btc/manager.rs`, with hand-built `json!` bodies. Method names and parameter and result JSON are the contract between the repositories.
4. **Solidity → Rust:** contracts in `ipc/contracts/contracts/`, bindings by `make gen`, called through `GatewayCaller` in `ipc/fendermint/vm/interpreter/src/fvm/state/ipc.rs`.
5. **Node ↔ node:** vote gossip (`VoteRecord` envelope in `ipc/ipld/resolver/src/vote_record.rs`, topic in `behaviour/membership.rs`) and consensus messages in proposals (`ChainMessage`, `IpcMessage` in `ipc/fendermint/vm/message/src/`).
6. **Fendermint → Ethereum JSON-RPC API:** a separate process (`fendermint/app/src/cmd/eth.rs`) that reads through CometBFT RPC and ABCI queries only.

Information moves between Bitcoin L1 and the subnet only through the existing top-down path (the parent finality commit: top-down messages and configuration updates) and bottom-up path (checkpoints), with no new provider method for that. Fendermint calls the provider for the reads that these paths, EOTS finality, slash pre-signatures and reward minting (`getrewardedcollaterals`) need, and to sign with a key the provider holds (validator key, EOTS key). The calls are in [finality and checkpoints](../architecture/finality-and-checkpoints.md).

## Areas

**A. bitcoin-ipc library and monitor** (`bitcoin-ipc/src/`)
- `lib.rs`: the deployment settings `network`, `confirmations`, `start_height`, from `NETWORK`, `CONFIRMATIONS`, `START_HEIGHT`.
- `ipc_lib.rs`: message types, wire formats, `validate`/`process`/`save_to_db` per message. Batch transfer: `BatchTransferWireData`, `IpcBatchTransferMsg`. Checkpoint: `IpcCheckpointSubnetMsg` (`slash_pre_signature_count`). Bootstrap: `IpcJoinSubnetMsg::save_to_db`.
- `bitcoin_utils.rs`: `op_return_data` (the data of output 0 of an OP_RETURN message), `check_node` (the Bitcoin L1 node check at the start of the monitor and the provider).
- `collateral.rs`: collateral script, `check_join_ue` (with the `JoinContext` of rule 2.6), `process_join_ue`, `record_collateral_spends`.
- `epochs.rs`: `process_cutoffs` (sets `H_0` once `genesis_collaterals_slashable`, computes `C_1`, releases the configuration updates, activates), `compute_configuration` (the configuration of an epoch), `configuration_changes`.
- `multisig.rs`: configuration multisig scripts, PSBT signing and finalizing.
- `eots.rs`, `slash.rs`: EOTS nonces and Merkle tree, slash transaction and its pre-signatures.
- `db.rs`: heed tables (`MAX_DBS`), records `SubnetState`, `SubnetCommittee`, `SubnetCheckpoint`, `UeCollateral`.
- `bin/monitor.rs`: Bitcoin block loop, `process_transaction`, `process_ipc_msg`.
- Deposits ([deposit.md](transactions/deposit.md)): `IpcFundSubnetMsg` (`from_tx`, `validate`, `save_to_db`) in `ipc_lib.rs`.
- ERC20 records ([erc20.md](erc20.md)): `IpcErcTokenRegistration`, `IpcErcSupplyAdjustment`, `IpcCrossSubnetErcTransfer` in `ipc_lib.rs`, checked by `validate_erc_batch_data` and applied in `IpcBatchTransferMsg::save_to_db`. Token balances: `get_token_balance`, `set_token_balance` in `db.rs`.
- Exits ([exit.md](transactions/exit.md)): the monitor records the spends of collateral UTXOs and unbonding outputs in `collateral::record_collateral_spends`, called first in `process_transaction`.
- Reward minting: `rewards.rs` (`RewardConfig`, `RewardTracker::update_after_block`, `update_after_checkpoint`), called from `bin/monitor.rs`.
- Checks: `cargo build` and `cargo test` for every feature combination, debug and `--release`, db-tester scenarios.

**B. bitcoin-ipc provider** (`bitcoin-ipc/src/provider/`, `src/bin/provider.rs`)
- `rpc.rs`: every JSON-RPC method, `ServerData` (database, Bitcoin RPC, validator keys). Checkpoint building: `signing_configuration`, `plan_checkpoint` (fund UTXOs, fee), `carried_slash_entries` (from the slash pre-signatures that the checkpoint carries), `get_unslashable_outputs`, `latest_checkpoint_at`.
- `eots_signer.rs`: EOTS signing and the sign record. At start the roots of the subtrees of 2^16 heights of each commitment tree are read from a file next to the EOTS key file (`build_nonce_trees` in `bin/provider.rs`, written at the join), and only the subtree of the next height is built; the next subtree is built in the background while signing.
- Keys from the environment: the key directory `VALIDATOR_KEY_DIR`, `EOTS_SK_PATH`, `EOTS_SEED_PATH` (`key_dir`, `eots_keys` in `bin/provider.rs`).
- `validator_keys.rs`: the validator keys held, one per subnet (`ValidatorKeys`), in `validator_keys.json` of the key directory, loaded at start and imported by `importvalidatorkey` (`import_validator_key` in `rpc.rs`).
- Deposits: `fund_subnet` in `rpc.rs`. Exits: `unstake_ue` in `rpc.rs`, which builds the exit transaction with `collateral::build_ue_exit_tx`. Reward minting: `get_rewarded_collaterals` in `rpc.rs` (feature `emission_chain`). ERC20: `get_token_balance` in `rpc.rs`.
- `eots_keys.rs`: the EOTS keys held, one per subnet (`EotsKeys`): the files `eots.<txid20>.sk` and `eots.<txid20>.seed` in the key directory (`EotsKeyFiles::of_subnet` in `eots_signer.rs`), loaded at start and generated by the first join-ue to the subnet (`signer_for_join`), plus the configured key, matched to the subnet whose accepted join carries it (`signer_of`). The configured key is bound to the subnet of the first join-ue that chooses it in `eots.<txid20>.join` (`JoinRecord`). `join_subnet_ue` in `rpc.rs` runs the checks of a join in order, one function each, on a blocking thread (`spawn_join_subnet_ue`), and `send_join` builds, tests and sends the commit and reveal transactions.
- Checks: as A, plus monitor-tester scenarios (one provider per validator).

**C. ipc client side** (`ipc/ipc/`)
- `provider/src/manager/btc/manager.rs`: provider client and checkpoint transaction building (`get_checkpoint_transaction` maps checkpoint messages to `gencheckpointpsbt`).
- `provider/src/checkpoint.rs`: relayer (`BottomUpCheckpointManager`, `submit_next_epoch`).
- `provider/src/lib.rs`: `IpcProvider` (join, keys). `cli/src/commands/`: ipc-cli commands (deposit: `crossmsg/fund.rs`). `get_rewarded_collaterals` in `provider/src/manager/btc/manager.rs`: the provider client of reward minting.
- `api/src/`: shared types (`checkpoint.rs`, `subnet.rs`, `eots.rs`). `wallet/src/evm/btc_keys.rs`: Bitcoin keys.
- `eots/`: EOTS verification crate shared by the client side and Fendermint.
- Checks: `cargo test -p` for each touched crate.

**D. Contracts** (`ipc/contracts/contracts/`)
- `gateway/router/CheckpointingFacet.sol`: checkpoints, Bitcoin signatures, slash pre-signatures, `setSubnetFinalHeight` (system actor, keeps the maximum). `GatewayGetterFacet.sol`: subnet final height getter. `structs/Quorum.sol`, `lib/LibQuorum.sol`: `quorumSignerWeights` (`getBitcoinCheckpointSignatures` returns the PSBT whose signers carry the most weight). `lib/LibGateway.sol`: `commitBottomUpMsg`.
- `lib/LibGatewayActorStorage.sol`: gateway storage. `structs/Bitcoin.sol`, `structs/CrossNet.sol`: structs (`BottomUpCheckpoint.slashPreSignatureCount`).
- ERC20: `gateway/GatewayErcFacet.sol` (`registerBridgeableToken`, supply adjustments), `GatewayManagerFacet.transferErc`, `lib/CrossMsgHelper.sol` (`_executeErcRegistration`, `_executeErcTransfer`), `token/WrappedTokenFactory.sol` (`deployWrappedToken`), `token/WrappedToken.sol`. Withdrawals: `GatewayManagerFacet.release`.
- Reward minting: `reward/RewardToken.sol`, `reward/RewardConfig.sol`.
- Checks: `make gen`, then `cargo check -p fendermint_app`.

**E. Fendermint** (`ipc/fendermint/`)
- `app/src/app.rs`: ABCI handlers (`prepare_proposal`, `process_proposal`, `begin_block`, `end_block`, `commit`).
- `app/src/cmd/run.rs`: wiring of keys, rocksdb namespaces (`namespaces!`), vote loops, resolver event dispatch (`dispatch_vote`), `make_ipc_provider`.
- `app/src/ipc.rs`: `AppVote`. `app/src/eots.rs`: EOTS vote loop (`vote_loop`), store, finality query.
- `app/src/validators.rs`: proposer lookup.
- `vm/topdown/src/voting.rs`: `VoteTally` (top-down finality). `vm/topdown/src/eots.rs`: EOTS tally (`votes_to_cast`, `update_power_table`, and `mark_cast`, after which a height counts as voted once its EOTS vote is signed and published).
- `vm/topdown/src/finality/fetch.rs`: parent finality reads (`wait_for_confirmed_height`, retried reads with capped back-off).
- `vm/interpreter/src/chain.rs`: `prepare`/`process`/`deliver` of consensus messages (`at_most_one_eots_finality`, the subnet final height written when `EotsFinality` is delivered, `end` installing a validator update at `h + 2` in the EOTS tally).
- `vm/interpreter/src/fvm/exec.rs` (`end`): calls checkpoint creation, signing and slash pre-signature posting at the end of a subnet block, and reward minting (`maybe_mint_rewards` in `vm/interpreter/src/fvm/reward_mint.rs`).
- `vm/interpreter/src/fvm/checkpoint.rs`: checkpoint creation (`maybe_create_checkpoint`, `should_create_checkpoint`), first signing (`newly_final_checkpoints`, `newly_final_heights`), re-signing (`checkpoints_to_resign`, `resign_plan`, `checkpoint_heights_above`, `unsigned_checkpoints`), signature broadcast (`broadcast_signatures`, `broadcast_checkpoint_signatures`, `broadcast_signature`, `broadcast_bitcoin_signature`), slash pre-signatures (`post_slash_pre_signatures`, `outputs_to_presign` through `getunslashableoutputs`, then `signslash` and the gateway's `addSlashPreSignature`).
- `vm/interpreter/src/fvm/state/ipc.rs`: `GatewayCaller` (`subnet_final_height`, `set_subnet_final_height`, `has_bitcoin_checkpoint_signature`, `carry_slash_pre_signatures`, `slash_pre_signatures_calldata`, `add_slash_pre_signature_calldata`, `last_power_table`, `current_power_table`, which also returns the change number of the configuration that the gateway holds).
- `vm/message/src/ipc.rs`: `IpcMessage`.
- Checks: `cargo test -p` for each touched crate, release build of fendermint and ipc-cli.

**F. Ethereum JSON-RPC API** (`ipc/fendermint/eth/api/src/`)
- `state.rs`: block tags (`block_by_height`, `header_by_height`, `query_height`). `apis/eth.rs`: methods.

## easy_tester

- `cargo run --bin easy_tester -- --scenario <file> --tester <config>`. Scenarios in `bitcoin-ipc/src/easy_tester/scenaria/`, tester configurations in `testers/`, format in its `README.md`.
- The db tester drives the monitor logic on the database. The monitor tester runs bitcoind, monitors and providers. Neither runs Fendermint.
