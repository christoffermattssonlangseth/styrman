//! Account metadata lives in the data directory. On macOS, all credentials live
//! in a generic Keychain item, including the desktop OAuth client secret.

use super::oauth::Credentials;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Mutex;
use styr_core::mail::Account;

#[cfg(target_os = "macos")]
const SERVICE: &str = "Styrman mail";

#[derive(Default)]
pub(super) struct Vault {
    files: Mutex<()>,
    #[cfg(test)]
    test_secrets: std::sync::OnceLock<Mutex<std::collections::HashMap<String, Vec<u8>>>>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    #[serde(flatten)]
    account: Account,
}

impl Vault {
    #[cfg(test)]
    pub fn use_test_secrets(&self) {
        self.test_secrets.get_or_init(Mutex::default);
    }

    pub fn ensure_supported(&self) -> Result<()> {
        #[cfg(test)]
        if self.test_secrets.get().is_some() {
            return Ok(());
        }
        ensure!(
            cfg!(target_os = "macos"),
            "mail setup requires the macOS Keychain"
        );
        Ok(())
    }

    pub fn accounts(&self, dir: &Path) -> Result<Vec<Account>> {
        Ok(load(dir)?.into_iter().map(|entry| entry.account).collect())
    }

    pub fn credentials(&self, dir: &Path, account: &Account) -> Result<Credentials> {
        let _lock = super::lock(&self.files);
        let id = account.id();
        ensure!(
            load(dir)?.iter().any(|e| e.account == *account),
            "unknown mail account {id}"
        );
        let bytes = self.keychain_get(&id)?;
        serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid mail credentials in Keychain"))
    }

    pub fn save_credentials(
        &self,
        dir: &Path,
        account: Account,
        credentials: Credentials,
    ) -> Result<()> {
        self.ensure_supported()?;
        let _lock = super::lock(&self.files);
        let mut entries = load(dir)?;
        let existing = entries.iter().any(|e| e.account == account);
        let id = account.id();
        self.keychain_set(&id, &serde_json::to_vec(&credentials)?)?;
        if !existing {
            entries.push(Entry { account });
            if let Err(error) = save(dir, &entries) {
                let _ = self.keychain_remove(&id);
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn remove(&self, dir: &Path, account: &Account) -> Result<()> {
        self.ensure_supported()?;
        let _lock = super::lock(&self.files);
        let mut entries = load(dir)?;
        let index = entries
            .iter()
            .position(|entry| entry.account == *account)
            .with_context(|| format!("unknown mail account {}", account.id()))?;
        let entry = entries.remove(index);
        save(dir, &entries)?;
        if let Err(error) = self.keychain_remove(&account.id()) {
            entries.insert(index, entry);
            save(dir, &entries)?;
            return Err(error);
        }
        Ok(())
    }

    fn keychain_get(&self, id: &str) -> Result<Vec<u8>> {
        #[cfg(test)]
        if let Some(test) = self.test_secrets.get() {
            return super::lock(test)
                .get(id)
                .cloned()
                .context("missing test credentials");
        }
        #[cfg(target_os = "macos")]
        return security_framework::passwords::get_generic_password(SERVICE, id)
            .context("reading mail credentials from Keychain");

        #[cfg(not(target_os = "macos"))]
        {
            let _ = id;
            anyhow::bail!("mail credentials require the macOS Keychain");
        }
    }

    fn keychain_set(&self, id: &str, value: &[u8]) -> Result<()> {
        #[cfg(test)]
        if let Some(test) = self.test_secrets.get() {
            super::lock(test).insert(id.to_owned(), value.to_vec());
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        return security_framework::passwords::set_generic_password(SERVICE, id, value)
            .context("saving mail credentials to Keychain");

        #[cfg(not(target_os = "macos"))]
        {
            let _ = (id, value);
            anyhow::bail!("mail credentials require the macOS Keychain");
        }
    }

    fn keychain_remove(&self, id: &str) -> Result<()> {
        #[cfg(test)]
        if let Some(test) = self.test_secrets.get() {
            super::lock(test).remove(id);
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        return match security_framework::passwords::delete_generic_password(SERVICE, id) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == -25300 => Ok(()), // errSecItemNotFound
            Err(error) => Err(error).context("removing mail credentials from Keychain"),
        };

        #[cfg(not(target_os = "macos"))]
        {
            let _ = id;
            anyhow::bail!("mail credentials require the macOS Keychain");
        }
    }
}

fn load(dir: &Path) -> Result<Vec<Entry>> {
    let file = match std::fs::File::open(dir.join("mail-accounts.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error).context("opening mail-accounts.json"),
    };
    ensure!(
        file.metadata()?.permissions().mode() & 0o777 == 0o600,
        "mail-accounts.json must have mode 0600"
    );
    // Do not echo persisted account data in parse errors.
    serde_json::from_reader(file).map_err(|_| anyhow::anyhow!("invalid mail-accounts.json"))
}

fn save(dir: &Path, entries: &[Entry]) -> Result<()> {
    // NamedTempFile creates a 0600 file. Rename keeps concurrent readers on a
    // complete version without exposing a partially written account list.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    serde_json::to_writer(&mut file, entries)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(dir.join("mail-accounts.json"))
        .map_err(|e| e.error)?;
    Ok(())
}
