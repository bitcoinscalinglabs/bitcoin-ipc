#!/bin/bash
set -e

# Bootstrap Subnet A locally (run inside the container):
# - Creates a subnet (via validator1 provider), mines blocks, has validators 1-4 join with join-ue, funds it, mines more, and prints subnet state.

API_HOST="127.0.0.1"

VAL1_PORT=3030
VAL2_PORT=3031
VAL3_PORT=3032
VAL4_PORT=3033

VAL1_BEARER_TOKEN="validator1_auth_token"
VAL2_BEARER_TOKEN="validator2_auth_token"
VAL3_BEARER_TOKEN="validator3_auth_token"
VAL4_BEARER_TOKEN="validator4_auth_token"

VAL1_API_URL="http://${API_HOST}:${VAL1_PORT}/api"
VAL2_API_URL="http://${API_HOST}:${VAL2_PORT}/api"
VAL3_API_URL="http://${API_HOST}:${VAL3_PORT}/api"
VAL4_API_URL="http://${API_HOST}:${VAL4_PORT}/api"

# join-ue: epochs of EPOCH_LENGTH Bitcoin blocks that the collateral seats the validator
EPOCHS=533
# EOTS nonce commitment covers subnet block heights 1 to this count
EOTS_NONCE_COUNT=500000

# Fixed collateral amounts
COLLATERAL1=200000000
COLLATERAL2=110000000
COLLATERAL3=150000000
COLLATERAL4=180000000

# Fixed fund amounts
FUND1=210000000
FUND2=220000000
FUND3=230000000
FUND4=240000000
FUND_USER=200000000

# Runs curl with the given arguments against the provider. A refusal while the provider's monitor
# has not processed the Bitcoin block at tip - CONFIRMATIONS - 1 (-32004) is sent again once a second,
# until 30 seconds after the first request, as ipc-cli does.
provider_post() {
  local deadline=$((SECONDS + 30)) resp status
  while :; do
    status=0
    resp=$(curl "$@") || status=$?
    if [ "$(jq -r '.error.code? // empty' <<<"$resp" 2>/dev/null)" != "-32004" ] || [ "$SECONDS" -ge "$deadline" ]; then
      printf '%s\n' "$resp"
      return "$status"
    fi
    sleep 1
  done
}

# Runs the given command once a second until it succeeds. Stops the script when the provider's
# monitor has not shown `what` after WAIT_TIMEOUT seconds (default 120).
wait_until() {
  local what=$1 timeout=${WAIT_TIMEOUT:-120}
  local deadline=$((SECONDS + timeout))
  shift
  until "$@"; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "Error: the provider's monitor has not shown ${what} after ${timeout} seconds" >&2
      exit 1
    fi
    sleep 1
  done
}

# Succeeds when the provider at URL $1 (bearer $2) answers method $3 with params $4 and the
# response passes the jq test $5.
provider_shows() {
  curl -s -X POST "$1" -H "Content-Type: application/json" -H "Authorization: Bearer $2" \
    -d "{\"jsonrpc\": \"2.0\", \"method\": \"$3\", \"params\": $4, \"id\": 1}" |
    jq -e "$5" > /dev/null 2>&1
}

rpc_post_raw_or_die() {
  local label="$1"
  local api_url="$2"
  local bearer="$3"
  local payload="$4"

  local resp=""
  if ! resp=$(provider_post -sS --fail-with-body -X POST "$api_url" \
    -H "Content-Type: application/json" \
    -H "Authorization: Bearer $bearer" \
    -d "$payload"); then
    echo "Error: ${label} request failed" >&2
    if [ -n "$resp" ]; then
      echo "$resp" >&2
    fi
    exit 1
  fi

  # Successful HTTP response. Try to parse JSON to detect JSON-RPC errors.
  if ! echo "$resp" | jq -e . >/dev/null 2>&1; then
    echo "Error: ${label} returned non-JSON/invalid JSON response" >&2
    echo "$resp" >&2
    exit 1
  else
    if echo "$resp" | jq -e '.error != null' >/dev/null 2>&1; then
      echo "Error: ${label} returned JSON-RPC error" >&2
      echo "$resp" | jq >&2
      exit 1
    fi
  fi

  printf '%s' "$resp"
}

# 1. Create the subnet and record the subnet ID in a variable
echo "Calling createsubnet..."
CREATE_PAYLOAD=$(cat <<'JSON'
{
  "jsonrpc": "2.0",
  "method": "createsubnet",
  "params": {
    "min_validator_stake": 100000000,
    "power_unit_exponent": 7,
    "min_validators": 4,
    "bottomup_check_period": 30,
    "active_validators_limit": 10,
    "min_cross_msg_fee": 10,
    "whitelist": [
      "5f0dfed3a527ac740c7d4a594cd3aa1059a936187399fc49e3fc6ea6ae177268",
      "b15f99928f2478a10c5739a03f5495d342e77352d624e7cc8ebfbded544f9ac0",
      "851c1bda327584479e98a7c28ea7adc097d290efd105310bcf714231bb99faf4",
      "b45fd52573e8e6bfe0aff82fb228e887fdd92210fe0952ae65a59080fec7e529"
    ],
    "epoch_length": 90,
    "min_timeout": 1,
    "max_timeout": 2000,
    "min_deposit": 330,
    "kill_vote_period": 36,
    "kill_delay_period": 5
  },
  "id": 1
}
JSON
)

# echo "curl -s -X POST \"$VAL1_API_URL\" \\"
# echo "  -H \"Content-Type: application/json\" \\"
# echo "  -H \"Authorization: Bearer $VAL1_BEARER_TOKEN\" \\"
# echo "  -d '$CREATE_PAYLOAD'"

CREATE_OUTPUT=$(rpc_post_raw_or_die "createsubnet" "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" "$CREATE_PAYLOAD")

# echo "$CREATE_OUTPUT" | jq

SUBNET_ID=$(echo "$CREATE_OUTPUT" | jq -r '.result.subnet_id // empty')
if [ -z "$SUBNET_ID" ] || [ "$SUBNET_ID" = "null" ]; then
  echo "Error: createsubnet returned empty subnet_id" >&2
  echo "$CREATE_OUTPUT" | jq >&2 || echo "$CREATE_OUTPUT" >&2
  exit 1
fi
echo "Created subnet: $SUBNET_ID"

# 2. Mine a block
bitcoin-cli generatetoaddress 1 "$(bitcoin-cli -rpcwallet=default getnewaddress)" > /dev/null
BLOCK_NUM=$(bitcoin-cli getblockcount)
BLOCK_HASH=$(bitcoin-cli getblockhash "$BLOCK_NUM")
echo "Subnet created in block number ${BLOCK_NUM} (hash: ${BLOCK_HASH})"

# Record creation metadata for later (we add config entries at the end)
SUBNET_CREATED_AT=$(date -u +"%Y-%m-%d %H:%M:%SZ")
SUBNET_CREATED_HEIGHT="$BLOCK_NUM"

# 3. Join the subnet with 4 validators using fixed collateral amounts and per-validator bearer token/port
join_ue() {
    local name=$1
    local api_url=$2
    local bearer=$3
    local collateral=$4
    local ip=$5
    local pubkey=$6

    wait_until "subnet $SUBNET_ID at the provider of ${name}" \
      provider_shows "$api_url" "$bearer" getgenesisinfo "{\"subnet_id\": \"$SUBNET_ID\"}" '.result != null'
    local payload
    payload=$(cat <<JSON
{
  "jsonrpc": "2.0",
  "method": "joinsubnet",
  "params": {
    "subnet_id": "$SUBNET_ID",
    "collateral": $collateral,
    "ip": "$ip",
    "backup_address": "bcrt1q3fznspr3e02artm9df7tk827a2xhny2m4zzr6n",
    "pubkey": "$pubkey",
    "epochs": $EPOCHS,
    "eots_nonce_start": 1,
    "eots_nonce_count": $EOTS_NONCE_COUNT
  },
  "id": 1
}
JSON
)
    # The provider signs the join with the validator key of the subnet, imported from the key file
    ipc-cli --config-path "/root/.ipc/${name}/config.toml" wallet import --wallet-type btc --subnet "$SUBNET_ID" \
      --path "/root/.ipc/${name}/validator.sk" || { echo "Error: import of the validator key (${name}) failed" >&2; exit 1; }
    # The validator makes the EOTS key and nonce seed of the subnet and gives them to its provider
    local eots="/root/.ipc/${name}/${SUBNET_ID##*/}.eots"
    ipc-cli --config-path "/root/.ipc/${name}/config.toml" wallet new --wallet-type eots \
      --path "${eots}.sk" --nonce-seed-path "${eots}.seed" || { echo "Error: EOTS key generation (${name}) failed" >&2; exit 1; }
    ipc-cli --config-path "/root/.ipc/${name}/config.toml" wallet import --wallet-type eots --subnet "$SUBNET_ID" \
      --path "${eots}.sk" --nonce-seed-path "${eots}.seed" || { echo "Error: import of the EOTS key (${name}) failed" >&2; exit 1; }
    echo "Calling joinsubnet (join-ue) for ${name}..."
    # Captured before jq so that a failed join stops the script (rpc_post_raw_or_die prints the error to stderr)
    local out
    out=$(rpc_post_raw_or_die "joinsubnet (${name})" "$api_url" "$bearer" "$payload") || exit 1
    echo "$out" | jq
}

join_ue validator1 "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" "$COLLATERAL1" "66.222.44.55:8080" "5f0dfed3a527ac740c7d4a594cd3aa1059a936187399fc49e3fc6ea6ae177268"
join_ue validator2 "$VAL2_API_URL" "$VAL2_BEARER_TOKEN" "$COLLATERAL2" "66.222.44.55:8081" "851c1bda327584479e98a7c28ea7adc097d290efd105310bcf714231bb99faf4"
join_ue validator3 "$VAL3_API_URL" "$VAL3_BEARER_TOKEN" "$COLLATERAL3" "66.222.44.55:8082" "b15f99928f2478a10c5739a03f5495d342e77352d624e7cc8ebfbded544f9ac0"
join_ue validator4 "$VAL4_API_URL" "$VAL4_BEARER_TOKEN" "$COLLATERAL4" "66.222.44.55:8083" "b45fd52573e8e6bfe0aff82fb228e887fdd92210fe0952ae65a59080fec7e529"

# 4. Mine another block
bitcoin-cli generatetoaddress 1 "$(bitcoin-cli -rpcwallet=default getnewaddress)" > /dev/null
wait_until "the bootstrap of subnet $SUBNET_ID" \
  provider_shows "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" getsubnet "{\"subnet_id\": \"$SUBNET_ID\"}" '.result != null'
BLOCK_NUM=$(bitcoin-cli getblockcount)
BLOCK_HASH=$(bitcoin-cli getblockhash "$BLOCK_NUM")
echo "Subnet bootstrapped in block number ${BLOCK_NUM} (hash: ${BLOCK_HASH})"

fund_subnet() {
    local api_url=$1
    local bearer=$2
    local subnet_id=$3
    local eth_address=$4
    local amount=$5

    local payload
    payload=$(cat <<JSON
{
  "jsonrpc": "2.0",
  "method": "fundsubnet",
  "params": {
    "subnet_id": "$subnet_id",
    "amount": $amount,
    "address": "$eth_address"
  },
  "id": 1
}
JSON
)
    rpc_post_raw_or_die "fundsubnet (${eth_address})" "$api_url" "$bearer" "$payload" > /dev/null

    echo "Funded subnet with $amount satoshis to address $eth_address"
}

# 5. Fund the subnet with fixed amounts (use validator1 provider)
echo "Calling fund_subnet for validator1..."
fund_subnet "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" "$SUBNET_ID" "0x27B60D9f71D6806cCa7D5A92b391093FE100f8e8" "$FUND1"
echo "Calling fund_subnet for validator2..."
fund_subnet "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" "$SUBNET_ID" "0xd9c4C92CA843a53bff146C79B5D32Ca4b9321414" "$FUND2"
echo "Calling fund_subnet for validator3..."
fund_subnet "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" "$SUBNET_ID" "0x646Aed5404567ae15648E9b9B0004cbAfb126949" "$FUND3"
echo "Calling fund_subnet for validator4..."
fund_subnet "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" "$SUBNET_ID" "0xbce2f194e9628e6ae06fa0d85dd57cd5579213bf" "$FUND4"
echo "Calling fund_subnet for user1..."
fund_subnet "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" "$SUBNET_ID" "0x005e05dd763dd125473f8889726f7c305e50fcae" "$FUND_USER"
echo "Calling fund_subnet for user2..."
fund_subnet "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" "$SUBNET_ID" "0xa78bc5d61e0da3c2d96e29a495f4e358d8d2218d" "$FUND_USER"

# 6. Mine one more blocks
bitcoin-cli generatetoaddress 1 "$(bitcoin-cli -rpcwallet=default getnewaddress)" > /dev/null
BLOCK_NUM=$(bitcoin-cli getblockcount)
BLOCK_HASH=$(bitcoin-cli getblockhash "$BLOCK_NUM")
wait_until "Bitcoin block $BLOCK_NUM processed" \
  provider_shows "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" getconfirmedcount '[]' ".result >= $BLOCK_NUM"
echo "Subnet funded in block number ${BLOCK_NUM} (hash: ${BLOCK_HASH})"

bitcoin-cli generatetoaddress 2 "$(bitcoin-cli -rpcwallet=default getnewaddress)" > /dev/null

# 7. Retrieve and print the subnet state (use validator1 provider)
echo "Subnet state:"
echo "Calling getsubnet..."
GETSUBNET_PAYLOAD=$(cat <<JSON
{
  "jsonrpc": "2.0",
  "method": "getsubnet",
  "params": {
    "subnet_id": "$SUBNET_ID"
  },
  "id": 1
}
JSON
)
rpc_post_raw_or_die "getsubnet" "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" "$GETSUBNET_PAYLOAD" | jq

# A rejected join-ue shows only in the monitor log: the four joins must have recorded four EOTS keys
echo "Calling geteotskeys..."
GETEOTSKEYS_PAYLOAD=$(cat <<JSON
{
  "jsonrpc": "2.0",
  "method": "geteotskeys",
  "params": {
    "subnet_id": "$SUBNET_ID"
  },
  "id": 1
}
JSON
)
EOTS_KEYS=$(rpc_post_raw_or_die "geteotskeys" "$VAL1_API_URL" "$VAL1_BEARER_TOKEN" "$GETEOTSKEYS_PAYLOAD")
echo "$EOTS_KEYS" | jq
if [ "$(echo "$EOTS_KEYS" | jq '[.result[].pk_eots] | unique | length')" -ne 4 ]; then
  echo "Error: expected 4 distinct EOTS keys, see the monitor logs" >&2
  exit 1
fi

# Add subnet configuration entry to all IPC config files (end of script)
# Subnet A: validator1=8545, validator2=8645, validator3=8745, validator4=8845, validator5=8945, users=8545
get_subnet_a_port() {
  case "$1" in
    *validator1*) echo "8545" ;;
    *validator2*) echo "8645" ;;
    *validator3*) echo "8745" ;;
    *validator4*) echo "8845" ;;
    *validator5*) echo "8945" ;;
    *) echo "8545" ;;  # config.toml, user1, user2
  esac
}

CONFIG_FILES=(
  /root/.ipc/config.toml
  /root/.ipc/validator1/config.toml
  /root/.ipc/validator2/config.toml
  /root/.ipc/validator3/config.toml
  /root/.ipc/validator4/config.toml
  /root/.ipc/validator5/config.toml
  /root/.ipc/user1/config.toml
  /root/.ipc/user2/config.toml
)

echo "Adding subnet configuration to:"
for f in "${CONFIG_FILES[@]}"; do
  echo "  - $f"
done

for f in "${CONFIG_FILES[@]}"; do
  if [ ! -f "$f" ]; then
    echo "Error: config file not found: $f" >&2
    exit 1
  fi
  PORT=$(get_subnet_a_port "$f")
  cat >> "$f" <<EOF

# Subnet A. Created on ${SUBNET_CREATED_AT} at height ${SUBNET_CREATED_HEIGHT}
[[subnets]]
id = "${SUBNET_ID}"

[subnets.config]
network_type = "fevm"
provider_http = "http://${HOST_ADDR:-host.docker.internal}:${PORT}/"
gateway_addr = "0x77aa40b105843728088c0132e43fc44348881da8"
registry_addr = "0x74539671a1d2f1c8f200826baba665179f53a1b7"
EOF
done
echo "Configuration added successfully."

# Print an export command so you can easily set SUBNET_ID in your current shell.
echo "Run the following to export SUBNET_ID in your current shell:"
echo "export SUBNET_ID=\"$SUBNET_ID\""