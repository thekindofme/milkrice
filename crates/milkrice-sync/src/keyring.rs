//! Where the vault key is kept: the login keychain on macOS, the desktop's keyring (GNOME Keyring,
//! KWallet, KeePassXC: anything that speaks Secret Service) on Linux.
pub use imp::{delete, get, set, NAME};

/// What the key is filed under, on every system.
pub const SERVICE: &str = "Milkrice Sync";

#[cfg(target_os = "macos")]
mod imp {
    use super::SERVICE;
    use anyhow::Result;
    use security_framework::passwords;

    pub const NAME: &str = "keychain";

    pub fn set(account: &str, secret: &[u8]) -> Result<()> {
        Ok(passwords::set_generic_password(SERVICE, account, secret)?)
    }

    pub fn get(account: &str) -> Result<Vec<u8>> {
        Ok(passwords::get_generic_password(SERVICE, account)?)
    }

    /// A key that is already gone counts as deleted.
    pub fn delete(account: &str) -> Result<()> {
        const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
        match passwords::delete_generic_password(SERVICE, account) {
            Err(e) if e.code() != ERR_SEC_ITEM_NOT_FOUND => Err(e.into()),
            _ => Ok(()),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::SERVICE;
    use anyhow::{anyhow, Context, Result};
    use secret_service::blocking::{Item, SecretService};
    use secret_service::EncryptionType;
    use std::collections::HashMap;
    use std::time::Duration;
    use zeroize::Zeroizing;

    pub const NAME: &str = "keyring";

    /// Long enough to type the password when the keyring asks to be unlocked.
    const UNLOCK_TIMEOUT: Duration = Duration::from_secs(120);

    /// Run `f` against the keyring on its own thread, so an unanswered prompt can't hold up the
    /// caller for ever.
    fn with_keyring<T: Send + 'static>(f: impl FnOnce(&SecretService) -> Result<T> + Send + 'static) -> Result<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = SecretService::connect(EncryptionType::Dh)
                .context("no keyring is running (install GNOME Keyring or KWallet)")
                .and_then(|s| f(&s));
            // The caller may have given up waiting.
            let _ = tx.send(result);
        });
        rx.recv_timeout(UNLOCK_TIMEOUT).map_err(|_| anyhow!("the keyring wasn't unlocked in time"))?
    }

    fn attributes(account: &str) -> HashMap<&str, &str> {
        HashMap::from([("service", SERVICE), ("account", account)])
    }

    fn find<'a>(keyring: &'a SecretService, account: &str) -> Result<Option<Item<'a>>> {
        let found = keyring.search_items(attributes(account))?;
        Ok(found.unlocked.into_iter().chain(found.locked).next())
    }

    pub fn set(account: &str, secret: &[u8]) -> Result<()> {
        let (account, secret) = (account.to_string(), Zeroizing::new(secret.to_vec()));
        with_keyring(move |keyring| {
            let collection = keyring.get_default_collection()?;
            collection.ensure_unlocked()?;
            collection.create_item("Milkrice sync key", attributes(&account), &secret, true, "text/plain")?;
            Ok(())
        })
    }

    pub fn get(account: &str) -> Result<Vec<u8>> {
        let account = account.to_string();
        with_keyring(move |keyring| {
            let item = find(keyring, &account)?.context("no such entry")?;
            item.ensure_unlocked()?;
            Ok(item.get_secret()?)
        })
    }

    /// A key that is already gone counts as deleted.
    pub fn delete(account: &str) -> Result<()> {
        let account = account.to_string();
        with_keyring(move |keyring| {
            if let Some(item) = find(keyring, &account)? {
                item.ensure_unlocked()?;
                item.delete()?;
            }
            Ok(())
        })
    }
}
