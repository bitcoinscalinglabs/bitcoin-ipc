//! The EOTS keys a provider holds: one per subnet, imported with its nonce seed into the key
//! directory.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bitcoin::secp256k1::XOnlyPublicKey;
use log::info;

use super::eots_signer::{EotsKeyFiles, EotsSigner, EotsSignerError};
use crate::ipc_lib::SubnetId;

pub type SharedSigner = Arc<Mutex<EotsSigner>>;

#[derive(Debug, thiserror::Error)]
pub enum EotsKeysError {
    #[error(transparent)]
    Signer(#[from] EotsSignerError),
    #[error("key directory {path}: {reason}")]
    Dir { path: PathBuf, reason: String },
    #[error("no EOTS key for subnet {0}: import it with `ipc-cli wallet import --wallet-type eots --subnet {0} --path <key file> --nonce-seed-path <seed file>`")]
    NoKey(SubnetId),
    #[error(
        "the provider holds an EOTS key for subnet {0}, to which its EOTS nonce commitments belong"
    )]
    Held(SubnetId),
}

/// The directory of the validator key file, which holds the files of each subnet: the current
/// directory for a bare file name.
pub fn key_dir(key_file: &Path) -> PathBuf {
    match key_file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The file `eots.<txid20>.<ext>` of `subnet_id` in `dir`.
pub fn subnet_file(dir: &Path, subnet_id: SubnetId, ext: &str) -> PathBuf {
    dir.join(format!("eots.{}.{ext}", hex::encode(subnet_id.txid20())))
}

/// Writes `contents` to `path`, complete and on disk before it appears there: through
/// `<path>.tmp`, synced, then renamed, and the directory synced. The file is readable by its
/// owner only.
pub fn write_durably(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let dir = key_dir(path);
    std::fs::create_dir_all(&dir)?;
    let mut name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("no file name"))?
        .to_os_string();
    name.push(".tmp");
    let tmp = dir.join(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(contents)?;
    sync_all(&file, &dir, SyncStep::File)?;
    std::fs::rename(&tmp, path)?;
    sync_all(&std::fs::File::open(&dir)?, &dir, SyncStep::Directory)?;
    Ok(())
}

/// The two syncs of `write_durably`: the file written, then its directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncStep {
    File,
    Directory,
}

/// Syncs `file`, in `dir`, to disk; a test fault for `step` fails it instead.
fn sync_all(file: &std::fs::File, _dir: &Path, _step: SyncStep) -> std::io::Result<()> {
    #[cfg(test)]
    sync_faults::check(_dir, _step)?;
    file.sync_all()
}

/// Test hook: makes a sync step of `write_durably` fail for the files of a directory.
#[cfg(test)]
pub mod sync_faults {
    pub use super::SyncStep;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static FAULTS: Mutex<Vec<(PathBuf, SyncStep)>> = Mutex::new(Vec::new());

    /// Every `step` sync in `dir` fails until `clear`.
    pub fn fail(dir: &Path, step: SyncStep) {
        FAULTS.lock().unwrap().push((dir.to_path_buf(), step));
    }

    pub fn clear(dir: &Path) {
        FAULTS.lock().unwrap().retain(|(d, _)| d != dir);
    }

    pub(super) fn check(dir: &Path, step: SyncStep) -> std::io::Result<()> {
        if FAULTS
            .lock()
            .unwrap()
            .iter()
            .any(|(d, s)| d == dir && *s == step)
        {
            return Err(std::io::Error::other(format!(
                "{step:?} sync failed (test fault)"
            )));
        }
        Ok(())
    }
}

/// The subnets with a file `eots.<txid20>.<ext>` in `dir`.
fn subnets_with_file(dir: &Path, ext: &str) -> Result<Vec<SubnetId>, EotsKeysError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(EotsKeysError::Dir {
                path: dir.to_path_buf(),
                reason: e.to_string(),
            })
        }
    };
    let mut subnets = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| EotsKeysError::Dir {
            path: dir.to_path_buf(),
            reason: e.to_string(),
        })?;
        let name = entry.file_name();
        let Some(txid20) = name
            .to_str()
            .and_then(|n| n.strip_prefix("eots."))
            .and_then(|n| n.strip_suffix(&format!(".{ext}")))
            .and_then(|n| hex::decode(n).ok())
            .and_then(|bytes| <[u8; 20]>::try_from(bytes).ok())
        else {
            continue;
        };
        subnets.push(SubnetId::from_txid20(&txid20));
    }
    subnets.sort();
    Ok(subnets)
}

pub struct EotsKeys {
    /// The key directory, which holds the files of each subnet
    dir: PathBuf,
    /// The key of each subnet, loaded at start and at the import
    by_subnet: Mutex<BTreeMap<SubnetId, SharedSigner>>,
}

impl EotsKeys {
    /// Loads the key of every subnet whose files are in `dir`.
    pub fn load(dir: PathBuf) -> Result<Self, EotsKeysError> {
        let mut by_subnet = BTreeMap::new();
        for subnet_id in subnets_with_file(&dir, "sk")? {
            let files = EotsKeyFiles::of_subnet(&dir, subnet_id);
            let signer = files.load()?.expect("the key file was listed");
            info!(
                "EOTS key {} of subnet {subnet_id} from {}",
                signer.pk_eots(),
                files.key.display()
            );
            by_subnet.insert(subnet_id, Arc::new(Mutex::new(signer)));
        }
        Ok(Self {
            dir,
            by_subnet: Mutex::new(by_subnet),
        })
    }

    /// Every key held, for the nonce trees built at start.
    pub fn signers(&self) -> Vec<SharedSigner> {
        let by_subnet = self.by_subnet.lock().expect("EOTS keys lock");
        by_subnet.values().cloned().collect()
    }

    /// The key of `subnet_id`.
    pub fn signer_of(&self, subnet_id: SubnetId) -> Result<SharedSigner, EotsKeysError> {
        let by_subnet = self.by_subnet.lock().expect("EOTS keys lock");
        by_subnet
            .get(&subnet_id)
            .cloned()
            .ok_or(EotsKeysError::NoKey(subnet_id))
    }

    /// Checks the EOTS key file `key` and the nonce seed file `seed` and stores both durably for
    /// `subnet_id`, refused when a key is held for the subnet. An error leaves the held keys as
    /// they were.
    pub fn import(
        &self,
        subnet_id: SubnetId,
        key: &Path,
        seed: &Path,
    ) -> Result<XOnlyPublicKey, EotsKeysError> {
        let mut by_subnet = self.by_subnet.lock().expect("EOTS keys lock");
        let files = EotsKeyFiles::of_subnet(&self.dir, subnet_id);
        if by_subnet.contains_key(&subnet_id) || files.key.exists() {
            return Err(EotsKeysError::Held(subnet_id));
        }
        let signer = files.import(key, seed)?;
        let pk_eots = signer.pk_eots();
        info!(
            "Imported EOTS key {pk_eots} of subnet {subnet_id} into {}",
            files.key.display()
        );
        by_subnet.insert(subnet_id, Arc::new(Mutex::new(signer)));
        Ok(pk_eots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::subnet;

    fn pk_of(signer: &SharedSigner) -> XOnlyPublicKey {
        signer.lock().unwrap().pk_eots()
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("eots."))
            .collect();
        names.sort();
        names
    }

    /// An EOTS key file and a nonce seed file made for the import, outside the key directory.
    fn made(dir: &Path, n: u8) -> (PathBuf, PathBuf) {
        let made = dir.join("made");
        std::fs::create_dir_all(&made).unwrap();
        let (key, seed) = (made.join(format!("{n}.sk")), made.join(format!("{n}.seed")));
        std::fs::write(&key, format!("{}\n", hex::encode([n; 32]))).unwrap();
        std::fs::write(&seed, hex::encode([n + 100; 32])).unwrap();
        (key, seed)
    }

    #[test]
    fn the_key_directory_of_a_bare_file_name_is_the_current_directory() {
        assert_eq!(key_dir(Path::new("validator.sk")), PathBuf::from("."));
        assert_eq!(
            key_dir(Path::new("keys/validator.sk")),
            PathBuf::from("keys")
        );
        assert_eq!(
            key_dir(Path::new("/root/.ipc/validator.sk")),
            PathBuf::from("/root/.ipc")
        );
        assert_eq!(subnets_with_file(Path::new(""), "sk").unwrap(), vec![]);
        assert!(subnets_with_file(Path::new("."), "sk").is_ok());
    }

    #[test]
    fn each_subnet_holds_its_imported_key_and_a_restart_loads_them() {
        crate::eth_utils::set_fvm_network();
        let dir = tempfile::tempdir().unwrap();
        let keys = EotsKeys::load(dir.path().to_path_buf()).unwrap();
        assert!(matches!(
            keys.signer_of(subnet(1)),
            Err(EotsKeysError::NoKey(_))
        ));
        let (key1, seed1) = made(dir.path(), 1);
        let (key2, seed2) = made(dir.path(), 2);
        let pk_first = keys.import(subnet(1), &key1, &seed1).unwrap();
        let pk_second = keys.import(subnet(2), &key2, &seed2).unwrap();
        assert_ne!(pk_first, pk_second);
        for (n, pk) in [(1, pk_first), (2, pk_second)] {
            let signer = keys.signer_of(subnet(n)).unwrap();
            assert_eq!(pk_of(&signer), pk);
            assert_eq!(*signer.lock().unwrap().seed().as_bytes(), [n + 100; 32]);
            let files = EotsKeyFiles::of_subnet(dir.path(), subnet(n));
            assert_eq!(
                files.key,
                dir.path().join(format!("eots.{}.sk", hex::encode([n; 20])))
            );
            assert_eq!(signer.lock().unwrap().key_path(), files.key);
            assert!(files.seed.exists());
        }
        assert_eq!(keys.signers().len(), 2);
        // One vote database opens once per process: the keys are dropped before the restart
        drop(keys);

        let restarted = EotsKeys::load(dir.path().to_path_buf()).unwrap();
        assert_eq!(restarted.signers().len(), 2);
        assert_eq!(pk_of(&restarted.signer_of(subnet(1)).unwrap()), pk_first);
        assert_eq!(pk_of(&restarted.signer_of(subnet(2)).unwrap()), pk_second);
        assert_eq!(
            *restarted
                .signer_of(subnet(2))
                .unwrap()
                .lock()
                .unwrap()
                .seed()
                .as_bytes(),
            [102; 32]
        );
        assert!(restarted.signer_of(subnet(3)).is_err());
        // The imported files are copies: their sources may go
        std::fs::remove_dir_all(dir.path().join("made")).unwrap();
        drop(restarted);
        assert_eq!(
            EotsKeys::load(dir.path().to_path_buf())
                .unwrap()
                .signers()
                .len(),
            2
        );
    }

    #[test]
    fn a_second_import_for_a_subnet_is_refused_and_changes_nothing() {
        crate::eth_utils::set_fvm_network();
        let dir = tempfile::tempdir().unwrap();
        let keys = EotsKeys::load(dir.path().to_path_buf()).unwrap();
        let (key1, seed1) = made(dir.path(), 1);
        let (key2, seed2) = made(dir.path(), 2);
        let pk_eots = keys.import(subnet(1), &key1, &seed1).unwrap();
        let before = file_names(dir.path());
        let contents = |ext| std::fs::read(subnet_file(dir.path(), subnet(1), ext)).unwrap();
        let (key_before, seed_before) = (contents("sk"), contents("seed"));
        for (key, seed) in [(&key2, &seed2), (&key1, &seed1)] {
            let refused = keys.import(subnet(1), key, seed);
            assert!(
                matches!(refused, Err(EotsKeysError::Held(id)) if id == subnet(1)),
                "{refused:?}"
            );
        }
        assert_eq!(pk_of(&keys.signer_of(subnet(1)).unwrap()), pk_eots);
        assert_eq!(file_names(dir.path()), before);
        assert_eq!(
            (contents("sk"), contents("seed")),
            (key_before, seed_before)
        );
        // Also after a restart
        drop(keys);
        let restarted = EotsKeys::load(dir.path().to_path_buf()).unwrap();
        assert!(matches!(
            restarted.import(subnet(1), &key2, &seed2),
            Err(EotsKeysError::Held(_))
        ));
        assert_eq!(pk_of(&restarted.signer_of(subnet(1)).unwrap()), pk_eots);
    }

    #[test]
    fn missing_unreadable_or_invalid_files_are_refused_and_change_nothing() {
        crate::eth_utils::set_fvm_network();
        let dir = tempfile::tempdir().unwrap();
        let keys = EotsKeys::load(dir.path().to_path_buf()).unwrap();
        let (key, seed) = made(dir.path(), 1);
        let bad = dir.path().join("bad");
        std::fs::create_dir(&bad).unwrap();
        let write = |name: &str, text: &str| {
            let path = bad.join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let missing = bad.join("missing");
        let unreadable = bad.clone(); // a directory reads as an error
        let not_hex = write("not_hex", &"zz".repeat(32));
        let short = write("short", &hex::encode([1u8; 31]));
        // Zero and the group order are no valid secret key
        let zero = write("zero", &hex::encode([0u8; 32]));
        let order = write(
            "order",
            "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141",
        );
        for (k, s) in [
            (&missing, &seed),
            (&key, &missing),
            (&unreadable, &seed),
            (&key, &unreadable),
            (&not_hex, &seed),
            (&key, &not_hex),
            (&short, &seed),
            (&key, &short),
            (&zero, &seed),
            (&order, &seed),
        ] {
            let refused = keys.import(subnet(1), k, s);
            assert!(
                matches!(refused, Err(EotsKeysError::Signer(_))),
                "{} {}: {refused:?}",
                k.display(),
                s.display()
            );
            assert!(keys.signer_of(subnet(1)).is_err());
            assert!(keys.signers().is_empty());
            assert!(
                !file_names(dir.path())
                    .iter()
                    .any(|n| n.ends_with(".sk") || n.ends_with(".seed")),
                "{:?}",
                file_names(dir.path())
            );
        }
        // The valid files import afterwards
        keys.import(subnet(1), &key, &seed).unwrap();
    }

    #[test]
    fn an_interrupted_import_does_not_stop_the_start() {
        crate::eth_utils::set_fvm_network();
        let dir = tempfile::tempdir().unwrap();
        let complete = format!("{}\n", hex::encode([5u8; 32]));
        // Stopped while writing the seed file
        std::fs::write(subnet_file(dir.path(), subnet(2), "seed.tmp"), "0123").unwrap();
        // Stopped between the seed file and the key file
        std::fs::write(subnet_file(dir.path(), subnet(3), "seed"), &complete).unwrap();
        // Stopped while writing the key file
        std::fs::write(subnet_file(dir.path(), subnet(4), "seed"), &complete).unwrap();
        std::fs::write(subnet_file(dir.path(), subnet(4), "sk.tmp"), "0123").unwrap();

        let keys = EotsKeys::load(dir.path().to_path_buf()).unwrap();
        assert!(keys.signers().is_empty(), "no key is complete");
        // The next import to each subnet stores its own key and seed
        for n in [2, 3, 4] {
            assert!(keys.signer_of(subnet(n)).is_err());
            let (key, seed) = made(dir.path(), n);
            keys.import(subnet(n), &key, &seed).unwrap();
            let signer = keys.signer_of(subnet(n)).unwrap();
            assert_eq!(*signer.lock().unwrap().seed().as_bytes(), [n + 100; 32]);
        }
        assert!(
            !file_names(dir.path()).iter().any(|n| n.ends_with(".tmp")),
            "{:?}",
            file_names(dir.path())
        );
        drop(keys);
        assert_eq!(
            EotsKeys::load(dir.path().to_path_buf())
                .unwrap()
                .signers()
                .len(),
            3
        );

        // A key file without its seed file is damage, not an interrupted import
        std::fs::write(subnet_file(dir.path(), subnet(5), "sk"), &complete).unwrap();
        let Err(damaged) = EotsKeys::load(dir.path().to_path_buf()) else {
            panic!("a key file without its seed file loads");
        };
        assert!(damaged.to_string().contains("seed"), "{damaged}");
    }

    #[test]
    fn a_failed_seed_publication_leaves_no_key_and_the_provider_starts() {
        crate::eth_utils::set_fvm_network();
        let dir = tempfile::tempdir().unwrap();
        let keys = EotsKeys::load(dir.path().to_path_buf()).unwrap();
        let (key, seed) = made(dir.path(), 6);
        // The seed cannot be published: a directory holds its temporary file's name
        let blocked = subnet_file(dir.path(), subnet(6), "seed.tmp");
        std::fs::create_dir(&blocked).unwrap();
        let Err(failed) = keys.import(subnet(6), &key, &seed) else {
            panic!("the key was stored without its seed");
        };
        assert!(failed.to_string().contains("seed"), "{failed}");
        assert!(
            !subnet_file(dir.path(), subnet(6), "sk").exists(),
            "no key without its seed"
        );
        assert!(!subnet_file(dir.path(), subnet(6), "seed").exists());
        assert!(keys.signers().is_empty());
        drop(keys);
        let restarted = EotsKeys::load(dir.path().to_path_buf()).unwrap();
        assert!(restarted.signers().is_empty());
        // The sync of the seed file fails: the same
        std::fs::remove_dir(&blocked).unwrap();
        sync_faults::fail(dir.path(), sync_faults::SyncStep::File);
        let Err(failed) = restarted.import(subnet(6), &key, &seed) else {
            panic!("the key was stored without a synced seed");
        };
        assert!(failed.to_string().contains("sync failed"), "{failed}");
        sync_faults::clear(dir.path());
        assert!(!subnet_file(dir.path(), subnet(6), "sk").exists());
        assert!(!subnet_file(dir.path(), subnet(6), "seed").exists());
        assert!(restarted.signer_of(subnet(6)).is_err());
        // Published, the key is complete
        restarted.import(subnet(6), &key, &seed).unwrap();
        assert!(subnet_file(dir.path(), subnet(6), "sk").exists());
        assert!(subnet_file(dir.path(), subnet(6), "seed").exists());
    }

    #[test]
    fn other_files_in_the_key_directory_are_ignored() {
        crate::eth_utils::set_fvm_network();
        let dir = tempfile::tempdir().unwrap();
        for name in ["validator.sk", "eots.sk", "eots.zz.sk", "eots.0011.sk"] {
            std::fs::write(dir.path().join(name), "00").unwrap();
        }
        let keys = EotsKeys::load(dir.path().to_path_buf()).unwrap();
        assert!(keys.signers().is_empty());
        let missing = EotsKeys::load(dir.path().join("none")).unwrap();
        assert!(missing.signers().is_empty());
    }
}
