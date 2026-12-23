#!/usr/bin/env bash
# Connect to bitcoind (SSH tunnel or direct RPC), then run monitor + provider against it.
set -euo pipefail
# The config files written below hold credentials.
umask 077

# ssh-tunnel: bitcoind RPC reached through an SSH tunnel (SSH_HOST, SSH_USER, tunnel key).
# direct:     bitcoind RPC reached at RPC_URL.
: "${BITCOIN_CONN_MODE:=ssh-tunnel}"
case "$BITCOIN_CONN_MODE" in
  ssh-tunnel|direct) ;;
  *) echo "ERROR: BITCOIN_CONN_MODE='$BITCOIN_CONN_MODE' not supported (ssh-tunnel|direct)." >&2
     exit 1 ;;
esac

: "${RPC_USER:?RPC_USER required}"
: "${RPC_PASS:?RPC_PASS required}"
# FUND_WALLET: the bitcoind wallet that pays collateral and deposits (WALLET_NAME: older name).
: "${FUND_WALLET:=${WALLET_NAME:-}}"
: "${FUND_WALLET:?FUND_WALLET required}"
: "${PROVIDER_AUTH_TOKEN:?PROVIDER_AUTH_TOKEN required}"
: "${ACTIVATION_HEIGHT:?ACTIVATION_HEIGHT required}"
: "${SNAPSHOT_LENGTH:?SNAPSHOT_LENGTH required}"
: "${PROVIDER_PORT:=3030}"
: "${DATABASE_URL:=/var/lib/bsl/db}"
: "${MONITOR_SYNC_BATCH_SIZE:=1000}"
: "${SUBNET_ID:=/b4}"
# Optional cross-subnet (fevm) config vars, from bsl.env.
: "${SUBNET_ID2:=}"
: "${URL:=}"
: "${URL2:=}"
: "${TOKEN:=}"
: "${GATEWAY_ADDR:=}"
: "${REGISTRY_ADDR:=}"

: "${RUST_LOG:=error,bitcoin_ipc=info,monitor=info,provider=info}"

if [ "$BITCOIN_CONN_MODE" = "ssh-tunnel" ]; then
  : "${SSH_HOST:?SSH_HOST required}"
  : "${SSH_USER:?SSH_USER required}"
  TUNNEL_KEY="${TUNNEL_KEY:-/run/tunnel_key}"
  LOCAL_RPC_PORT=18443
  RPC_URL="http://127.0.0.1:${LOCAL_RPC_PORT}"

  [ -f "$TUNNEL_KEY" ] || { echo "ERROR: tunnel key not mounted at $TUNNEL_KEY" >&2; exit 1; }
  # ssh rejects a world-readable key, so copy the ro mount to a 600 file.
  install -m 600 "$TUNNEL_KEY" /tmp/tunnel_key

  echo "==> opening SSH tunnel to ${SSH_USER}@${SSH_HOST}"
  autossh -M 0 -f -N \
    -L "${LOCAL_RPC_PORT}:127.0.0.1:18443" \
    -i /tmp/tunnel_key \
    -o ServerAliveInterval=30 -o ServerAliveCountMax=3 \
    -o ExitOnForwardFailure=yes -o StrictHostKeyChecking=accept-new \
    "${SSH_USER}@${SSH_HOST}"

  echo "==> waiting for bitcoind RPC via tunnel"
  for _ in $(seq 1 30); do
    nc -z 127.0.0.1 "$LOCAL_RPC_PORT" && break
    sleep 1
  done
  nc -z 127.0.0.1 "$LOCAL_RPC_PORT" || { echo "ERROR: tunnel to bitcoind not reachable" >&2; exit 1; }
else
  : "${RPC_URL:?RPC_URL required in direct mode (e.g. http://host.docker.internal:18443)}"
  echo "==> using bitcoind RPC at ${RPC_URL}"
fi

mkdir -p "$DATABASE_URL" /etc/bsl /root/.ipc
cat > /etc/bsl/stack.env <<EOF
RPC_USER=$RPC_USER
RPC_PASS=$RPC_PASS
RPC_URL=$RPC_URL
WALLET_NAME=$FUND_WALLET
DATABASE_URL=$DATABASE_URL
PROVIDER_PORT=$PROVIDER_PORT
PROVIDER_AUTH_TOKEN=$PROVIDER_AUTH_TOKEN
ACTIVATION_HEIGHT=$ACTIVATION_HEIGHT
SNAPSHOT_LENGTH=$SNAPSHOT_LENGTH
MONITOR_SYNC_BATCH_SIZE=$MONITOR_SYNC_BATCH_SIZE
RUST_LOG=$RUST_LOG
FALLBACK_FEE_RATE_FILE=$DATABASE_URL/fallback_fee_rate
EOF
# Fallback fee rate of the provider in sat/vB, for a Bitcoin L1 node without a fee estimate: written
# once, in the database volume, so that an operator's change survives restarts
[ -f "$DATABASE_URL/fallback_fee_rate" ] || echo "${FALLBACK_FEE_RATE:-3}" > "$DATABASE_URL/fallback_fee_rate"
# ipc-cli operates on the subnet "as viewed by the parent", so the config entry is
# the parent id (e.g. /b4), not the full child subnet id; commands pass --subnet.
PARENT_ID="${SUBNET_ID%/*}"
[ -n "$PARENT_ID" ] || PARENT_ID="$SUBNET_ID"
cat > /root/.ipc/config.toml <<EOF
keystore_path = "~/.ipc"

[[subnets]]
id = "$PARENT_ID"

[subnets.config]
network_type = "btc"
provider_http = "http://127.0.0.1:${PROVIDER_PORT}/api"
auth_token = "$PROVIDER_AUTH_TOKEN"
EOF

# One fevm entry per L2 subnet with an RPC URL, for cross-subnet commands.
append_fevm_subnet() {
  local id="$1" base="$2"
  [ -n "$id" ] && [ -n "$base" ] && [ -n "$GATEWAY_ADDR" ] && [ -n "$REGISTRY_ADDR" ] || return 0
  cat >> /root/.ipc/config.toml <<EOF

[[subnets]]
id = "$id"

[subnets.config]
network_type = "fevm"
provider_http = "${base}${TOKEN}"
gateway_addr = "$GATEWAY_ADDR"
registry_addr = "$REGISTRY_ADDR"
EOF
  echo "  config.toml: added fevm entry for $id"
}
append_fevm_subnet "$SUBNET_ID"  "$URL"
append_fevm_subnet "$SUBNET_ID2" "$URL2"

# The validator key: a btc key of the ipc-cli wallet, created when the file is missing, exported
# for the provider, which signs join-ue, stake and unstake with it. The EOTS key and nonce seed
# of each subnet are made with `ipc-cli wallet new --wallet-type eots` and imported before the join.
VALIDATOR_SK=/root/.ipc/validator.sk
if [ ! -s "$VALIDATOR_SK" ]; then
  VALIDATOR_ADDR=$(ipc-cli wallet new --wallet-type btc | sed -n 's/^Created IPC wallet with address: //p')
  ipc-cli wallet export --wallet-type btc --address "$VALIDATOR_ADDR" --hex > "$VALIDATOR_SK"
fi
echo "VALIDATOR_KEY_DIR=/root/.ipc" >> /etc/bsl/stack.env
# The wallet address of the validator key, for `join-ue --from`.
VALIDATOR_ADDR=""
for addr in $(ipc-cli wallet list --wallet-type btc 2>/dev/null | sed -n 's/^Address: //p'); do
  if [ "$(ipc-cli wallet export --wallet-type btc --address "$addr" --hex)" = \
       "$(tr -d '[:space:]' < "$VALIDATOR_SK" | sed 's/^0x//')" ]; then
    VALIDATOR_ADDR=$addr
    break
  fi
done
echo "==> validator address: ${VALIDATOR_ADDR:-not in the ipc-cli wallet}"

echo "==> starting monitor"
monitor --env /etc/bsl/stack.env &
MON=$!

# The provider exits if the monitor has not created the DB yet: head start, then retry.
sleep 5

echo "==> starting provider"
PRV=""
for _ in $(seq 1 30); do
  provider --env /etc/bsl/stack.env &
  PRV=$!
  sleep 3
  kill -0 "$PRV" 2>/dev/null && break
  kill -0 "$MON" 2>/dev/null || { echo "ERROR: monitor exited during startup" >&2; exit 1; }
  PRV=""
done
[ -n "$PRV" ] && kill -0 "$PRV" 2>/dev/null \
  || { echo "ERROR: provider failed to start" >&2; kill "$MON" 2>/dev/null; exit 1; }

# Exit if either dies so Docker's restart policy restarts the whole container.
wait -n "$MON" "$PRV"
echo "ERROR: monitor or provider exited; shutting down" >&2
kill "$MON" "$PRV" 2>/dev/null || true
exit 1
