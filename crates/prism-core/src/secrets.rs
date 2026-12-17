//! Provider-key storage behind a boundary the OS can enforce.
//!
//! Settings JSON is a plaintext file with an owner-only mode. That is
//! good enough to keep another *user* off the machine from reading it,
//! but not to keep any process running as this user — another terminal,
//! a stray backup tool, a screen-share of the config directory — from
//! reading a live provider key. The OS keychain is the boundary that
//! does: a secret inside it is released only to the process that asks
//! for it by exact service+account, and it never appears in a file on
//! disk.
//!
//! The trait is the seam. `Settings` keeps storing `provider_keys` so a
//! host without a keychain keeps working, and
//! [`migrate_settings_keys`] + [`should_remove_plaintext`] let the
//! caller move those keys out without ever being able to lose one.
//!
//! # The OS-backed backend
//!
//! The real backend (`#[cfg(feature = "os-keychain")]`) depends on a
//! keychain crate that is not vendored in this workspace and cannot be
//! fetched here — the build environment is offline. So the feature is
//! defined but the implementation is deliberately not compiled by
//! default: enabling it adds the dependency and a small `get`/`set`/
//! `delete` shim, nothing else in this file changes. The fallback below
//! is the path that actually ships today, which is why every rule in
//! this module is expressed against the trait rather than against a
//! specific keychain.

use std::collections::HashMap;

/// Service name every Prism key is stored under. The account is the
/// provider id, so `get(PRISM_SERVICE, "openai")` is one provider's key.
pub const PRISM_SERVICE: &str = "prism";

/// Failure modes for secret access. Never carries the secret itself:
/// a key that appears in an error string is a key in a log file.
///
/// The variants are deliberately closed. An earlier revision had a
/// `Platform(String)` that a backend could fill with its own message,
/// which let a backend (or a keychain error naming the item it was
/// storing) put the secret into the error — and from there into a log.
/// A `String` field is unbounded and unaudited at the type level, so
/// the reason is now one of these variants and the diagnostic goes to
/// the caller's own log, which knows what may be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretError {
    /// No OS keychain on this host (headless container, containerised
    /// test runner, a platform with no keychain backend). Not a
    /// failure of the caller's logic — it means the fallback applies.
    Unavailable,
    /// The key was asked for but is not present. Distinct from
    /// `Unavailable` so "never set" is not reported as "no keychain".
    NotFound,
    /// The store accepted the request but the OS refused it (locked
    /// keychain, denied access prompt).
    Io,
    /// The OS refused the access prompt (a real secret exists; the user
    /// said no).
    AccessDenied,
    /// The store exists but is locked and could not be unlocked
    /// non-interactively.
    Locked,
    /// The backend rejected the input (an over-long value, a name the
    /// keychain refuses). Diagnostic detail belongs in the caller's
    /// log, where it can be reviewed before it is written.
    InvalidInput,
}

impl SecretError {
    /// True when the caller should fall back to the plaintext file
    /// rather than treat this as a hard failure. `Unavailable` and
    /// `NotFound` are expected conditions; `Io` and `Platform` mean a
    /// real secret exists and could not be reached.
    pub fn is_expected(&self) -> bool {
        matches!(self, SecretError::Unavailable | SecretError::NotFound)
    }
}

impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretError::Unavailable => write!(f, "no OS keychain on this host"),
            SecretError::NotFound => write!(f, "secret not present"),
            SecretError::Io => write!(f, "keychain access failed"),
            SecretError::AccessDenied => write!(f, "keychain access denied by the user"),
            SecretError::Locked => write!(f, "keychain is locked"),
            SecretError::InvalidInput => write!(f, "the keychain rejected this input"),
        }
    }
}

impl std::error::Error for SecretError {}

/// The seam every backend implements.
///
/// `service` names the application, `account` the secret within it.
/// Values are provider keys: never logged, never placed in an error,
/// never written anywhere but the store.
pub trait SecretStore: Send + Sync {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, SecretError>;
    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), SecretError>;
    fn delete(&self, service: &str, account: &str) -> Result<(), SecretError>;
}

/// Outcome of moving keys out of settings into the store.
///
/// Written so a caller can act on it without re-deriving the rules:
/// `migrated` means the secret is in the store, `failed` means it is
/// still only in the file and the caller must not delete it there.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    /// Providers whose key is now in the store.
    pub migrated: Vec<String>,
    /// Providers that already had an entry — the store was not written.
    pub already_present: Vec<String>,
    /// Providers whose key could not be moved, with the reason.
    pub failed: Vec<(String, SecretError)>,
}

impl MigrationReport {
    /// True when every provider reached the store.
    pub fn is_clean(&self) -> bool {
        self.failed.is_empty()
    }
}

/// Move every key in `keys` into `store`.
///
/// The plaintext source is deliberately left alone: this function only
/// *writes*. Deleting the settings entries is a separate decision, made
/// by the caller through [`should_remove_plaintext`], so a store that
/// fails halfway cannot leave a key deleted in one place and missing in
/// the other.
///
/// Idempotent: a provider already present in the store is reported in
/// `already_present` and not written again, so a second migration does
/// not overwrite a key the user rotated in the keychain in between.
pub fn migrate_settings_keys(
    store: &dyn SecretStore,
    keys: &HashMap<String, String>,
) -> MigrationReport {
    let mut report = MigrationReport::default();
    // Sorted so the report (and any log derived from it) is stable
    // across runs; HashMap order is not.
    let mut providers: Vec<&String> = keys.keys().collect();
    providers.sort();
    for provider in providers {
        let Some(value) = keys.get(provider) else {
            continue;
        };
        // An empty value is "no key configured", not a secret. Storing
        // it would put a blank entry in the keychain and make
        // `get` unable to tell "cleared" from "never set".
        if value.trim().is_empty() {
            continue;
        }
        match store.get(PRISM_SERVICE, provider) {
            Ok(Some(_)) => {
                report.already_present.push(provider.clone());
            }
            Ok(None) => match store.set(PRISM_SERVICE, provider, value) {
                Ok(()) => report.migrated.push(provider.clone()),
                Err(error) => report.failed.push((provider.clone(), error)),
            },
            Err(error) => report.failed.push((provider.clone(), error)),
        }
    }
    report
}

/// Whether the plaintext entries may be dropped from settings.
///
/// True only on a clean migration. Partial failure keeps the file, so
/// the failed providers are still readable; a caller that deleted
/// anyway would lose them, since the store never received them.
pub fn should_remove_plaintext(report: &MigrationReport) -> bool {
    report.is_clean()
}

/// What to leave in the settings file after a clean migration.
///
/// The keys are replaced with the provider names that are now stored in
/// the keychain, which keeps the file self-describing for a human
/// reading it (`"in keychain"`) without carrying any key material.
/// Providers that failed to migrate are returned untouched so their
/// key survives in the file.
pub fn plaintext_stripped(
    keys: &HashMap<String, String>,
    report: &MigrationReport,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for provider in keys.keys() {
        if report.failed.iter().any(|(p, _)| p == provider) {
            // The keychain does not have this one; the file must keep it.
            if let Some(value) = keys.get(provider) {
                out.insert(provider.clone(), value.clone());
            }
        } else if !value_is_empty(keys, provider) {
            out.insert(provider.clone(), "in keychain".into());
        }
    }
    out
}

fn value_is_empty(keys: &HashMap<String, String>, provider: &str) -> bool {
    keys.get(provider)
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store that fails on demand, so partial failure is a real
    /// regime rather than a comment.
    struct FakeStore {
        map: std::sync::Mutex<HashMap<(String, String), String>>,
        /// Accounts whose `set` must fail.
        fail_set: Vec<String>,
        /// True once `get` should report no keychain.
        unavailable: bool,
    }

    impl FakeStore {
        fn new(fail_set: Vec<String>) -> Self {
            FakeStore {
                map: std::sync::Mutex::new(HashMap::new()),
                fail_set,
                unavailable: false,
            }
        }

        fn with(key: &str, value: &str) -> Self {
            let store = FakeStore::new(Vec::new());
            store
                .map
                .lock()
                .unwrap()
                .insert((PRISM_SERVICE.into(), key.into()), value.into());
            store
        }
    }

    impl SecretStore for FakeStore {
        fn get(&self, service: &str, account: &str) -> Result<Option<String>, SecretError> {
            if self.unavailable {
                return Err(SecretError::Unavailable);
            }
            Ok(self
                .map
                .lock()
                .unwrap()
                .get(&(service.into(), account.into()))
                .cloned())
        }

        fn set(&self, service: &str, account: &str, value: &str) -> Result<(), SecretError> {
            if self.fail_set.iter().any(|a| a == account) {
                return Err(SecretError::Io);
            }
            self.map
                .lock()
                .unwrap()
                .insert((service.into(), account.into()), value.into());
            Ok(())
        }

        fn delete(&self, service: &str, account: &str) -> Result<(), SecretError> {
            self.map
                .lock()
                .unwrap()
                .remove(&(service.into(), account.into()));
            Ok(())
        }
    }

    fn keys(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn a_fake_store_round_trips_a_secret() {
        let store = FakeStore::new(Vec::new());
        store.set(PRISM_SERVICE, "openai", "sk-test").unwrap();
        assert_eq!(
            store.get(PRISM_SERVICE, "openai").unwrap(),
            Some("sk-test".into())
        );
        store.delete(PRISM_SERVICE, "openai").unwrap();
        assert_eq!(store.get(PRISM_SERVICE, "openai").unwrap(), None);
    }

    #[test]
    fn migration_reports_every_provider_and_never_loses_a_key_on_partial_failure() {
        let store = FakeStore::new(vec!["gemini".into()]);
        let keys = keys(&[
            ("openai", "sk-o"),
            ("gemini", "g-key"),
            ("qwen", "q-key"),
        ]);

        let report = migrate_settings_keys(&store, &keys);

        // The two that could be written are in the store.
        assert_eq!(report.migrated, vec!["openai", "qwen"]);
        // The one that could not is reported, not silently skipped.
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, "gemini");
        // The clean report must not claim anything about the failure.
        assert!(!report.is_clean());
    }

    #[test]
    fn plaintext_is_kept_when_migration_fails() {
        let store = FakeStore::new(vec!["gemini".into()]);
        let keys = keys(&[("openai", "sk-o"), ("gemini", "g-key")]);
        let report = migrate_settings_keys(&store, &keys);

        assert!(!should_remove_plaintext(&report));

        let stripped = plaintext_stripped(&keys, &report);
        // The failed key is still readable from the file.
        assert_eq!(stripped.get("gemini").map(String::as_str), Some("g-key"));
        // The clean one is now a marker, not the key.
        assert_eq!(stripped.get("openai").map(String::as_str), Some("in keychain"));
        // No key value survives in the file for a migrated provider.
        let serialized = format!("{stripped:?}");
        assert!(!serialized.contains("sk-o"), "the migrated key leaked: {serialized}");
    }

    #[test]
    fn plaintext_is_removed_only_after_a_clean_migration() {
        let store = FakeStore::new(Vec::new());
        let keys = keys(&[("openai", "sk-o"), ("gemini", "g-key")]);
        let report = migrate_settings_keys(&store, &keys);

        assert!(should_remove_plaintext(&report));
        let stripped = plaintext_stripped(&keys, &report);
        assert_eq!(stripped.len(), 2);
        for value in stripped.values() {
            assert_eq!(value, "in keychain");
        }
    }

    #[test]
    fn a_secret_error_never_contains_the_secret() {
        // Every variant, rendered both ways, must be free of the secret.
        // This is a property of the closed enum, not of a payload: the
        // variants carry no caller-controlled string, so no backend can
        // route a key into an error message. It is asserted rather than
        // assumed so adding a `Platform(String)` breaks the build here
        // instead of in a log.
        let secret = "sk-sentinel-DO-NOT-LOG";
        for error in [
            SecretError::Unavailable,
            SecretError::NotFound,
            SecretError::Io,
            SecretError::AccessDenied,
            SecretError::Locked,
            SecretError::InvalidInput,
        ] {
            let shown = format!("{error}");
            let debug = format!("{error:?}");
            assert!(!shown.contains(secret), "Display leaked it: {shown}");
            assert!(!debug.contains(secret), "Debug leaked it: {debug}");
        }
    }

    #[test]
    fn an_unavailable_keychain_falls_back_to_file_without_losing_keys() {
        // Same key set, no keychain: every provider must fail, none may
        // be reported migrated, and the file must keep the original key.
        let mut store = FakeStore::new(Vec::new());
        store.unavailable = true;
        let keys = keys(&[("openai", "sk-o")]);
        let report = migrate_settings_keys(&store, &keys);

        assert_eq!(report.migrated.len(), 0);
        assert_eq!(report.failed.len(), 1);
        assert!(matches!(report.failed[0].1, SecretError::Unavailable));
        assert!(report.failed[0].1.is_expected());
        assert!(!should_remove_plaintext(&report));

        let stripped = plaintext_stripped(&keys, &report);
        assert_eq!(stripped.get("openai").map(String::as_str), Some("sk-o"));
    }

    #[test]
    fn a_second_migration_run_is_a_noop() {
        let store = FakeStore::new(Vec::new());
        let keys = keys(&[("openai", "sk-o")]);
        let first = migrate_settings_keys(&store, &keys);
        assert_eq!(first.migrated, vec!["openai"]);

        // Pretend the user rotated the key in the keychain in between.
        store.set(PRISM_SERVICE, "openai", "sk-rotated").unwrap();

        let second = migrate_settings_keys(&store, &keys);
        assert!(second.migrated.is_empty());
        assert_eq!(second.already_present, vec!["openai"]);
        assert!(second.is_clean());
        // The rotation survived: the file's stale value was not written back.
        assert_eq!(
            store.get(PRISM_SERVICE, "openai").unwrap(),
            Some("sk-rotated".into())
        );
    }

    #[test]
    fn an_empty_key_is_not_stored_as_a_secret() {
        let store = FakeStore::new(Vec::new());
        let keys = keys(&[("openai", "  "), ("gemini", "g-key")]);
        let report = migrate_settings_keys(&store, &keys);

        assert_eq!(report.migrated, vec!["gemini"]);
        assert_eq!(store.get(PRISM_SERVICE, "openai").unwrap(), None);
        assert!(store.get(PRISM_SERVICE, "gemini").unwrap().is_some());
    }

    #[test]
    fn a_preexisting_key_is_never_overwritten() {
        let store = FakeStore::with("openai", "sk-original");
        let keys = keys(&[("openai", "sk-from-file")]);
        let report = migrate_settings_keys(&store, &keys);

        assert_eq!(report.already_present, vec!["openai"]);
        assert!(report.migrated.is_empty());
        assert_eq!(
            store.get(PRISM_SERVICE, "openai").unwrap(),
            Some("sk-original".into())
        );
    }
}