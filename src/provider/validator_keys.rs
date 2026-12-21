//! The validator keys a provider holds, one per subnet, imported with `ipc-cli wallet import
//! --wallet-type btc --subnet <id> --path <key file>` and kept in one file of the key directory.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use bitcoin::secp256k1::{Secp256k1, SecretKey, XOnlyPublicKey};
use log::info;

use super::eots_keys::write_durably;
use super::eots_signer::{read_hex32, EotsSignerError};
use crate::ipc_lib::SubnetId;

/// The file of the key directory that holds the validator key of each subnet.
const KEYS_FILE: &str = "validator_keys.json";

#[derive(Debug, thiserror::Error)]
pub enum ValidatorKeysError {
    #[error(transparent)]
    KeyFile(#[from] EotsSignerError),
    #[error("validator keys file {path}: {reason}")]
    Store { path: PathBuf, reason: String },
    #[error("no validator key for subnet {0}: import it with `ipc-cli wallet import --wallet-type btc --subnet {0} --path <key file>`")]
    NoKey(SubnetId),
}

pub struct ValidatorKeys {
    file: PathBuf,
    keys: RwLock<BTreeMap<SubnetId, SecretKey>>,
}

impl ValidatorKeys {
    /// Loads the keys stored in `dir`, none when it holds no keys file.
    pub fn load(dir: &Path) -> Result<Self, ValidatorKeysError> {
        let file = dir.join(KEYS_FILE);
        let store = |reason: String| ValidatorKeysError::Store {
            path: file.clone(),
            reason,
        };
        let keys = match std::fs::read(&file) {
            Ok(bytes) => {
                let stored: BTreeMap<SubnetId, String> =
                    serde_json::from_slice(&bytes).map_err(|e| store(e.to_string()))?;
                stored
                    .into_iter()
                    .map(|(id, hex_key)| {
                        let key = hex::decode(&hex_key)
                            .ok()
                            .and_then(|bytes| SecretKey::from_slice(&bytes).ok())
                            .ok_or_else(|| store(format!("invalid key of subnet {id}")))?;
                        info!("Validator key {} of subnet {id}", x_only(&key));
                        Ok((id, key))
                    })
                    .collect::<Result<_, ValidatorKeysError>>()?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(store(e.to_string())),
        };
        Ok(Self {
            file,
            keys: RwLock::new(keys),
        })
    }

    /// Checks `key_file` and stores its key for `subnet_id`, replacing any key held for it. An
    /// error leaves the held keys as they were.
    pub fn import(
        &self,
        subnet_id: SubnetId,
        key_file: &Path,
    ) -> Result<XOnlyPublicKey, ValidatorKeysError> {
        let key = SecretKey::from_slice(&read_hex32(key_file)?).map_err(|e| {
            EotsSignerError::KeyFile {
                path: key_file.to_path_buf(),
                reason: e.to_string(),
            }
        })?;
        let mut keys = self.keys.write().expect("validator keys lock");
        let mut updated = keys.clone();
        updated.insert(subnet_id, key);
        let stored: BTreeMap<SubnetId, String> = updated
            .iter()
            .map(|(id, key)| (*id, hex::encode(key.secret_bytes())))
            .collect();
        let json = serde_json::to_vec_pretty(&stored).expect("serializable keys");
        write_durably(&self.file, &json).map_err(|e| ValidatorKeysError::Store {
            path: self.file.clone(),
            reason: e.to_string(),
        })?;
        *keys = updated;
        let pubkey = x_only(&key);
        info!("Imported validator key {pubkey} of subnet {subnet_id}");
        Ok(pubkey)
    }

    /// The validator key of `subnet_id`.
    pub fn of_subnet(
        &self,
        subnet_id: SubnetId,
    ) -> Result<(XOnlyPublicKey, SecretKey), ValidatorKeysError> {
        let keys = self.keys.read().expect("validator keys lock");
        let key = keys
            .get(&subnet_id)
            .ok_or(ValidatorKeysError::NoKey(subnet_id))?;
        Ok((x_only(key), *key))
    }
}

fn x_only(key: &SecretKey) -> XOnlyPublicKey {
    key.x_only_public_key(&Secp256k1::signing_only()).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{pubkey, secret, subnet};

    fn key_file(dir: &Path, name: &str, contents: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn imported_keys_sign_at_once_and_after_a_restart_without_the_key_files() {
        let dir = tempfile::tempdir().unwrap();
        let sources = tempfile::tempdir().unwrap();
        let keys = ValidatorKeys::load(dir.path()).unwrap();
        for n in [1, 2] {
            let file = key_file(
                sources.path(),
                &format!("{n}.sk"),
                &hex::encode(secret(n).secret_bytes()),
            );
            assert_eq!(keys.import(subnet(n), &file).unwrap(), pubkey(n));
            assert_eq!(keys.of_subnet(subnet(n)).unwrap(), (pubkey(n), secret(n)));
        }
        drop(keys);
        sources.close().unwrap();

        let restarted = ValidatorKeys::load(dir.path()).unwrap();
        for n in [1, 2] {
            assert_eq!(
                restarted.of_subnet(subnet(n)).unwrap(),
                (pubkey(n), secret(n))
            );
        }
    }

    #[test]
    fn key_file_of_64_hex_characters_in_either_case_is_imported() {
        for contents in ["ab".repeat(32), "AB".repeat(32)] {
            let dir = tempfile::tempdir().unwrap();
            let source = key_file(dir.path(), "source.key", &contents);
            let keys = ValidatorKeys::load(dir.path()).unwrap();
            let expected = SecretKey::from_slice(&[0xab; 32]).unwrap();

            assert_eq!(keys.import(subnet(1), &source).unwrap(), x_only(&expected));
            assert_eq!(
                keys.of_subnet(subnet(1)).unwrap(),
                (x_only(&expected), expected)
            );
        }
    }

    #[test]
    fn rejected_key_file_leaves_the_held_keys_unchanged() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::os::unix::process::CommandExt;

        let dir = tempfile::tempdir().unwrap();
        // Root reads a file without read permission: run as an unprivileged user
        if dir.path().metadata().unwrap().uid() == 0 {
            let name = format!(
                "{}::rejected_key_file_leaves_the_held_keys_unchanged",
                module_path!().split_once("::").unwrap().1
            );
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name])
                .uid(65534)
                .gid(65534)
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let good = key_file(
            dir.path(),
            "s.sk",
            &format!("0x{}\n", hex::encode(secret(1).secret_bytes())),
        );
        let keys = ValidatorKeys::load(dir.path()).unwrap();
        keys.import(subnet(1), &good).unwrap();

        let directory = dir.path().join("a-directory");
        std::fs::create_dir(&directory).unwrap();
        let no_permission = key_file(
            dir.path(),
            "no-permission.sk",
            &hex::encode(secret(2).secret_bytes()),
        );
        std::fs::set_permissions(&no_permission, std::fs::Permissions::from_mode(0o0)).unwrap();
        assert_eq!(
            std::fs::read(&no_permission).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        let bad_files = [
            ("missing file", dir.path().join("missing.sk")),
            ("directory", directory),
            ("file without read permission", no_permission),
            (
                "non-hex characters",
                key_file(dir.path(), "not-hex.sk", &"zz".repeat(32)),
            ),
            (
                "62 hex characters",
                key_file(dir.path(), "62.sk", &"01".repeat(31)),
            ),
            (
                "63 hex characters",
                key_file(dir.path(), "63.sk", &"1".repeat(63)),
            ),
            (
                "65 hex characters",
                key_file(dir.path(), "65.sk", &"1".repeat(65)),
            ),
            (
                "zero secret key",
                key_file(dir.path(), "zero.sk", &"00".repeat(32)),
            ),
            (
                "secret key above the curve order",
                key_file(dir.path(), "above.sk", &"ff".repeat(32)),
            ),
        ];
        for (name, bad) in &bad_files {
            for id in [subnet(1), subnet(2)] {
                assert!(keys.import(id, bad).is_err(), "{name} imported");
            }
        }

        for held in [keys, ValidatorKeys::load(dir.path()).unwrap()] {
            assert_eq!(held.of_subnet(subnet(1)).unwrap(), (pubkey(1), secret(1)));
            assert!(matches!(
                held.of_subnet(subnet(2)),
                Err(ValidatorKeysError::NoKey(id)) if id == subnet(2)
            ));
        }
    }

    #[test]
    fn importing_again_replaces_the_key_of_that_subnet_only() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ValidatorKeys::load(dir.path()).unwrap();
        let source = key_file(
            dir.path(),
            "source.key",
            &hex::encode(secret(1).secret_bytes()),
        );
        keys.import(subnet(1), &source).unwrap();
        keys.import(subnet(2), &source).unwrap();
        std::fs::write(&source, hex::encode(secret(2).secret_bytes())).unwrap();

        assert_eq!(keys.import(subnet(1), &source).unwrap(), pubkey(2));
        for held in [&keys, &ValidatorKeys::load(dir.path()).unwrap()] {
            assert_eq!(held.of_subnet(subnet(1)).unwrap().1, secret(2));
            assert_eq!(held.of_subnet(subnet(2)).unwrap().1, secret(1));
        }
    }

    #[test]
    fn subnet_without_a_key_fails_and_other_subnets_keep_their_keys() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ValidatorKeys::load(dir.path()).unwrap();
        assert!(matches!(
            keys.of_subnet(subnet(1)),
            Err(ValidatorKeysError::NoKey(_))
        ));

        let first = key_file(dir.path(), "1.sk", &hex::encode(secret(1).secret_bytes()));
        let second = key_file(dir.path(), "2.sk", &hex::encode(secret(2).secret_bytes()));
        keys.import(subnet(1), &first).unwrap();
        keys.import(subnet(2), &second).unwrap();

        assert_eq!(keys.of_subnet(subnet(1)).unwrap(), (pubkey(1), secret(1)));
        assert_eq!(keys.of_subnet(subnet(2)).unwrap(), (pubkey(2), secret(2)));
        assert!(matches!(
            keys.of_subnet(subnet(3)),
            Err(ValidatorKeysError::NoKey(id)) if id == subnet(3)
        ));
    }
}
