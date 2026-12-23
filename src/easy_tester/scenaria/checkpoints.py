#!/usr/bin/env python3
"""Checkpoint construction and monitor scenarios on a private Bitcoin L1 node (regtest).

Run from anywhere (nothing but this machine's free ports and the run directory is used):

    python3 src/easy_tester/scenaria/checkpoints.py

Needs: `bitcoind` on PATH, and the binaries `target/debug/monitor` and `target/debug/provider`
(build them first: `cargo build --bin monitor --bin provider`). No `cast`, no Foundry.

The script starts 1 bitcoind, 1 monitor and 5 providers (one database, read by all providers),
creates a subnet and plays the part of the subnet: it keeps, per checkpoint height, the PSBT
of the checkpoint and the Bitcoin signatures of the validators that signed, and sends them to
the providers as `earlier_checkpoints`. It stops only the processes it started, by pid.
Logs and data go to the run directory `checkpoint-scenarios` in the system temporary directory,
deleted when every case passes.

Cases, in the order they run (each prints one JSON line when it passes):
 1. accepted deposit without a watch-only wallet
 2. thirty checkpoints before one is in a final Bitcoin block
 3. provider restart between two builds
 4. checkpoint below the threshold of its configuration
 5. shallow Bitcoin fork returns the checkpoints to the mempool
 6. Bitcoin L1 node restart with an empty mempool and a competing Bitcoin block
 7. monitor ahead of the parent finality
 8. monitor behind the parent finality
 9. lost database restored from final Bitcoin history
11. checkpoint and batch-transfer transaction in different Bitcoin blocks
10. new member of the configuration builds a checkpoint after a rotation checkpoint
12. checkpoint that never becomes final

Notation: `h` a subnet height, `P_h` the parent finality (a Bitcoin height) of subnet block `h`.
Cases 1 to 9 and 11 run in epoch 0 (the subnet is not activated): `C_wlist` holds and spends
the funds. Case 10 activates the subnet with the slash pre-signatures, then crosses the cutoff
`H_1`.
"""
import base64
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]  # bitcoin-ipc
RUN = Path(tempfile.gettempdir()) / 'checkpoint-scenarios'
BIN = ROOT / 'target/debug'

CONFIRMATIONS = 6          # a Bitcoin block is final with this many Bitcoin blocks on top
FEE_RATE = 10              # sat/vB, for wallet-paid transactions and for checkpoints
EPOCH_LENGTH = 40          # K, in Bitcoin blocks
MIN_VALIDATORS = 4
VALIDATORS = [1, 2, 3, 4]  # the providers of the members of the genesis configuration
ALL_PROVIDERS = [1, 2, 3, 4, 5]
WHITELIST_THRESHOLD = 2 * MIN_VALIDATORS // 3 + 1  # of C_wlist, every key has power 1
CHAIN_LENGTH = 30          # checkpoints created before one is in a final Bitcoin block
COLLATERAL = 100_000       # sat
DEPOSIT = 10_000_000       # sat
JOIN_EPOCHS = 20           # a join with `epochs` seats its owner for that many epochs
EOTS_NONCE_COUNT = 1000    # heights covered by the EOTS nonce commitment of a join

# Error codes of the provider
SIGNATURES_MISSING = -32005
MONITOR_BEHIND = -32004
INVALID_PARAMS = -32602

PROCESSES = []
LOGS = []
RESULTS = []

# ---------------------------------------------------------------------------
# secp256k1, to derive the x-only public key of a validator key
# ---------------------------------------------------------------------------

FIELD = 2**256 - 2**32 - 977
ORDER = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141
GENERATOR = (
    0x79BE667EF9DCBBAC55A06295CE870B07029BFCDB2DCE28D959F2815B16F81798,
    0x483ADA7726A3C4655DA4FBFC0E1108A8FD17B448A68554199C47D08FFB10D4B8,
)


def point_add(a, b):
    if a is None:
        return b
    if b is None:
        return a
    if a[0] == b[0] and (a[1] + b[1]) % FIELD == 0:
        return None
    if a == b:
        slope = 3 * a[0] * a[0] * pow(2 * a[1], -1, FIELD) % FIELD
    else:
        slope = (b[1] - a[1]) * pow(b[0] - a[0], -1, FIELD) % FIELD
    x = (slope * slope - a[0] - b[0]) % FIELD
    return x, (slope * (a[0] - x) - a[1]) % FIELD


def point_multiply(scalar):
    result, addend = None, GENERATOR
    while scalar:
        if scalar & 1:
            result = point_add(result, addend)
        addend = point_add(addend, addend)
        scalar >>= 1
    return result


def validator_key(n):
    """The secret key of validator `n` (an integer, with an even Y) and its x-only public key."""
    secret = int.from_bytes(bytes([n]) * 32, 'big')
    x, y = point_multiply(secret)
    if y % 2:
        secret = ORDER - secret
    return secret, f'{x:064x}'


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

def free_port():
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


def wait(condition, label, timeout=120):
    """Calls `condition` until it returns something true, which it returns."""
    end = time.monotonic() + timeout
    last = None
    while time.monotonic() < end:
        try:
            value = condition()
            if value:
                return value
        except Exception as e:  # the process is not ready yet
            last = e
        time.sleep(0.2)
    raise RuntimeError(f'{label}: timeout; last error: {last}')


def call(url, method, params=None, auth=None, error=False):
    """A JSON-RPC call. With `error`, returns the error object and fails if there is none."""
    headers = {'Content-Type': 'application/json'}
    if auth:
        headers['Authorization'] = auth
    body = json.dumps({
        'jsonrpc': '2.0', 'id': 1, 'method': method,
        'params': {} if params is None else params,
    }).encode()
    try:
        with urllib.request.urlopen(urllib.request.Request(url, body, headers), timeout=120) as r:
            reply = json.load(r)
    except urllib.error.HTTPError as e:  # bitcoind answers a failed call with HTTP 500
        reply = json.load(e)
    if reply.get('error'):
        if error:
            return reply['error']
        raise RuntimeError(f'{method}: {reply["error"]}')
    if error:
        raise AssertionError(f'{method} unexpectedly succeeded')
    return reply['result']


def start(args, name, env=None):
    log = open(RUN / f'{name}.log', 'ab')
    LOGS.append(log)
    process = subprocess.Popen([str(a) for a in args], stdout=log, stderr=log, env=env)
    PROCESSES.append(process)
    return process


def stop(process):
    """Stops a process that this script started."""
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(30)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def passed(case, **evidence):
    item = {'case': case, 'result': 'pass', **evidence}
    RESULTS.append(item)
    print(json.dumps(item), flush=True)
    (RUN / 'results.json').write_text(json.dumps(RESULTS, indent=2))


def expect_error(error, code, what):
    assert error['code'] == code, f'{what}: expected error {code}, got {error}'


# ---------------------------------------------------------------------------
# The processes
# ---------------------------------------------------------------------------

class Network:
    """One Bitcoin L1 node, one monitor and five providers, and the calls to them."""

    def __init__(self):
        self.rpc_port = free_port()
        self.node_url = f'http://127.0.0.1:{self.rpc_port}'
        self.btc_url = f'{self.node_url}/wallet/default'
        self.btc_auth = 'Basic ' + base64.b64encode(b'user:pass').decode()
        self.ports = {n: free_port() for n in ALL_PROVIDERS}
        self.db = RUN / 'monitor-db'
        self.bitcoind_args = [
            'bitcoind', f'-datadir={RUN / "bitcoin"}', '-regtest', '-server', '-txindex',
            '-listen=0', f'-rpcport={self.rpc_port}', '-rpcuser=user', '-rpcpassword=pass',
            '-fallbackfee=0.00002', '-persistmempool=0',
            # A chain of thirty unconfirmed checkpoints
            '-limitancestorcount=100', '-limitdescendantcount=100',
            '-limitancestorsize=1000', '-limitdescendantsize=1000',
        ]
        # The binaries get no variable of this shell: the env files are the whole configuration
        self.env = {k: os.environ[k] for k in ('PATH', 'HOME') if k in os.environ}
        self.bitcoind = None
        self.monitor = None
        self.providers = {}
        self.keys = {n: validator_key(n) for n in ALL_PROVIDERS}
        self.address = None

    # -- Bitcoin L1 node --

    def btc(self, method, *params):
        return call(self.btc_url, method, list(params), self.btc_auth)

    def start_bitcoind(self, name):
        self.bitcoind = start(self.bitcoind_args, name)
        wait(lambda: call(self.node_url, 'getblockchaininfo', [], self.btc_auth), 'Bitcoin RPC')

    def mine(self, count=CONFIRMATIONS + 1):
        """Mines `count` Bitcoin blocks and waits until the monitor has processed the final ones."""
        self.btc('generatetoaddress', count, self.address)
        self.wait_processed(self.btc('getblockcount') - CONFIRMATIONS)

    # -- env files, monitor, providers --

    def write_env_files(self):
        common = (
            f'RPC_USER=user\nRPC_PASS=pass\nRPC_URL=http://127.0.0.1:{self.rpc_port}\n'
            f'WALLET_NAME=default\nDATABASE_URL={self.db}\nDATABASE_SIZE_GIB=1\n'
            f'CONFIRMATIONS={CONFIRMATIONS}\nMONITOR_POLL_INTERVAL=1\n'
            f'FALLBACK_FEE_RATE_FILE={RUN / "fallback_fee_rate"}\nRUST_LOG=info\n'
        )
        (RUN / 'fallback_fee_rate').write_text(str(FEE_RATE))
        (RUN / 'monitor.env').write_text(common)
        for n in ALL_PROVIDERS:
            key_dir = RUN / f'validator{n}'  # the provider's key directory, filled by the imports
            key_dir.mkdir()
            secrets = RUN / f'secrets{n}'    # the key files that the imports read
            secrets.mkdir()
            (secrets / 'validator.sk').write_text(f'{self.keys[n][0]:064x}')
            (RUN / f'provider{n}.env').write_text(
                common + f'PROVIDER_PORT={self.ports[n]}\nPROVIDER_AUTH_TOKEN=test{n}\n'
                f'VALIDATOR_KEY_DIR={key_dir}\n'
            )

    def start_monitor(self, name='monitor'):
        self.monitor = start([BIN / 'monitor', '--env', RUN / 'monitor.env'], name, self.env)
        wait(lambda: (self.db / 'data.mdb').exists(), 'monitor database')

    def start_provider(self, n, name=None):
        self.providers[n] = start(
            [BIN / 'provider', '--env', RUN / f'provider{n}.env'], name or f'provider{n}', self.env)
        wait(lambda: self.provider(n, 'getconfirmedcount') >= 0, f'provider {n}')

    def restart_provider(self, n):
        stop(self.providers[n])
        self.start_provider(n, f'provider{n}-restart')

    def provider(self, n, method, params=None, error=False):
        return call(f'http://127.0.0.1:{self.ports[n]}/api', method, params,
                    f'Bearer test{n}', error)

    def processed(self):
        """The last Bitcoin height that the monitor processed."""
        return self.provider(1, 'getconfirmedcount')

    def wait_processed(self, height):
        wait(lambda: self.processed() >= height, f'monitor at Bitcoin height {height}')


# ---------------------------------------------------------------------------
# The part of the subnet
# ---------------------------------------------------------------------------

class Subnet:
    """What the subnet keeps of its checkpoints: per subnet height, the PSBT as `gencheckpointpsbt`
    returned it and the Bitcoin signatures of the validators that signed."""

    def __init__(self, net, subnet_id):
        self.net = net
        self.id = subnet_id
        self.checkpoints = {}  # subnet height -> record
        self.last_p = None     # P of the last checkpoint created, None before the first
        self.next_configuration = 0

    def state(self):
        return self.net.provider(1, 'getsubnet', {'subnet_id': self.id})

    def recorded_height(self, p_h):
        """The subnet height of the last checkpoint that the monitor recorded at `P_h`, 0 if none."""
        checkpoint = self.net.provider(
            1, 'getsubnetcheckpoint', {'subnet_id': self.id, 'max_block_height': p_h})
        return checkpoint['checkpoint_height'] if checkpoint else 0

    @staticmethod
    def entry(record):
        return {
            'checkpoint_height': record['height'],
            'unsigned_psbt_base64': record['psbt'],
            'signatures': record['signatures'],
        }

    def earlier(self, h, p_h):
        """The checkpoints created below `h` above the last one recorded at `P_h`, in order."""
        recorded = self.recorded_height(p_h)
        return [self.entry(r) for height, r in sorted(self.checkpoints.items())
                if recorded < height < h]

    def request(self, h, p_h, earlier, **extra):
        params = {
            'subnet_id': self.id,
            'checkpoint_hash': f'{h:064x}',
            'checkpoint_height': h,
            'next_committee_configuration_number': self.next_configuration,
            'parent_finality_height': p_h,
            'previous_parent_finality_height': self.last_p,
            'fee_rate': FEE_RATE,
            'earlier_checkpoints': earlier,
        }
        params.update(extra)
        return params

    def build(self, h, p_h, providers, earlier=None, store=True, **extra):
        """Every provider of `providers` builds checkpoint `h`; they must return the same PSBT.
        With `store`, the subnet has created the checkpoint and keeps its record."""
        if earlier is None:
            earlier = self.earlier(h, p_h)
        params = self.request(h, p_h, earlier, **extra)
        responses = [self.net.provider(n, 'gencheckpointpsbt', params) for n in providers]
        psbts = {r['unsigned_psbt_base64'] for r in responses}
        assert len(psbts) == 1, f'the providers disagree on checkpoint {h}'
        batches = {r['batch_transfer_tx_hex'] for r in responses}
        assert len(batches) == 1, f'the providers disagree on the batch-transfer transaction of {h}'
        psbt = psbts.pop()
        tx = self.net.btc('decodepsbt', psbt)['tx']
        record = {
            'height': h,
            'psbt': psbt,
            'signatures': [r['psbt_inputs_signatures'] for r in responses],
            'batch_hex': batches.pop(),
            'txid': tx['txid'],
            'input0_txid': tx['vin'][0]['txid'],
            'inputs': [(i['txid'], i['vout']) for i in tx['vin']],
        }
        if store:
            self.checkpoints[h] = record
            self.last_p = p_h
        return record

    def submit(self, record, batch=False):
        """`finalizecheckpointpsbt` by provider 1, which sends the checkpoint (and with `batch`
        its batch-transfer transaction) to the Bitcoin L1 node."""
        result = self.net.provider(1, 'finalizecheckpointpsbt', {
            'subnet_id': self.id,
            'unsigned_psbt_base64': record['psbt'],
            'signatures': record['signatures'],
            'batch_transfer_tx_hex': record['batch_hex'] if batch else None,
        })
        assert result['txid'] == record['txid'], 'finalized txid differs from the built one'
        return result


# ---------------------------------------------------------------------------
# The cases
# ---------------------------------------------------------------------------

class Run:
    def __init__(self):
        self.net = Network()
        self.subnet = None
        self.parent = None       # P of the thirty checkpoints
        self.base = None         # the checkpoint 31 built on them
        self.new_parent = None   # a parent finality above the recording heights
        self.new_txid = None

    @property
    def btc(self):
        return self.net.btc

    def provider(self, *args, **kwargs):
        return self.net.provider(*args, **kwargs)

    def setup(self):
        net = self.net
        RUN.mkdir()
        (RUN / 'bitcoin').mkdir()
        net.write_env_files()
        net.start_bitcoind('bitcoind')
        call(net.node_url, 'createwallet', ['default'], net.btc_auth)
        net.address = net.btc('getnewaddress')
        net.btc('generatetoaddress', 110, net.address)
        net.start_monitor()
        for n in ALL_PROVIDERS:
            net.start_provider(n)

    def create_subnet(self):
        net = self.net
        whitelist = [net.keys[n][1] for n in ALL_PROVIDERS]
        created = self.provider(1, 'createsubnet', {
            'min_validator_stake': 10000, 'power_unit_exponent': 4,
            'min_validators': MIN_VALIDATORS, 'bottomup_check_period': 1,
            'active_validators_limit': 10, 'min_cross_msg_fee': 1, 'whitelist': whitelist,
            'epoch_length': EPOCH_LENGTH, 'min_timeout': 1, 'max_timeout': 1000,
            'min_deposit': 330, 'kill_vote_period': 36, 'kill_delay_period': 5,
            'fee_rate': FEE_RATE, 'confirm': True,
        })
        subnet_id = created['subnet_id']
        self.subnet = Subnet(net, subnet_id)
        net.mine()
        # Each provider holds the validator key and the EOTS key of the subnet
        for n in ALL_PROVIDERS:
            self.provider(n, 'importvalidatorkey', {
                'subnet_id': subnet_id, 'path': str(RUN / f'secrets{n}' / 'validator.sk')})
            eots = RUN / f'secrets{n}'
            (eots / 'eots.sk').write_text(f'{validator_key(100 + n)[0]:064x}')
            (eots / 'eots.seed').write_text(f'{validator_key(200 + n)[0]:064x}')
            self.provider(n, 'importeotskey', {
                'subnet_id': subnet_id, 'path': str(eots / 'eots.sk'),
                'nonce_seed_path': str(eots / 'eots.seed')})
        backup = net.btc('getnewaddress')
        for n in VALIDATORS:  # join-ue: the collateral UTXO names C_wlist
            self.provider(n, 'joinsubnet', {
                'subnet_id': subnet_id, 'collateral': COLLATERAL, 'ip': f'127.0.0.1:{4000 + n}',
                'backup_address': backup, 'pubkey': net.keys[n][1], 'epochs': JOIN_EPOCHS,
                'eots_nonce_count': EOTS_NONCE_COUNT, 'fee_rate': FEE_RATE, 'confirm': True})
            net.mine()
        wait(lambda: self.subnet.state().get('committee') is not None, 'bootstrap')

    # -- case 1 --

    def case_1(self):
        self.provider(1, 'fundsubnet', {
            'subnet_id': self.subnet.id, 'amount': DEPOSIT, 'address': '0x' + '11' * 20,
            'fee_rate': FEE_RATE, 'confirm': True})
        self.net.mine()
        wallets = self.btc('listwallets')
        assert all('watchonly' not in w for w in wallets), wallets
        self.parent = self.net.processed()
        passed('accepted deposit without a watch-only wallet', subnet=self.subnet.id,
               wallets=wallets)

    # -- case 2 --

    def case_2(self):
        subnet = self.subnet
        chain = []
        for h in range(1, CHAIN_LENGTH + 1):
            record = subnet.build(h, self.parent, VALIDATORS)
            if chain:
                assert record['input0_txid'] == chain[-1]['txid'], \
                    f'input 0 of checkpoint {h} does not spend the change of {h - 1}'
            chain.append(record)
        assert subnet.state()['last_checkpoint_number'] is None
        # The checkpoint after them, as the reference of the next cases
        self.base = subnet.build(CHAIN_LENGTH + 1, self.parent, VALIDATORS, store=False)
        assert self.base['input0_txid'] == chain[-1]['txid']
        passed('thirty checkpoints before one is in a final Bitcoin block',
               first_txid=chain[0]['txid'], last_txid=chain[-1]['txid'])

    # -- case 3 --

    def case_3(self):
        self.net.restart_provider(1)
        again = self.subnet.build(CHAIN_LENGTH + 1, self.parent, [1], store=False)
        assert again['txid'] == self.base['txid']
        passed('provider restart between two builds', txid=again['txid'])

    # -- case 4 --

    def case_4(self):
        subnet = self.subnet
        h, p = CHAIN_LENGTH + 1, self.parent
        earlier = subnet.earlier(h, p)
        assert len(earlier) == CHAIN_LENGTH

        def gen(params):
            return self.provider(1, 'gencheckpointpsbt', params, error=True)

        # fewer validators than the threshold sign the last entry
        weak = [dict(e) for e in earlier]
        weak[-1]['signatures'] = weak[-1]['signatures'][:WHITELIST_THRESHOLD - 1]
        below = gen(subnet.request(h, p, weak))
        expect_error(below, SIGNATURES_MISSING, 'last entry below the threshold')
        # a gap: the list leaves out checkpoint 15
        gap = gen(subnet.request(h, p, [e for e in earlier if e['checkpoint_height'] != 15]))
        expect_error(gap, SIGNATURES_MISSING, 'checkpoint 15 left out')
        # heights out of order
        unordered = gen(subnet.request(h, p, list(reversed(earlier))))
        expect_error(unordered, INVALID_PARAMS, 'entries out of order')
        # the field is required
        params = subnet.request(h, p, earlier)
        del params['earlier_checkpoints']
        expect_error(gen(params), INVALID_PARAMS, 'missing earlier_checkpoints')
        # the full list builds the same checkpoint
        full = subnet.build(h, p, VALIDATORS, earlier=earlier, store=False)
        assert full['txid'] == self.base['txid']
        passed('checkpoint below the threshold of its configuration',
               below=below, gap=gap, unordered=unordered)

    # -- case 5 --

    def submit_chain(self):
        for h in range(1, CHAIN_LENGTH + 1):
            self.subnet.submit(self.subnet.checkpoints[h])

    def case_5(self):
        chain = [self.subnet.checkpoints[h] for h in range(1, CHAIN_LENGTH + 1)]
        self.submit_chain()
        included = self.btc('generatetoaddress', 1, self.net.address)[0]
        assert self.subnet.state()['last_checkpoint_number'] is None
        self.btc('invalidateblock', included)
        mempool = set(self.btc('getrawmempool'))
        assert all(r['txid'] in mempool for r in chain), 'checkpoints are not back in the mempool'
        rebuilt = self.subnet.build(CHAIN_LENGTH + 1, self.parent, VALIDATORS, store=False)
        assert rebuilt['txid'] == self.base['txid']
        passed('shallow Bitcoin fork returns checkpoints to the mempool',
               removed_bitcoin_block=included)

    # -- case 6 --

    def case_6(self):
        net = self.net
        stop(net.bitcoind)
        net.start_bitcoind('bitcoind-restart')
        # The restarted node holds no wallet: the providers and the monitor reach it by name
        call(net.node_url, 'loadwallet', ['default'], net.btc_auth)
        assert not self.btc('getrawmempool')
        # A competing Bitcoin block without the checkpoints
        self.btc('generateblock', net.address, [])
        rebuilt = self.subnet.build(CHAIN_LENGTH + 1, self.parent, VALIDATORS, store=False)
        assert rebuilt['txid'] == self.base['txid']
        assert self.subnet.state()['last_checkpoint_number'] is None
        passed('Bitcoin L1 node restart with an empty mempool and a competing Bitcoin block',
               txid=rebuilt['txid'])

    # -- case 7 --

    def case_7(self):
        subnet = self.subnet
        self.submit_chain()  # the same transactions again
        self.net.mine()
        wait(lambda: subnet.state()['last_checkpoint_number'] == CHAIN_LENGTH - 1,
             'the thirty checkpoints are recorded')
        # At the old P_h with the old entries: the same checkpoint
        old = subnet.build(CHAIN_LENGTH + 1, self.parent, VALIDATORS, store=False)
        assert old['txid'] == self.base['txid']
        # At a new P_h above the recording heights, nothing is missing from the monitor
        self.new_parent = self.net.processed()
        assert self.new_parent > self.parent
        assert subnet.earlier(CHAIN_LENGTH + 1, self.new_parent) == []
        new = subnet.build(CHAIN_LENGTH + 1, self.new_parent, VALIDATORS, store=False)
        assert new['input0_txid'] == subnet.checkpoints[CHAIN_LENGTH]['txid']
        assert new['txid'] == self.base['txid']
        self.new_txid = new['txid']
        passed('monitor ahead of the parent finality', old_txid=old['txid'], new_txid=new['txid'])

    # -- case 8 --

    def case_8(self):
        net = self.net
        stop(net.monitor)
        self.btc('generatetoaddress', CONFIRMATIONS + 2, net.address)
        ahead = self.btc('getblockcount') - CONFIRMATIONS
        assert ahead > net.processed()
        h = CHAIN_LENGTH + 1
        params = self.subnet.request(h, ahead, [])
        error = self.provider(1, 'gencheckpointpsbt', params, error=True)
        expect_error(error, MONITOR_BEHIND, 'monitor behind P_h')
        net.start_monitor('monitor-restart')
        net.wait_processed(ahead)
        passed('monitor behind the parent finality', error=error)

    # -- case 9 --

    def case_9(self):
        net = self.net
        for n in ALL_PROVIDERS:
            stop(net.providers[n])
        stop(net.monitor)
        shutil.rmtree(net.db)
        net.start_monitor('monitor-replay')
        for n in ALL_PROVIDERS:
            net.start_provider(n, f'provider{n}-after-database-loss')
        net.wait_processed(self.btc('getblockcount') - CONFIRMATIONS)
        rebuilt = self.subnet.build(CHAIN_LENGTH + 1, self.new_parent, VALIDATORS, store=False)
        assert rebuilt['txid'] == self.new_txid
        passed('lost database restored from final Bitcoin history', txid=rebuilt['txid'])

    # -- case 11 --

    def case_11(self):
        subnet = self.subnet
        h = CHAIN_LENGTH + 1
        p = self.net.processed()
        registration = {'home_token_address': '0x' + '22' * 20, 'name': 'Token', 'symbol': 'T',
                        'decimals': 8, 'initial_supply': '1000'}
        record = subnet.build(h, p, VALIDATORS, token_registrations=[registration])
        assert record['batch_hex'], 'the checkpoint has no batch-transfer transaction'
        subnet.submit(record)  # the checkpoint alone
        self.net.mine()
        wait(lambda: subnet.state()['last_checkpoint_number'] == CHAIN_LENGTH,
             'the checkpoint is recorded')
        recorded = self.provider(1, 'getsubnetcheckpoint', {'subnet_id': subnet.id})
        assert recorded['txid'] == record['txid'] and recorded['batch_transfer_txid'] is None
        self.btc('sendrawtransaction', record['batch_hex'])
        self.net.mine()
        recorded = wait(
            lambda: (c := self.provider(1, 'getsubnetcheckpoint', {'subnet_id': subnet.id}))
            and c['batch_transfer_txid'] and c, 'the batch-transfer transaction is recorded')
        assert recorded['batch_transfer_block_height'] > recorded['block_height']
        passed('checkpoint and batch-transfer transaction in different Bitcoin blocks',
               checkpoint_txid=record['txid'], checkpoint_block=recorded['block_height'],
               batch_block=recorded['batch_transfer_block_height'])

    # -- case 10 --

    def slash_pre_signatures(self):
        """The pre-signatures of every collateral UTXO that is not slashable yet, as posted on the
        subnet: signatures only, from as many validators as the threshold of C_wlist."""
        entries = []
        outputs = self.provider(1, 'getunslashableoutputs', {'subnet_id': self.subnet.id})
        assert outputs, 'no collateral UTXO to make slashable'
        for output in outputs:
            signed = []
            for n in range(1, output['threshold'] + 1):  # every key of C_wlist has power 1
                reply = self.provider(n, 'signslash', {
                    'subnet_id': self.subnet.id, 'txid': output['txid'], 'vout': output['vout']})
                signed.append((reply['index'], reply['signature']))
            entries.append({'txid': output['txid'], 'vout': output['vout'],
                            'signatures': [s for _, s in sorted(signed)]})
        return entries

    def case_10(self):
        net, subnet = self.net, self.subnet
        h = CHAIN_LENGTH + 2

        # Activation: a checkpoint of epoch 0 carries the slash pre-signatures, in its batch-
        # transfer transaction. H_0 is the Bitcoin height at which the monitor has them all.
        slash = self.slash_pre_signatures()
        p = net.processed()
        record = subnet.build(h, p, VALIDATORS, slash_pre_signatures=slash,
                              slash_pre_signature_count=len(slash))
        assert record['batch_hex']
        subnet.submit(record, batch=True)
        net.mine()
        wait(lambda: subnet.state()['h_0'] is not None, 'activation')
        h_0 = subnet.state()['h_0']
        h_1 = h_0 + EPOCH_LENGTH

        # The rotation checkpoint of epoch 1: H_0 <= P_h < H_1, the previous checkpoint is in epoch 0
        h += 1
        p = net.processed()
        assert h_0 <= p < h_1, (h_0, p, h_1)
        subnet.next_configuration = subnet.state()['waiting_committee']['configuration_number']
        rotation_1 = subnet.build(h, p, VALIDATORS)
        subnet.submit(rotation_1)
        net.mine()
        wait(lambda: subnet.state()['waiting_committee'] is None, 'rotation checkpoint of epoch 1')

        # The 5th validator joins in epoch 1, so C_2 holds it
        backup = net.btc('getnewaddress')
        self.provider(5, 'joinsubnet', {
            'subnet_id': subnet.id, 'collateral': COLLATERAL, 'ip': '127.0.0.1:4005',
            'backup_address': backup, 'pubkey': net.keys[5][1],
            'fee_rate': FEE_RATE, 'confirm': True})
        net.mine()
        assert net.btc('getblockcount') <= h_1, 'the join is after the cutoff H_1: raise EPOCH_LENGTH'

        # The cutoff H_1 is processed by the monitor once it is final
        missing = h_1 + CONFIRMATIONS - net.btc('getblockcount')
        if missing > 0:
            net.mine(missing)
        net.wait_processed(h_1)
        waiting = subnet.state()['waiting_committee']
        # TODO(orchestrator): verify that a multisig join accepted in epoch 1 puts the 5th
        # validator into C_2 (waiting_committee, 5 validators), and that its collateral, paid to
        # the multisig of C_wlist by `joinsubnet`, does not change the inputs of the rotation
        # checkpoint of epoch 2 below (the providers read the fund UTXOs from the monitor).
        assert waiting and len(waiting['validators']) == 5, waiting
        subnet.next_configuration = waiting['configuration_number']

        # The rotation checkpoint of epoch 2: H_1 <= P_h < H_2, signed by C_1 (the 5th validator
        # is not in it, so only the providers 1 to 4 build it). It is not in a final Bitcoin block.
        h += 1
        p = net.processed()
        assert h_1 <= p < h_1 + EPOCH_LENGTH
        rotation_2 = subnet.build(h, p, VALIDATORS)
        subnet.submit(rotation_2)
        # The regular checkpoint after it, of C_2: the 5th validator's provider has built
        # none of the earlier checkpoints and builds the same one as the others
        h += 1
        regular = subnet.build(h, p, ALL_PROVIDERS)
        assert regular['input0_txid'] == rotation_2['txid'], \
            'input 0 does not spend the change of the rotation checkpoint'
        new_member = subnet.build(h, p, [5], store=False)
        assert new_member['txid'] == regular['txid']
        self.rotation_2, self.regular, self.p_rotation = rotation_2, regular, p
        passed('new member of the configuration builds a checkpoint after a rotation checkpoint',
               h_0=h_0, h_1=h_1, parent_finality=p, rotation_txid=rotation_2['txid'],
               regular_txid=regular['txid'])

    # -- case 12 --

    def case_12(self):
        subnet, net = self.subnet, self.net
        never, rotation = self.regular, self.rotation_2   # `never` is created and never submitted
        h = never['height'] + 1
        successor = subnet.build(h, self.p_rotation, ALL_PROVIDERS)
        assert subnet.earlier(h, self.p_rotation) == [subnet.entry(rotation), subnet.entry(never)]
        assert successor['input0_txid'] == never['txid'], 'the successor is not built on the change'
        recorded = subnet.state()['last_checkpoint_number']
        error = self.provider(1, 'finalizecheckpointpsbt', {
            'subnet_id': subnet.id, 'unsigned_psbt_base64': successor['psbt'],
            'signatures': successor['signatures'], 'batch_transfer_tx_hex': None}, error=True)
        mempool = set(net.btc('getrawmempool'))
        assert rotation['txid'] in mempool
        assert never['txid'] not in mempool and successor['txid'] not in mempool
        # Nothing else spends the inputs of the checkpoint that never became final
        for txid, vout in never['inputs']:
            assert net.btc('gettxout', txid, vout, True) is not None, f'{txid}:{vout} is spent'
        assert subnet.state()['last_checkpoint_number'] == recorded
        passed('checkpoint that never becomes final', error=error)


def run():
    if RUN.exists():
        shutil.rmtree(RUN)
    scenario = Run()
    scenario.setup()
    scenario.create_subnet()
    for case in (scenario.case_1, scenario.case_2, scenario.case_3, scenario.case_4,
                 scenario.case_5, scenario.case_6, scenario.case_7, scenario.case_8,
                 scenario.case_9, scenario.case_11, scenario.case_10, scenario.case_12):
        case()


if __name__ == '__main__':
    try:
        run()
    except Exception as e:
        print(f'FAIL: {e}', file=sys.stderr, flush=True)
        raise
    finally:
        for process in reversed(PROCESSES):
            stop(process)
        for log in LOGS:
            log.close()
    shutil.rmtree(RUN)
