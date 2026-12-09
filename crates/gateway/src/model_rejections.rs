//! Durable record of models an upstream said it does not have, per account.
//!
//! A catalog entry can outlive the provider's own model list. Once an account
//! answers "no such model", that account is excluded for the model, and the
//! model drops out of every advertised list when no account is left to serve
//! it. Keeping the record only in memory re-advertised every retired id after
//! each restart until a client paid for one more failing request per id, so the
//! record is persisted next to the config. Entries expire: a provider that
//! brings a model back gets it advertised again without operator action.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// How long a rejection holds. Long enough that restarts and deploys do not
/// resurrect retired ids, short enough that a returning model reappears.
pub const MAX_AGE_SECS: i64 = 7 * 24 * 3600;

/// account id -> model id -> unix seconds of the last rejection.
type Rejections = BTreeMap<String, BTreeMap<String, i64>>;

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct Document {
    accounts: Rejections,
}

#[derive(Debug, Default)]
pub struct ModelRejectionStore {
    path: PathBuf,
    inner: Mutex<Rejections>,
}

impl ModelRejectionStore {
    /// Loads the record, dropping entries already past their age. A missing or
    /// unreadable file is an empty record, never an error: losing it only
    /// costs one failing request per retired id.
    pub fn load(path: PathBuf, now_unix: i64) -> Self {
        let mut accounts = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Document>(&raw).ok())
            .unwrap_or_default()
            .accounts;
        retain_fresh(&mut accounts, now_unix);
        Self {
            path,
            inner: Mutex::new(accounts),
        }
    }

    /// Models currently rejected for one account.
    pub fn models_for(&self, account: &str) -> Vec<String> {
        self.lock()
            .get(account)
            .map(|models| models.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Records that `account` does not serve `models`, and persists. Returns
    /// the models that were not already recorded.
    pub fn record(&self, account: &str, models: &[String], now_unix: i64) -> Vec<String> {
        let mut guard = self.lock();
        let entry = guard.entry(account.to_string()).or_default();
        let mut added = Vec::new();
        for model in models {
            if entry.insert(model.clone(), now_unix).is_none() {
                added.push(model.clone());
            }
        }
        self.save(&guard);
        added
    }

    /// Removes entries past their age and returns them as (account, model), so
    /// the caller can re-admit those accounts for those models.
    pub fn expire(&self, now_unix: i64) -> Vec<(String, String)> {
        let mut guard = self.lock();
        let mut expired = Vec::new();
        for (account, models) in guard.iter() {
            for (model, at) in models {
                if now_unix.saturating_sub(*at) > MAX_AGE_SECS {
                    expired.push((account.clone(), model.clone()));
                }
            }
        }
        if !expired.is_empty() {
            retain_fresh(&mut guard, now_unix);
            self.save(&guard);
        }
        expired
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Rejections> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn save(&self, accounts: &Rejections) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        #[derive(serde::Serialize)]
        struct Out<'a> {
            accounts: &'a Rejections,
        }
        let Ok(rendered) = serde_json::to_string_pretty(&Out { accounts }) else {
            return;
        };
        // Atomic rename: a crash mid-write must not corrupt the record the
        // next start restores.
        if let Err(error) = mahoquot_providers::credential_file::write_credential_atomically(
            &self.path,
            rendered.as_bytes(),
        ) {
            tracing::warn!(%error, path = %self.path.display(), "failed to persist model rejections");
        }
    }
}

fn retain_fresh(accounts: &mut Rejections, now_unix: i64) {
    for models in accounts.values_mut() {
        models.retain(|_, at| now_unix.saturating_sub(*at) <= MAX_AGE_SECS);
    }
    accounts.retain(|_, models| !models.is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mq-model-rejections-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("model-rejections.json")
    }

    #[test]
    fn a_rejection_survives_a_restart() {
        let path = temp_path("restart");
        let now = 1_800_000_000;
        let store = ModelRejectionStore::load(path.clone(), now);
        let added = store.record("claude-a", &["claude-sonnet-4-5".to_string()], now);
        assert_eq!(added, ["claude-sonnet-4-5"]);

        let reloaded = ModelRejectionStore::load(path.clone(), now + 60);
        assert_eq!(reloaded.models_for("claude-a"), ["claude-sonnet-4-5"]);
        assert!(
            reloaded.models_for("claude-b").is_empty(),
            "rejections are per account"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_repeated_rejection_is_reported_once() {
        let path = temp_path("repeat");
        let store = ModelRejectionStore::load(path.clone(), 0);
        let model = vec!["m".to_string()];
        assert_eq!(store.record("a", &model, 10).len(), 1);
        assert!(store.record("a", &model, 20).is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_old_rejection_expires_so_a_returning_model_is_advertised_again() {
        let path = temp_path("expiry");
        let start = 1_800_000_000;
        let store = ModelRejectionStore::load(path.clone(), start);
        store.record("a", &["old".to_string()], start);
        store.record("a", &["recent".to_string()], start + MAX_AGE_SECS);

        let later = start + MAX_AGE_SECS + 1;
        assert_eq!(store.expire(later), [("a".to_string(), "old".to_string())]);
        assert_eq!(store.models_for("a"), ["recent"]);
        // and the expiry is persisted, not only applied in memory
        assert_eq!(
            ModelRejectionStore::load(path.clone(), later).models_for("a"),
            ["recent"]
        );
        // and a load after the horizon starts empty
        assert!(
            ModelRejectionStore::load(path.clone(), later + MAX_AGE_SECS)
                .models_for("a")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_unreadable_file_is_an_empty_record() {
        let path = temp_path("corrupt");
        std::fs::write(&path, "{not json").unwrap();
        assert!(ModelRejectionStore::load(path.clone(), 0)
            .models_for("a")
            .is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
