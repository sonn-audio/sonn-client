//! The keys this device's Sendspin clients connect with.
//!
//! Sendspin has no unencrypted transport any more, and on the encrypted one a client is known by
//! its public key: the `client_id` is no longer a string the client picks, or one the server
//! hands out. So every player and source this device runs gets a keypair of its own, made once
//! and kept next to the config. Lose the file and the server sees a device it has never met.
//!
//! The server still names its players and sources by the ids it assigned. Those stay what this
//! client is configured by; the key's id is reported next to each, so the server can tell which
//! connection belongs to which of them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{anyhow, Result};
use sendspin::noise::trust_store::{PairingConfig, PairingStore};
use sendspin::noise::{load_or_create_identity, FilePairingStore};
use sendspin::protocol::client::EncryptionSettings;
use sha2::{Digest, Sha256};

static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();

/// The wire id of every client whose keys were loaded, so asking for one again reads no file.
static IDS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// Keep the keys next to the config file at `config_path`. Called once, at startup.
pub fn init(config_path: &Path) {
    let directory = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sendspin");
    let _ = DIRECTORY.set(directory);
}

/// What one Sendspin client connects with.
pub struct Keys {
    pub settings: EncryptionSettings,
    /// The `client_id` the server sees on the wire: this client's public key.
    pub sendspin_id: String,
}

/// The keys of the client the server configured as `client_id`, made on first use.
pub fn for_client(client_id: &str) -> Result<Keys> {
    let directory = DIRECTORY
        .get()
        .ok_or_else(|| anyhow!("the sendspin key directory was never set"))?;
    let stem = file_stem(client_id);
    let identity = load_or_create_identity(directory.join(format!("{stem}.key")))
        .map_err(|err| anyhow!("sendspin identity for {client_id}: {err}"))?;
    let store = FilePairingStore::open(directory.join(format!("{stem}.pairing.json")))
        .map_err(|err| anyhow!("sendspin pairing store for {client_id}: {err}"))?;

    // This device is taken on by its server over the client API, not paired over Sendspin, so
    // the server it plays for is an unpaired one. Without this no server would activate a role.
    let config = store
        .pairing_config()
        .map_err(|err| anyhow!("sendspin pairing config for {client_id}: {err}"))?;
    if !config.unpaired_access {
        store
            .set_pairing_config(PairingConfig {
                unpaired_access: true,
                ..config
            })
            .map_err(|err| anyhow!("sendspin pairing config for {client_id}: {err}"))?;
    }

    let sendspin_id = identity.client_id();
    if let Ok(mut ids) = IDS.lock() {
        ids.get_or_insert_with(HashMap::new)
            .insert(client_id.to_string(), sendspin_id.clone());
    }
    Ok(Keys {
        settings: EncryptionSettings::with_store(identity, Arc::new(store)),
        sendspin_id,
    })
}

/// The id the server sees the client configured as `client_id` connect under, making its keys
/// if it has none yet. For a status report, which is sent far more often than a client starts.
pub fn id_for(client_id: &str) -> Option<String> {
    if let Some(id) = IDS
        .lock()
        .ok()
        .and_then(|ids| ids.as_ref().and_then(|ids| ids.get(client_id).cloned()))
    {
        return Some(id);
    }
    for_client(client_id).ok().map(|keys| keys.sendspin_id)
}

/// A file name for a server-assigned id, which may hold anything.
///
/// Ids that are already safe keep their name, so the files can be told apart by eye. Anything
/// else gets a digest appended, because two ids that differ only in a replaced character must
/// not end up sharing a key.
fn file_stem(client_id: &str) -> String {
    let safe: String = client_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if safe == client_id && !safe.is_empty() && !safe.starts_with('.') {
        return safe;
    }
    let digest = Sha256::digest(client_id.as_bytes());
    let short: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{}-{short}", safe.trim_start_matches('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_id_keeps_its_name() {
        assert_eq!(file_stem("kitchen-1"), "kitchen-1");
    }

    #[test]
    fn ids_that_only_differ_in_unsafe_characters_do_not_share_a_file() {
        let a = file_stem("room/1");
        let b = file_stem("room:1");
        assert_ne!(a, b);
        assert!(a.starts_with("room_1-") && !a.contains('/'));
        assert!(!file_stem("../../etc").contains('/'));
        assert!(!file_stem("..").starts_with('.'));
    }
}
