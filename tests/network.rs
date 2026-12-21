//! The network is a process-wide setting, so this test runs in its own test binary.

use std::str::FromStr;

use bitcoin_ipc::SubnetId;

#[test]
fn subnet_ids_on_signet_start_with_b3() {
    std::env::set_var("NETWORK", "signet");
    assert_eq!(bitcoin_ipc::network(), bitcoin::Network::Signet);

    let id = SubnetId::default().to_string();
    assert!(id.starts_with("/b3/"), "{id}");
    assert_eq!(SubnetId::from_str(&id).unwrap().to_string(), id);
    assert!(SubnetId::from_str(&id.replacen("/b3/", "/b4/", 1)).is_err());
}
