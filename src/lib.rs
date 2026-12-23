use std::str::FromStr;
use std::sync::LazyLock;

use bitcoin::{FeeRate, Network};

pub mod bitcoin_utils;
pub mod collateral;
pub mod db;
pub mod easy_tester;
pub mod eots;
pub mod epochs;
pub mod eth_utils;
pub mod fund_utxos;
pub mod ipc_lib;
pub mod multisig;
pub mod provider;
pub mod slash;

pub mod rewards;

pub mod wallet;

#[cfg(test)]
mod test_sizes;
#[cfg(test)]
mod test_utils;

// Temporary re-exports
pub use ipc_lib::prelude::*;

/// Deployment settings, read once from the environment.
struct Settings {
    network: Network,
    confirmations: u64,
    start_height: u64,
    database_size_gib: usize,
}

static SETTINGS: LazyLock<Settings> = LazyLock::new(|| Settings {
    network: env_setting("NETWORK", Network::Regtest),
    confirmations: env_setting("CONFIRMATIONS", 0),
    start_height: env_setting("START_HEIGHT", 0),
    database_size_gib: env_setting("DATABASE_SIZE_GIB", 10),
});

/// The value of environment variable `name`, `default` when unset or empty.
fn env_setting<T: FromStr>(name: &str, default: T) -> T {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => value
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("{name} has an invalid value: {value}")),
        _ => default,
    }
}

/// Bitcoin L1 network of the deployment.
pub fn network() -> Network {
    SETTINGS.network
}

/// A Bitcoin block is final once at least this many Bitcoin blocks are on top of it.
pub fn confirmations() -> u64 {
    SETTINGS.confirmations
}

/// Bitcoin height at which a monitor with no processed Bitcoin block starts.
pub fn start_height() -> u64 {
    SETTINGS.start_height
}

/// Size limit of the monitor's database in GiB, the same for the monitor and the provider.
pub fn database_size_gib() -> usize {
    SETTINGS.database_size_gib
}

/// The fallback fee rate in sat/vB: the whole number in the file named by `FALLBACK_FEE_RATE_FILE`,
/// read at each use, none without the file.
pub fn fallback_fee_rate() -> Option<u64> {
    let path = std::env::var("FALLBACK_FEE_RATE_FILE").ok()?;
    let value = std::fs::read_to_string(&path).ok()?;
    let rate = value.trim().parse().ok();
    if rate.is_none() {
        log::error!("{path} holds no whole number of sat/vB: {value}");
    }
    rate
}

/// Subnet id prefix of the Bitcoin L1 network.
pub fn l1_name() -> &'static str {
    match network() {
        Network::Bitcoin => "/b1",
        Network::Testnet => "/b2",
        Network::Testnet4 => "/b22",
        Network::Signet => "/b3",
        Network::Regtest => "/b4",
        _ => panic!("Unsupported network"),
    }
}

/// Fee rate of the tests.
pub const TEST_FEE_RATE: FeeRate = FeeRate::from_sat_per_vb_unchecked(10);
/// A fee rate above it, in sat/vB, needs the sender's confirmation.
pub const HIGH_FEE_RATE: u64 = 100;
/// A fee above it needs the sender's confirmation.
pub const HIGH_FEE: bitcoin::Amount = bitcoin::Amount::from_sat(10_000_000);
/// After activation, a join at one of the last `NEAR_CUTOFF_BLOCKS` Bitcoin blocks of an epoch
/// needs the validator's confirmation.
pub const NEAR_CUTOFF_BLOCKS: u64 = 5;

/// Name of the wallet used to store the subnet validator multisig addresses
pub const WATCHONLY_WALLET_SUFFIX: &str = "_subnets_watchonly";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_default_to_regtest_without_confirmations_from_height_zero() {
        assert_eq!(network(), Network::Regtest);
        assert_eq!(confirmations(), 0);
        assert_eq!(start_height(), 0);
    }

    #[test]
    fn regtest_subnet_id_prefix_is_b4() {
        assert_eq!(l1_name(), "/b4");
    }

    /// Runs in a child process without environment: other tests set `FALLBACK_FEE_RATE_FILE`.
    #[test]
    fn the_fallback_fee_rate_has_no_default() {
        const CHILD: &str = "FALLBACK_FEE_RATE_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(fallback_fee_rate(), None);
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::the_fallback_fee_rate_has_no_default"])
            .env_clear()
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }
}
