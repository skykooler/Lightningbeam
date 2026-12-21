use crate::error::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds at which `access_token` expires.
    pub expires_at: u64,
    #[serde(default)]
    pub scope: String,
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Tokens {
    /// True if the access token is expired or about to be.
    pub fn needs_refresh(&self) -> bool {
        now_secs() + 60 >= self.expires_at
    }
}

/// Where tokens are persisted: `<config dir>/tone3000-tokens.json`.
pub fn default_token_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "lightningbeam")
        .map(|d| d.config_dir().join("tone3000-tokens.json"))
}

/// Persists the signed-in user's tokens. Tokens are credentials: the file is created
/// readable only by the current user on Unix, and iOS keeps them in the Keychain.
#[derive(Debug, Clone)]
pub struct TokenStore {
    place: Place,
}

#[derive(Debug, Clone)]
enum Place {
    File(PathBuf),
    #[cfg(target_os = "ios")]
    Keychain,
}

/// The app's one Keychain item
#[cfg(target_os = "ios")]
mod keychain {
    use security_framework::passwords;

    const SERVICE: &str = "TONE3000";
    const ACCOUNT: &str = "tokens";
    /// errSecItemNotFound
    const NOT_FOUND: i32 = -25300;

    pub fn load() -> Option<String> {
        match passwords::get_generic_password(SERVICE, ACCOUNT) {
            Ok(data) => String::from_utf8(data).ok(),
            Err(e) => {
                if e.code() != NOT_FOUND {
                    eprintln!("Couldn't read the TONE3000 sign-in from the Keychain: {e}");
                }
                None
            }
        }
    }

    pub fn save(tokens: &str) -> std::io::Result<()> {
        passwords::set_generic_password(SERVICE, ACCOUNT, tokens.as_bytes()).map_err(std::io::Error::other)
    }

    pub fn clear() -> std::io::Result<()> {
        match passwords::delete_generic_password(SERVICE, ACCOUNT) {
            Err(e) if e.code() != NOT_FOUND => Err(std::io::Error::other(e)),
            _ => Ok(()),
        }
    }
}

impl TokenStore {
    pub fn new(path: PathBuf) -> Self {
        Self { place: Place::File(path) }
    }

    #[cfg(target_os = "ios")]
    pub fn keychain() -> Self {
        Self { place: Place::Keychain }
    }

    pub fn load(&self) -> Option<Tokens> {
        let text = match &self.place {
            Place::File(path) => std::fs::read_to_string(path).ok()?,
            #[cfg(target_os = "ios")]
            Place::Keychain => keychain::load()?,
        };
        serde_json::from_str(&text).ok()
    }

    pub fn save(&self, tokens: &Tokens) -> Result<()> {
        let text = serde_json::to_string_pretty(tokens)?;
        match &self.place {
            Place::File(path) => {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let tmp = path.with_extension("json.tmp");
                write_private(&tmp, text.as_bytes())?;
                std::fs::rename(&tmp, path)?;
            }
            #[cfg(target_os = "ios")]
            Place::Keychain => keychain::save(&text)?,
        }
        Ok(())
    }

    /// Forget the signed-in user (sign out, or the user revoked access).
    pub fn clear(&self) -> Result<()> {
        match &self.place {
            Place::File(path) => match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            },
            #[cfg(target_os = "ios")]
            Place::Keychain => Ok(keychain::clear()?),
        }
    }
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(data)
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_clear_roundtrip() {
        let dir = std::env::temp_dir().join(format!("t3k-store-{}", std::process::id()));
        let path = dir.join("tokens.json");
        let store = TokenStore::new(path.clone());
        assert!(store.load().is_none());
        let t = Tokens { access_token: "a".into(), refresh_token: "r".into(), expires_at: 1, scope: "read".into() };
        store.save(&t).unwrap();
        let back = store.load().unwrap();
        assert_eq!(back.refresh_token, "r");
        assert!(back.needs_refresh());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "tokens must not be group/world readable");
        }
        store.clear().unwrap();
        assert!(store.load().is_none());
        store.clear().unwrap(); // idempotent
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fresh_token_does_not_need_refresh() {
        let t = Tokens { access_token: "a".into(), refresh_token: "r".into(), expires_at: now_secs() + 3600, scope: String::new() };
        assert!(!t.needs_refresh());
    }
}
